package localruntime_test

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"

	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/provider"
	embeddingservice "memstation/apps/server/internal/service/embedding"
	rerankservice "memstation/apps/server/internal/service/rerank"
	"memstation/apps/server/internal/service/rerank/localruntime"
)

func TestConfigValidation(t *testing.T) {
	if err := (localruntime.Config{}).Validate(); err != nil {
		t.Fatalf("empty/off config should be valid: %v", err)
	}
	if err := (localruntime.Config{Mode: "invalid", Model: "m"}).Validate(); err == nil {
		t.Fatal("expected invalid mode error")
	}
	if err := (localruntime.Config{Mode: localruntime.ModeAuto}).Validate(); err == nil {
		t.Fatal("expected missing model error when enabled")
	}
	if err := (localruntime.Config{Mode: localruntime.ModeAuto, Model: "mlx-community/Qwen3-Reranker-4B-mxfp8", Port: 70000}).Validate(); err == nil {
		t.Fatal("expected invalid port error")
	}
	if err := (localruntime.Config{Mode: localruntime.ModeAuto, Model: "mlx-community/Qwen3-Reranker-4B-mxfp8"}).Validate(); err != nil {
		t.Fatalf("valid auto config rejected: %v", err)
	}
}

func TestResolveBackendMatrix(t *testing.T) {
	fakeLookPath := func(name string) (string, error) {
		switch name {
		case "python3":
			return "/usr/bin/python3", nil
		case "llama-server":
			return "/usr/local/bin/llama-server", nil
		default:
			return "", errors.New("not found")
		}
	}
	hasMLX := func(string) bool { return true }
	noMLX := func(string) bool { return false }

	t.Run("apple_silicon_auto_prefers_mlx_for_mlx_model", func(t *testing.T) {
		got, err := localruntime.ResolveBackend(localruntime.Config{
			Mode:  localruntime.ModeAuto,
			Model: "mlx-community/Qwen3-Reranker-4B-mxfp8",
		}, "darwin", "arm64", fakeLookPath, hasMLX)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if got.Backend != localruntime.BackendMLX {
			t.Fatalf("expected mlx, got %q", got.Backend)
		}
	})

	t.Run("apple_silicon_auto_uses_llama_for_gguf", func(t *testing.T) {
		got, err := localruntime.ResolveBackend(localruntime.Config{
			Mode:  localruntime.ModeAuto,
			Model: "/models/qwen3-reranker-4b-q8_0-rank.gguf",
		}, "darwin", "arm64", fakeLookPath, hasMLX)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if got.Backend != localruntime.BackendLlama {
			t.Fatalf("expected llama, got %q", got.Backend)
		}
	})

	t.Run("linux_auto_uses_llama", func(t *testing.T) {
		got, err := localruntime.ResolveBackend(localruntime.Config{
			Mode:  localruntime.ModeAuto,
			Model: "/models/rank.gguf",
		}, "linux", "amd64", fakeLookPath, noMLX)
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if got.Backend != localruntime.BackendLlama {
			t.Fatalf("expected llama, got %q", got.Backend)
		}
	})

	t.Run("explicit_mlx_fails_on_linux", func(t *testing.T) {
		_, err := localruntime.ResolveBackend(localruntime.Config{
			Mode:  localruntime.ModeMLX,
			Model: "mlx-community/Qwen3-Reranker-4B-mxfp8",
		}, "linux", "amd64", fakeLookPath, hasMLX)
		if err == nil || !strings.Contains(err.Error(), "darwin/arm64") {
			t.Fatalf("expected darwin/arm64 error, got %v", err)
		}
	})

	t.Run("explicit_mlx_rejects_gguf", func(t *testing.T) {
		_, err := localruntime.ResolveBackend(localruntime.Config{
			Mode:  localruntime.ModeMLX,
			Model: "/models/rank.gguf",
		}, "darwin", "arm64", fakeLookPath, hasMLX)
		if err == nil || !strings.Contains(err.Error(), "GGUF") {
			t.Fatalf("expected GGUF rejection, got %v", err)
		}
	})

	t.Run("explicit_mlx_fails_when_packages_missing", func(t *testing.T) {
		_, err := localruntime.ResolveBackend(localruntime.Config{
			Mode:  localruntime.ModeMLX,
			Model: "mlx-community/Qwen3-Reranker-4B-mxfp8",
		}, "darwin", "arm64", fakeLookPath, noMLX)
		if err == nil || !strings.Contains(err.Error(), "missing required packages") {
			t.Fatalf("expected missing packages error, got %v", err)
		}
	})
}

// TestHelperMockRerankWorker acts as a lightweight loopback HTTP rerank sidecar
// when invoked by TestManagerLifecycleAuthAndCrashRecovery.
func TestHelperMockRerankWorker(t *testing.T) {
	if os.Getenv("MEMSTATION_MOCK_RERANK_HELPER") != "1" {
		return
	}
	port := os.Getenv("MEMSTATION_MOCK_RERANK_PORT")
	expectedKey := os.Getenv("MEMSTATION_RERANK_API_KEY")
	initialModel := os.Getenv("MEMSTATION_MOCK_RERANK_MODEL")
	embedModel := os.Getenv("MEMSTATION_MOCK_EMBED_MODEL")
	embedDims, _ := strconv.Atoi(os.Getenv("MEMSTATION_MOCK_EMBED_DIMS"))
	var activeModels []string
	if initialModel != "" {
		activeModels = []string{initialModel}
	} else if embedModel == "" {
		activeModels = []string{"mock/reranker"}
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/health", func(w http.ResponseWriter, _ *http.Request) {
		profiles := map[string]string{}
		for _, m := range activeModels {
			profiles[m] = "generic_causal"
		}
		primary := ""
		if len(activeModels) > 0 {
			primary = activeModels[0]
		}
		dims := embedDims
		if dims == 0 && embedModel != "" {
			dims = 4
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{
			"status":           "ok",
			"backend":          "mlx",
			"model":            primary,
			"models":           activeModels,
			"embed_model":      embedModel,
			"embed_dimensions": dims,
			"embed_profile":    "qwen3_embedding",
			"profile":          "generic_causal",
			"profiles":         profiles,
			"device":           "Apple Mock",
		})
	})
	mux.HandleFunc("/admin/load", func(w http.ResponseWriter, r *http.Request) {
		if expectedKey != "" && r.Header.Get("Authorization") != "Bearer "+expectedKey {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		var body struct {
			Model           string    `json:"model"`
			Alias           string    `json:"alias"`
			Models          *[]string `json:"models"`
			EmbedModel      *string   `json:"embed_model"`
			EmbedDimensions *int      `json:"embed_dimensions"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		if body.Models != nil {
			for _, m := range *body.Models {
				if m == "bad/model" {
					w.WriteHeader(http.StatusBadRequest)
					_ = json.NewEncoder(w).Encode(map[string]any{"error": "unsupported mock model"})
					return
				}
			}
			activeModels = append([]string(nil), (*body.Models)...)
		} else if body.Model != "" {
			if body.Model == "bad/model" {
				w.WriteHeader(http.StatusBadRequest)
				_ = json.NewEncoder(w).Encode(map[string]any{"error": "unsupported mock model"})
				return
			}
			activeModels = []string{body.Model}
		}
		if body.EmbedModel != nil {
			if *body.EmbedModel == "bad/embed" {
				w.WriteHeader(http.StatusBadRequest)
				_ = json.NewEncoder(w).Encode(map[string]any{"error": "unsupported mock embed model"})
				return
			}
			embedModel = *body.EmbedModel
			if body.EmbedDimensions != nil {
				embedDims = *body.EmbedDimensions
			}
		}
		profiles := map[string]string{}
		for _, m := range activeModels {
			if strings.Contains(m, "mxbai") {
				profiles[m] = "mxbai_rerank_v2"
			} else {
				profiles[m] = "qwen3_reranker"
			}
		}
		primary := ""
		primaryProfile := ""
		if len(activeModels) > 0 {
			primary = activeModels[0]
			primaryProfile = profiles[primary]
		}
		dims := embedDims
		if dims == 0 && embedModel != "" {
			dims = 4
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{
			"status":           "ok",
			"model":            primary,
			"models":           activeModels,
			"embed_model":      embedModel,
			"embed_dimensions": dims,
			"embed_profile":    "qwen3_embedding",
			"alias":            primary,
			"profile":          primaryProfile,
			"profiles":         profiles,
			"device":           "Apple Mock",
			"load_ms":          12.5,
		})
	})
	embedHandler := func(w http.ResponseWriter, r *http.Request) {
		if expectedKey != "" && r.Header.Get("Authorization") != "Bearer "+expectedKey {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		if embedModel == "" {
			http.Error(w, "embedding model not loaded", http.StatusServiceUnavailable)
			return
		}
		var body struct {
			Model      string `json:"model"`
			Input      any    `json:"input"`
			Dimensions int    `json:"dimensions"`
			InputType  string `json:"input_type"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		var texts []string
		switch v := body.Input.(type) {
		case string:
			texts = []string{v}
		case []any:
			for _, item := range v {
				texts = append(texts, item.(string))
			}
		}
		dims := body.Dimensions
		if dims <= 0 {
			dims = embedDims
		}
		if dims <= 0 {
			dims = 4
		}
		data := make([]map[string]any, len(texts))
		for i, text := range texts {
			vec := make([]float32, dims)
			vec[0] = float32(len(text))
			if body.InputType == "query" && dims > 1 {
				vec[1] = 1
			}
			data[i] = map[string]any{"object": "embedding", "index": i, "embedding": vec}
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{
			"object": "list",
			"model":  embedModel,
			"data":   data,
			"usage":  map[string]any{"prompt_tokens": len(texts) * 5, "total_tokens": len(texts) * 5},
		})
	}
	mux.HandleFunc("/embeddings", embedHandler)
	mux.HandleFunc("/v1/embeddings", embedHandler)
	mux.HandleFunc("/rerank", func(w http.ResponseWriter, r *http.Request) {
		if expectedKey != "" && r.Header.Get("Authorization") != "Bearer "+expectedKey {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		var body struct {
			Model     string   `json:"model"`
			Query     string   `json:"query"`
			Documents []string `json:"documents"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		if body.Model != "" {
			found := false
			for _, m := range activeModels {
				if m == body.Model {
					found = true
					break
				}
			}
			if !found {
				http.Error(w, "model not loaded: "+body.Model, http.StatusServiceUnavailable)
				return
			}
		}
		type item struct {
			Index          int     `json:"index"`
			RelevanceScore float64 `json:"relevance_score"`
		}
		results := make([]item, 0, len(body.Documents))
		for i, doc := range body.Documents {
			score := 0.1
			if strings.Contains(strings.ToLower(doc), strings.ToLower(body.Query)) {
				score = 0.95
			}
			results = append(results, item{Index: i, RelevanceScore: score})
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{"results": results})
	})
	srv := &http.Server{Addr: "127.0.0.1:" + port, Handler: mux}
	_ = srv.ListenAndServe()
	os.Exit(0)
}

func TestManagerLifecycleAuthAndCrashRecovery(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	mgr := localruntime.NewManagerForTest(
		localruntime.Config{
			Mode:           localruntime.ModeAuto,
			Model:          "mock/reranker",
			Alias:          "mock-ranker",
			StartupTimeout: 10 * time.Second,
		},
		logger,
		"darwin", "arm64",
		func(string) (string, error) { return os.Args[0], nil },
		func(string) bool { return true },
		func(_ context.Context, resolved localruntime.ResolvedRuntime, port int, _ string) *exec.Cmd {
			cmd := exec.Command(os.Args[0], "-test.run=^TestHelperMockRerankWorker$")
			cmd.Env = append(os.Environ(),
				"MEMSTATION_MOCK_RERANK_HELPER=1",
				"MEMSTATION_MOCK_RERANK_PORT="+strconv.Itoa(port),
				"MEMSTATION_MOCK_RERANK_MODEL="+resolved.Model,
			)
			return cmd
		},
	)

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	if err := mgr.Start(ctx); err != nil {
		t.Fatalf("start managed reranker: %v", err)
	}
	defer func() {
		if err := mgr.Close(context.Background()); err != nil {
			t.Fatalf("close managed reranker: %v", err)
		}
	}()

	if mgr.ModelRef() != "mlx:mock/reranker" {
		t.Fatalf("unexpected model ref: %q", mgr.ModelRef())
	}
	if err := mgr.Health(ctx); err != nil {
		t.Fatalf("health check failed: %v", err)
	}

	// Verify WrapResolver routes mlx to managed runtime and leaves online/external providers alone.
	baseResolver := provider.StaticConfigResolver{
		domain.ProviderCohere:           {BaseURL: "https://api.cohere.com/v2", APIKey: "cohere-key"},
		domain.ProviderRerankCompatible: {BaseURL: "http://external-endpoint:9999", APIKey: "ext"},
	}
	wrapped := mgr.WrapResolver(baseResolver)
	cohereCfg, err := wrapped.Resolve(ctx, domain.ProviderCohere)
	if err != nil || cohereCfg.BaseURL != "https://api.cohere.com/v2" {
		t.Fatalf("cohere provider altered: %+v %v", cohereCfg, err)
	}
	extCfg, err := wrapped.Resolve(ctx, domain.ProviderRerankCompatible)
	if err != nil || extCfg.BaseURL != "http://external-endpoint:9999" {
		t.Fatalf("external rerank_compatible altered while mlx backend active: %+v %v", extCfg, err)
	}
	localCfg, err := wrapped.Resolve(ctx, domain.ProviderMLX)
	if err != nil || localCfg.BaseURL != mgr.Endpoint() || localCfg.APIKey != mgr.APIKey() {
		t.Fatalf("local mlx reranker not routed: %+v %v", localCfg, err)
	}

	// Verify live hot-swap to another MLX model and error rejection on bad model.
	if err := mgr.EnsureMLXModel(ctx, "bad/model"); err == nil || !strings.Contains(err.Error(), "unsupported mock model") {
		t.Fatalf("expected hot-swap error for bad model, got %v", err)
	}
	if err := mgr.EnsureMLXModel(ctx, "mlx-community/mxbai-rerank-large-v2"); err != nil {
		t.Fatalf("hot-swap MLX model failed: %v", err)
	}
	st := mgr.Status()
	if st.State != "ready" || st.ActiveModel != "mlx-community/mxbai-rerank-large-v2" || st.Profile != "mxbai_rerank_v2" || len(st.ActiveModels) != 1 {
		t.Fatalf("unexpected status after hot-swap: %+v", st)
	}

	// Verify dual-model residency for two-stage cascade (stage 1 + stage 2).
	if err := mgr.EnsureMLXModels(ctx, []string{"mlx-community/Qwen3-Reranker-0.6B-mxfp8", "mlx-community/mxbai-rerank-large-v2"}); err != nil {
		t.Fatalf("dual-model sync failed: %v", err)
	}
	st = mgr.Status()
	if st.State != "ready" || len(st.ActiveModels) != 2 || st.ActiveModels[0] != "mlx-community/Qwen3-Reranker-0.6B-mxfp8" || st.ActiveModels[1] != "mlx-community/mxbai-rerank-large-v2" {
		t.Fatalf("unexpected status after dual-model sync: %+v", st)
	}

	// Verify unauthorized direct call is rejected.
	req, _ := http.NewRequestWithContext(ctx, http.MethodPost, mgr.Endpoint()+"/rerank", strings.NewReader(`{"query":"a","documents":["a"]}`))
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatalf("direct unauth request failed: %v", err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected 401 without bearer token, got %d", resp.StatusCode)
	}

	// Call through real rerank.Service targeting both resident models.
	svc := rerankservice.NewService(wrapped, mgr.ModelRef(), 10*time.Second)
	for _, modelRef := range []string{
		"mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8",
		"mlx:mlx-community/mxbai-rerank-large-v2",
	} {
		results, err := svc.Rerank(ctx, domain.RerankInput{
			UserID: "u1",
			Model:  modelRef,
			Query:  "kyoto",
			Documents: []domain.RerankDocument{
				{ID: "d0", Text: "unrelated note"},
				{ID: "d1", Text: "Alice visited Kyoto in summer"},
			},
		})
		if err != nil {
			t.Fatalf("rerank with %s failed: %v", modelRef, err)
		}
		if len(results) != 2 || results[1].Score <= results[0].Score {
			t.Fatalf("unexpected rerank results for %s: %+v", modelRef, results)
		}
	}

	// Simulate an unexpected crash and confirm the supervisor brings the worker back.
	mgr.KillProcessForTest()
	deadline := time.Now().Add(8 * time.Second)
	for {
		if err := mgr.Health(ctx); err == nil {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("managed reranker did not recover after simulated crash")
		}
		time.Sleep(150 * time.Millisecond)
	}

	if _, err := svc.Rerank(ctx, domain.RerankInput{
		UserID:    "u1",
		Query:     "kyoto",
		Documents: []domain.RerankDocument{{ID: "d1", Text: "Kyoto trip"}},
	}); err != nil {
		t.Fatalf("rerank after recovery failed: %v", err)
	}

	// Verify releasing MLX when switching to an online provider transitions cleanly to idle.
	if err := mgr.ReleaseMLX(ctx); err != nil {
		t.Fatalf("release MLX failed: %v", err)
	}
	if st := mgr.Status(); st.State != "idle" || st.ActiveModel != "" {
		t.Fatalf("expected idle state after release, got %+v", st)
	}
	if err := mgr.Health(ctx); err != nil {
		t.Fatalf("idle local reranker should report healthy, got %v", err)
	}
}

func TestManagerCoHostedMLXEmbeddingAndSharedWorkerDiscovery(t *testing.T) {
	logger := slog.New(slog.NewTextHandler(io.Discard, nil))
	stateFile := filepath.Join(t.TempDir(), "local-mlx-runtime.json")

	mgr := localruntime.NewManagerForTest(
		localruntime.Config{
			StateFile:      stateFile,
			StartupTimeout: 10 * time.Second,
		},
		logger,
		"darwin", "arm64",
		func(string) (string, error) { return os.Args[0], nil },
		func(string) bool { return true },
		func(_ context.Context, resolved localruntime.ResolvedRuntime, port int, _ string) *exec.Cmd {
			cmd := exec.Command(os.Args[0], "-test.run=^TestHelperMockRerankWorker$")
			cmd.Env = append(os.Environ(),
				"MEMSTATION_MOCK_RERANK_HELPER=1",
				"MEMSTATION_MOCK_RERANK_PORT="+strconv.Itoa(port),
				"MEMSTATION_MOCK_RERANK_MODEL="+resolved.Model,
				"MEMSTATION_MOCK_EMBED_MODEL="+resolved.EmbedModel,
				"MEMSTATION_MOCK_EMBED_DIMS="+strconv.Itoa(resolved.EmbedDimensions),
			)
			return cmd
		},
	)

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	defer func() { _ = mgr.Close(context.Background()) }()

	// Start with BOTH a reranker and an embedding model in a single MLX process.
	if err := mgr.EnsureMLXRuntime(
		ctx,
		[]string{"mlx-community/Qwen3-Reranker-0.6B-mxfp8"},
		"mlx-community/Qwen3-Embedding-0.6B-mxfp8",
		1024,
	); err != nil {
		t.Fatalf("EnsureMLXRuntime: %v", err)
	}

	st := mgr.Status()
	if st.State != "ready" || st.ActiveModel != "mlx-community/Qwen3-Reranker-0.6B-mxfp8" ||
		st.ActiveEmbedModel != "mlx-community/Qwen3-Embedding-0.6B-mxfp8" || st.EmbedDimensions != 1024 {
		t.Fatalf("unexpected co-hosted status: %+v", st)
	}

	// Verify sibling `memstation worker` discovers the live MLX endpoint via stateFile.
	workerResolver := localruntime.NewSharedMLXResolver(nil, stateFile, "", "")
	embedSvc := embeddingservice.NewService(workerResolver, nil, 10*time.Second)
	embedSvc.SetDefaultDimensions(1024)

	batchRes, err := embedSvc.EmbedBatch(ctx, []domain.EmbeddingInput{
		{UserID: "u1", Model: "mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8", Text: "hello", InputType: domain.EmbeddingInputDocument},
		{UserID: "u1", Model: "mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8", Text: "world!", InputType: domain.EmbeddingInputDocument},
	})
	if err != nil {
		t.Fatalf("worker shared EmbedBatch failed: %v", err)
	}
	if len(batchRes) != 2 || batchRes[0].Dimensions != 1024 || batchRes[0].Model != "mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8" {
		t.Fatalf("unexpected shared MLX batch results: %+v", batchRes)
	}

	queryRes, err := embedSvc.Embed(ctx, domain.EmbeddingInput{
		UserID:    "u1",
		Model:     "mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8",
		Text:      "find kyoto",
		InputType: domain.EmbeddingInputQuery,
	})
	if err != nil {
		t.Fatalf("worker shared query Embed failed: %v", err)
	}
	if queryRes.Vector[1] != 1 {
		t.Fatalf("expected input_type=query propagated to MLX worker, got vec[:2]=%v", queryRes.Vector[:2])
	}

	// Releasing reranker must keep the MLX process alive for embeddings.
	if err := mgr.ReleaseMLX(ctx); err != nil {
		t.Fatalf("ReleaseMLX while embedding active failed: %v", err)
	}
	st = mgr.Status()
	if st.State != "ready" || st.ActiveModel != "" || st.ActiveEmbedModel != "mlx-community/Qwen3-Embedding-0.6B-mxfp8" {
		t.Fatalf("expected embedding to stay resident after releasing reranker, got %+v", st)
	}

	// Releasing embedding now stops the MLX process completely and removes stateFile.
	if err := mgr.ReleaseMLXEmbedding(ctx); err != nil {
		t.Fatalf("ReleaseMLXEmbedding failed: %v", err)
	}
	if st = mgr.Status(); st.State != "idle" || st.ActiveEmbedModel != "" {
		t.Fatalf("expected idle state after releasing both roles, got %+v", st)
	}
	if _, err := os.Stat(stateFile); !os.IsNotExist(err) {
		t.Fatalf("expected shared descriptor removed on release, stat err=%v", err)
	}
}

func TestLiveManagedMLXReranker(t *testing.T) {
	if os.Getenv("MEMSTATION_LIVE_MLX_RERANK_TEST") != "1" {
		t.Skip("set MEMSTATION_LIVE_MLX_RERANK_TEST=1 to run live Apple Silicon MLX integration test")
	}
	model := os.Getenv("MEMSTATION_RERANK_LOCAL_MODEL")
	if model == "" {
		model = "mlx-community/Qwen3-Reranker-0.6B-mxfp8"
	}
	pyBin := os.Getenv("MEMSTATION_RERANK_LOCAL_PYTHON")
	logger := slog.New(slog.NewTextHandler(os.Stdout, &slog.HandlerOptions{Level: slog.LevelInfo}))
	mgr := localruntime.NewManager(localruntime.Config{
		Mode:           localruntime.ModeAuto,
		Model:          model,
		Alias:          "mlx-live-test",
		PythonBin:      pyBin,
		StartupTimeout: 90 * time.Second,
	}, logger)

	ctx, cancel := context.WithTimeout(context.Background(), 120*time.Second)
	defer cancel()

	if err := mgr.Start(ctx); err != nil {
		t.Fatalf("start live MLX reranker: %v", err)
	}
	defer func() {
		if err := mgr.Close(context.Background()); err != nil {
			t.Fatalf("close live MLX reranker: %v", err)
		}
	}()

	if mgr.Backend() != localruntime.BackendMLX {
		t.Fatalf("expected mlx backend, got %q", mgr.Backend())
	}

	svc := rerankservice.NewService(mgr.WrapResolver(nil), mgr.ModelRef(), 30*time.Second)
	results, err := svc.Rerank(ctx, domain.RerankInput{
		UserID: "live-user",
		Query:  "Where did Alice travel last summer?",
		Documents: []domain.RerankDocument{
			{ID: "irrelevant", Text: "[summary] Bob prefers dark roast coffee every morning."},
			{ID: "relevant", Text: "[fact] Alice traveled to Kyoto and Osaka last summer."},
			{ID: "noise", Text: "[segment] Remember to buy groceries on Friday."},
		},
	})
	if err != nil {
		t.Fatalf("live MLX rerank failed: %v", err)
	}
	if len(results) != 3 {
		t.Fatalf("expected 3 scored docs, got %d", len(results))
	}
	byID := map[string]float64{}
	for _, item := range results {
		byID[item.DocumentID] = item.Score
	}
	t.Logf("live MLX scores: %+v", byID)
	if byID["relevant"] <= 0.8 || byID["relevant"] <= byID["irrelevant"] || byID["relevant"] <= byID["noise"] {
		t.Fatalf("unexpected live MLX score ordering: %+v", byID)
	}

	// Verify live hot-swap and dual-model cascade residency if requested.
	if swapModel := os.Getenv("MEMSTATION_LIVE_MLX_SWAP_MODEL"); swapModel != "" {
		if err := mgr.EnsureMLXModels(ctx, []string{model, swapModel}); err != nil {
			t.Fatalf("live MLX dual-model sync [%q, %q] failed: %v", model, swapModel, err)
		}
		if st := mgr.Status(); st.State != "ready" || len(st.ActiveModels) != 2 {
			t.Fatalf("unexpected live status after dual-model sync: %+v", st)
		}
		docs := []domain.RerankDocument{
			{ID: "irrelevant", Text: "[summary] Bob prefers dark roast coffee every morning."},
			{ID: "relevant", Text: "[fact] Alice traveled to Kyoto and Osaka last summer."},
			{ID: "relevant_dup", Text: "[fact] Alice traveled to Kyoto and Osaka last summer."},
		}
		for _, target := range []string{model, swapModel} {
			scored, err := svc.Rerank(ctx, domain.RerankInput{
				UserID:    "live-user",
				Model:     "mlx:" + target,
				Query:     "Where did Alice travel last summer?",
				Documents: docs,
			})
			if err != nil {
				t.Fatalf("live MLX rerank on %q failed: %v", target, err)
			}
			if len(scored) != 3 {
				t.Fatalf("expected 3 scored docs on %q, got %d", target, len(scored))
			}
			m := map[string]float64{}
			for _, it := range scored {
				m[it.DocumentID] = it.Score
			}
			t.Logf("live MLX dual-resident scores (%s): %+v", target, m)
			if m["relevant"] != m["relevant_dup"] {
				t.Fatalf("exact-text dedup mismatch on %q: %+v", target, m)
			}
			if m["relevant"] <= 0.8 || m["relevant"] <= m["irrelevant"] {
				t.Fatalf("unexpected score ordering on %q: %+v", target, m)
			}
		}

		// Verify speculative /rerank/prepare + single-call /rerank/cascade parity on cold query.
		svc.ClearCache()
		coldQuery := "Which cities in Japan did Alice visit during summer?"
		svc.PrepareQuery(ctx, coldQuery, []string{"mlx:" + model, "mlx:" + swapModel})
		time.Sleep(40 * time.Millisecond)
		cascadeOut, supported, err := svc.RerankCascade(ctx, domain.RerankCascadeInput{
			UserID:      "live-user",
			Query:       coldQuery,
			Stage1Model: "mlx:" + model,
			Stage2Model: "mlx:" + swapModel,
			PromoteK:    2,
			Documents:   docs,
		})
		if err != nil || !supported || cascadeOut.Stage2Err != nil {
			t.Fatalf("live MLX single-call cascade failed: out=%+v supported=%v err=%v", cascadeOut, supported, err)
		}
		if len(cascadeOut.Stage1Results) != 3 || len(cascadeOut.Stage2Results) != 2 {
			t.Fatalf("unexpected live MLX cascade counts: %+v", cascadeOut)
		}
		t.Logf("live MLX single-call cascade: stage1=%.2fms stage2=%.2fms top=%+v",
			cascadeOut.Stage1Millis, cascadeOut.Stage2Millis, cascadeOut.Stage2Results[0])
		if cascadeOut.Stage2Results[0].Score <= 0.8 || (cascadeOut.Stage2Results[0].DocumentID != "relevant" && cascadeOut.Stage2Results[0].DocumentID != "relevant_dup") {
			t.Fatalf("unexpected live MLX cascade top result: %+v", cascadeOut.Stage2Results)
		}
	}
}
