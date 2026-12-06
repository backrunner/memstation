package rerank

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/provider"
)

func TestServiceRerankCohere(t *testing.T) {
	t.Parallel()

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if got := r.URL.Path; got != "/v2/rerank" {
			t.Fatalf("expected /v2/rerank path, got %s", got)
		}
		if got := r.Header.Get("Authorization"); got != "Bearer cohere-test-key" {
			t.Fatalf("expected bearer auth, got %s", got)
		}
		var payload map[string]any
		if err := json.NewDecoder(r.Body).Decode(&payload); err != nil {
			t.Fatalf("decode payload: %v", err)
		}
		if got := payload["model"]; got != "rerank-v3.5" {
			t.Fatalf("expected cohere model, got %#v", got)
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"results": []map[string]any{
				{"index": 1, "relevance_score": 0.91},
				{"index": 0, "relevance_score": 0.22},
			},
		})
	}))
	defer server.Close()

	service := NewService(provider.StaticConfigResolver{
		domain.ProviderCohere: {
			APIKey:  "cohere-test-key",
			BaseURL: server.URL + "/v2",
		},
	}, "cohere:rerank-v3.5", 0)

	results, err := service.Rerank(context.Background(), domain.RerankInput{
		Query: "rollback owner",
		TopN:  2,
		Documents: []domain.RerankDocument{
			{ID: "doc-1", Text: "Alice handles release notes."},
			{ID: "doc-2", Text: "Alice is the rollback owner."},
		},
	})
	if err != nil {
		t.Fatalf("rerank: %v", err)
	}
	if len(results) != 2 {
		t.Fatalf("expected 2 results, got %d", len(results))
	}
	if results[0].DocumentID != "doc-2" || results[0].Score != 0.91 {
		t.Fatalf("unexpected top result: %+v", results[0])
	}
}

func TestServiceRerankJina(t *testing.T) {
	t.Parallel()

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if got := r.URL.Path; got != "/v1/rerank" {
			t.Fatalf("expected /v1/rerank path, got %s", got)
		}
		if got := r.Header.Get("Authorization"); got != "Bearer jina-test-key" {
			t.Fatalf("expected bearer auth, got %s", got)
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"results": []map[string]any{
				{"index": 0, "relevance_score": 0.88},
			},
		})
	}))
	defer server.Close()

	service := NewService(provider.StaticConfigResolver{
		domain.ProviderJina: {
			APIKey:  "jina-test-key",
			BaseURL: server.URL + "/v1",
		},
	}, "jina:jina-reranker-v2-base-multilingual", 0)

	results, err := service.Rerank(context.Background(), domain.RerankInput{
		Query: "team owner",
		TopN:  1,
		Documents: []domain.RerankDocument{
			{ID: "doc-1", Text: "Alice is the team owner."},
			{ID: "doc-2", Text: "Bob likes tea."},
		},
	})
	if err != nil {
		t.Fatalf("rerank: %v", err)
	}
	if len(results) != 1 {
		t.Fatalf("expected 1 result, got %d", len(results))
	}
	if results[0].DocumentID != "doc-1" {
		t.Fatalf("expected doc-1 to win, got %+v", results[0])
	}
}

func TestServiceRejectsMalformedRerankResults(t *testing.T) {
	for _, response := range []string{
		`{"results":[{"index":0}]}`,
		`{"results":[{"relevance_score":0.5}]}`,
		`{"results":[{"index":null,"relevance_score":0.5}]}`,
		`{"results":[{"index":0,"relevance_score":null}]}`,
		`{"results":[{"index":0,"relevance_score":-0.1}]}`,
		`{"results":[{"index":0,"relevance_score":1.1}]}`,
		`{"results":[{"index":2,"relevance_score":0.5}]}`,
		`{"results":[{"index":0,"relevance_score":0.5},{"index":0,"relevance_score":0.6}]}`,
	} {
		t.Run(response, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) { _, _ = w.Write([]byte(response)) }))
			defer server.Close()
			service := NewService(provider.StaticConfigResolver{domain.ProviderCohere: {APIKey: "test", BaseURL: server.URL}}, "cohere:test", 0)
			results, err := service.Rerank(context.Background(), domain.RerankInput{Query: "question", Documents: []domain.RerankDocument{{ID: "a", Text: "a"}, {ID: "b", Text: "b"}}})
			if err == nil || len(results) != 0 {
				t.Fatalf("accepted malformed response: %+v %v", results, err)
			}
		})
	}
}

func TestServiceRerankPairCacheFullAndPartialHits(t *testing.T) {
	t.Parallel()

	var httpCalls atomic.Int32
	var lastSubmitted []string

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		httpCalls.Add(1)
		var payload struct {
			Documents []string `json:"documents"`
		}
		if err := json.NewDecoder(r.Body).Decode(&payload); err != nil {
			t.Fatalf("decode payload: %v", err)
		}
		lastSubmitted = append([]string(nil), payload.Documents...)
		results := make([]map[string]any, len(payload.Documents))
		for i, doc := range payload.Documents {
			score := 0.2
			switch doc {
			case "Alice owns rollback.":
				score = 0.92
			case "Bob owns docs.":
				score = 0.41
			case "Carol is primary rollback lead.":
				score = 0.97
			}
			results[i] = map[string]any{"index": i, "relevance_score": score}
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"results": results})
	}))
	defer server.Close()

	service := NewService(provider.StaticConfigResolver{
		domain.ProviderCohere: {APIKey: "cohere-key", BaseURL: server.URL},
	}, "cohere:rerank-v3.5", 0)

	first, err := service.Rerank(context.Background(), domain.RerankInput{
		UserID: "user-1",
		Query:  "rollback owner",
		TopN:   2,
		Documents: []domain.RerankDocument{
			{ID: "d1", Text: "Alice owns rollback."},
			{ID: "d2", Text: "Bob owns docs."},
		},
	})
	if err != nil {
		t.Fatalf("first rerank: %v", err)
	}
	if httpCalls.Load() != 1 || len(first) != 2 {
		t.Fatalf("unexpected first rerank: calls=%d results=%+v", httpCalls.Load(), first)
	}

	// Exact same query & documents -> 100% cache hit, 0 additional upstream calls.
	second, err := service.Rerank(context.Background(), domain.RerankInput{
		UserID: "user-1",
		Query:  "rollback owner",
		TopN:   2,
		Documents: []domain.RerankDocument{
			{ID: "d1", Text: "Alice owns rollback."},
			{ID: "d2", Text: "Bob owns docs."},
		},
	})
	if err != nil {
		t.Fatalf("second rerank: %v", err)
	}
	if httpCalls.Load() != 1 {
		t.Fatalf("expected full cache hit, got %d upstream calls", httpCalls.Load())
	}
	if second[0].DocumentID != "d1" || second[0].Score != 0.92 {
		t.Fatalf("unexpected cached order: %+v", second)
	}

	// Partial hit: d1 & d2 cached, only d3 should be sent upstream.
	third, err := service.Rerank(context.Background(), domain.RerankInput{
		UserID: "user-1",
		Query:  "rollback owner",
		TopN:   3,
		Documents: []domain.RerankDocument{
			{ID: "d1", Text: "Alice owns rollback."},
			{ID: "d2", Text: "Bob owns docs."},
			{ID: "d3", Text: "Carol is primary rollback lead."},
		},
	})
	if err != nil {
		t.Fatalf("third rerank: %v", err)
	}
	if httpCalls.Load() != 2 {
		t.Fatalf("expected 2 total calls after partial miss, got %d", httpCalls.Load())
	}
	if len(lastSubmitted) != 1 || lastSubmitted[0] != "Carol is primary rollback lead." {
		t.Fatalf("expected only uncached doc sent upstream, got %v", lastSubmitted)
	}
	if len(third) != 3 || third[0].DocumentID != "d3" || third[1].DocumentID != "d1" || third[2].DocumentID != "d2" {
		t.Fatalf("unexpected merged partial-hit ranking: %+v", third)
	}

	// Different user must not share cache entries.
	if _, err := service.Rerank(context.Background(), domain.RerankInput{
		UserID: "user-2",
		Query:  "rollback owner",
		TopN:   2,
		Documents: []domain.RerankDocument{
			{ID: "d1", Text: "Alice owns rollback."},
			{ID: "d2", Text: "Bob owns docs."},
		},
	}); err != nil {
		t.Fatalf("user-2 rerank: %v", err)
	}
	if httpCalls.Load() != 3 {
		t.Fatalf("expected cache isolation across users, got %d calls", httpCalls.Load())
	}
}

func TestServicePrepareQueryLocalMLXOnly(t *testing.T) {
	t.Parallel()

	var (
		mu          sync.Mutex
		gotQuery    string
		gotModels   []string
		cloudCalled atomic.Int32
		done        = make(chan struct{}, 1)
	)
	mlxServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/rerank/prepare" {
			t.Errorf("unexpected MLX path %q", r.URL.Path)
			http.Error(w, "bad path", http.StatusNotFound)
			return
		}
		var body struct {
			Query  string   `json:"query"`
			Models []string `json:"models"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Errorf("decode prepare payload: %v", err)
			return
		}
		mu.Lock()
		gotQuery = body.Query
		gotModels = body.Models
		mu.Unlock()
		w.WriteHeader(http.StatusAccepted)
		_ = json.NewEncoder(w).Encode(map[string]any{"status": "accepted"})
		select {
		case done <- struct{}{}:
		default:
		}
	}))
	defer mlxServer.Close()

	cloudServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		cloudCalled.Add(1)
		w.WriteHeader(http.StatusOK)
	}))
	defer cloudServer.Close()

	service := NewService(provider.StaticConfigResolver{
		domain.ProviderMLX:    {BaseURL: mlxServer.URL, APIKey: "mlx-key"},
		domain.ProviderCohere: {BaseURL: cloudServer.URL, APIKey: "cohere-key"},
	}, "mlx:qwen3-0.6b", 0)

	service.PrepareQuery(context.Background(), "where did Alice go?", []string{
		"mlx:qwen3-0.6b",
		"mlx:qwen3-4b",
		"mlx:qwen3-0.6b",
		"cohere:rerank-v3.5",
	})

	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for MLX /rerank/prepare")
	}

	mu.Lock()
	defer mu.Unlock()
	if gotQuery != "where did Alice go?" || len(gotModels) != 2 || gotModels[0] != "qwen3-0.6b" || gotModels[1] != "qwen3-4b" {
		t.Fatalf("unexpected prepare payload: query=%q models=%v", gotQuery, gotModels)
	}
	if cloudCalled.Load() != 0 {
		t.Fatalf("PrepareQuery must not call cloud rerankers, got %d calls", cloudCalled.Load())
	}
}

func TestServiceRerankCascadeSingleCallCachingAndFallback(t *testing.T) {
	t.Parallel()

	var (
		cascadeCalls atomic.Int32
		rerankCalls  atomic.Int32
		failStage2   atomic.Bool
	)
	mlxServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/rerank/cascade":
			cascadeCalls.Add(1)
			var req struct {
				Stage1Model string   `json:"stage1_model"`
				Stage2Model string   `json:"stage2_model"`
				Query       string   `json:"query"`
				Documents   []string `json:"documents"`
				DocumentIDs []string `json:"document_ids"`
				PromoteK    int      `json:"promote_k"`
			}
			if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			if req.Stage1Model != "qwen3-0.6b" || req.Stage2Model != "qwen3-4b" || req.PromoteK != 2 || len(req.DocumentIDs) != 3 {
				http.Error(w, "unexpected cascade payload", http.StatusBadRequest)
				return
			}
			resp := map[string]any{
				"stage1_results": []map[string]any{
					{"index": 2, "relevance_score": 0.90},
					{"index": 0, "relevance_score": 0.70},
					{"index": 1, "relevance_score": 0.10},
				},
				"meta": map[string]any{"stage1_ms": 12.5, "stage2_ms": 34.5},
			}
			if failStage2.Load() {
				resp["stage2_error"] = "stage2 temporarily unloaded"
			} else {
				resp["stage2_results"] = []map[string]any{
					{"index": 0, "relevance_score": 0.96},
					{"index": 2, "relevance_score": 0.62},
				}
			}
			_ = json.NewEncoder(w).Encode(resp)
		case "/rerank":
			rerankCalls.Add(1)
			_ = json.NewEncoder(w).Encode(map[string]any{"results": []map[string]any{}})
		default:
			http.Error(w, "not found", http.StatusNotFound)
		}
	}))
	defer mlxServer.Close()

	service := NewService(provider.StaticConfigResolver{
		domain.ProviderMLX:    {BaseURL: mlxServer.URL, APIKey: "mlx-key"},
		domain.ProviderCohere: {BaseURL: mlxServer.URL, APIKey: "cohere-key"},
	}, "mlx:qwen3-0.6b", 0)

	docs := []domain.RerankDocument{
		{ID: "d0", Text: "Alice visited Kyoto."},
		{ID: "d1", Text: "Bob likes tea."},
		{ID: "d2", Text: "Alice planned a trip to Japan."},
	}

	// Mixed MLX + Cloud must return supported=false without hitting /rerank/cascade.
	if _, supported, err := service.RerankCascade(context.Background(), domain.RerankCascadeInput{
		UserID:      "u1",
		Query:       "Where did Alice travel?",
		Stage1Model: "mlx:qwen3-0.6b",
		Stage2Model: "cohere:rerank-v3.5",
		PromoteK:    2,
		Documents:   docs,
	}); err != nil || supported {
		t.Fatalf("expected mixed provider cascade unsupported, got supported=%v err=%v", supported, err)
	}

	// Cold MLX+MLX cascade uses single HTTP /rerank/cascade and populates both stage caches.
	out, supported, err := service.RerankCascade(context.Background(), domain.RerankCascadeInput{
		UserID:      "u1",
		Query:       "Where did Alice travel?",
		Stage1Model: "mlx:qwen3-0.6b",
		Stage2Model: "mlx:qwen3-4b",
		PromoteK:    2,
		Documents:   docs,
	})
	if err != nil || !supported || out.Stage2Err != nil {
		t.Fatalf("cold MLX cascade failed: out=%+v supported=%v err=%v", out, supported, err)
	}
	if cascadeCalls.Load() != 1 || len(out.Stage1Results) != 3 || len(out.Stage2Results) != 2 {
		t.Fatalf("unexpected cascade result: calls=%d out=%+v", cascadeCalls.Load(), out)
	}
	if out.Stage2Results[0].DocumentID != "d0" || out.Stage2Results[0].Score != 0.96 {
		t.Fatalf("unexpected stage2 top hit: %+v", out.Stage2Results)
	}

	// Subsequent single-stage Rerank on Stage-2 cached docs must hit scoreCache (0 HTTP calls!).
	cachedS2, err := service.Rerank(context.Background(), domain.RerankInput{
		UserID:    "u1",
		Query:     "Where did Alice travel?",
		Model:     "mlx:qwen3-4b",
		Documents: []domain.RerankDocument{docs[0], docs[2]},
	})
	if err != nil || rerankCalls.Load() != 0 || len(cachedS2) != 2 || cachedS2[0].DocumentID != "d0" {
		t.Fatalf("expected stage2 scoreCache hit after cascade, got calls=%d res=%+v err=%v", rerankCalls.Load(), cachedS2, err)
	}

	// Warm Stage-1 cache returns supported=false so caller reuses cached scores cleanly.
	if _, warmSupported, err := service.RerankCascade(context.Background(), domain.RerankCascadeInput{
		UserID:      "u1",
		Query:       "Where did Alice travel?",
		Stage1Model: "mlx:qwen3-0.6b",
		Stage2Model: "mlx:qwen3-4b",
		PromoteK:    2,
		Documents:   docs,
	}); err != nil || warmSupported {
		t.Fatalf("expected warm cache to defer to standard cached path, got supported=%v err=%v", warmSupported, err)
	}

	// Stage-2 failure inside /rerank/cascade retains valid Stage-1 results + sets Stage2Err.
	failStage2.Store(true)
	degraded, supported, err := service.RerankCascade(context.Background(), domain.RerankCascadeInput{
		UserID:      "u2",
		Query:       "Where did Alice travel?",
		Stage1Model: "mlx:qwen3-0.6b",
		Stage2Model: "mlx:qwen3-4b",
		PromoteK:    2,
		Documents:   docs,
	})
	if err != nil || !supported || degraded.Stage2Err == nil || len(degraded.Stage1Results) != 3 {
		t.Fatalf("expected stage2 degraded result with stage1 preserved, got out=%+v supported=%v err=%v", degraded, supported, err)
	}
}
