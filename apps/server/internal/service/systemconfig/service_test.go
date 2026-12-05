package systemconfig

import (
	"context"
	"encoding/json"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"memstation/apps/server/internal/bootstrap"
	"memstation/apps/server/internal/runtimeconfig"
)

func TestBootstrapRejectsPersistedCrossSiteCookieWithoutSecureFlag(t *testing.T) {
	t.Parallel()

	store := runtimeconfig.NewFileStore(filepath.Join(t.TempDir(), "runtime.json"))
	_, err := store.Update(context.Background(), func(state *runtimeconfig.State) error {
		state.System["session_cookie_cross_site"] = json.RawMessage("true")
		return nil
	})
	if err != nil {
		t.Fatalf("seed runtime state: %v", err)
	}

	service := NewService(store, DefaultsFromConfig(validSystemConfig(false)))
	_, err = service.Bootstrap(context.Background())
	if err == nil {
		t.Fatal("expected persisted insecure cross-site cookie config to be rejected")
	}
	if !strings.Contains(err.Error(), "session_cookie_secure must be true") {
		t.Fatalf("unexpected error: %v", err)
	}
}

func TestUpdateRejectsCrossSiteCookieWithoutSecureFlag(t *testing.T) {
	t.Parallel()

	service := NewService(nil, DefaultsFromConfig(validSystemConfig(false)))
	if _, err := service.Bootstrap(context.Background()); err != nil {
		t.Fatalf("bootstrap system config: %v", err)
	}

	_, err := service.Update(context.Background(), map[string]any{
		"session_cookie_cross_site": true,
	})
	if err == nil {
		t.Fatal("expected insecure cross-site cookie update to be rejected")
	}
	if !strings.Contains(err.Error(), "session_cookie_secure must be true") {
		t.Fatalf("unexpected error: %v", err)
	}
}

func TestUpdateAllowsCrossSiteCookieWithSecureFlag(t *testing.T) {
	t.Parallel()

	service := NewService(nil, DefaultsFromConfig(validSystemConfig(true)))
	if _, err := service.Bootstrap(context.Background()); err != nil {
		t.Fatalf("bootstrap system config: %v", err)
	}

	if _, err := service.Update(context.Background(), map[string]any{"session_cookie_cross_site": true}); err != nil {
		t.Fatalf("expected secure cross-site cookie update to succeed: %v", err)
	}
	if !service.LiveSnapshot().SessionCookieCrossSite {
		t.Fatal("expected cross-site cookie flag to be live")
	}
}

func validSystemConfig(sessionCookieSecure bool) bootstrap.Config {
	return bootstrap.Config{
		VectorStoreBackend:        "pgvector",
		ProviderTimeout:           time.Second,
		MaxContextTokens:          4096,
		MaxInjectionTokens:        1024,
		RerankCascadeTopK:         20,
		RerankCandidateMultiplier: 4,
		RerankMinCandidates:       8,
		RerankMaxCandidates:       16,
		CacheTTL:                  time.Minute,
		SessionCookieSecure:       sessionCookieSecure,
		SessionCookieCrossSite:    false,
		Multimodal: bootstrap.MultimodalConfig{
			StorageBackend:   "local",
			StorageLocalRoot: "./data/blobs",
		},
	}
}

func TestRerankModelNamespaceRoundtrip(t *testing.T) {
	ctx := context.Background()
	store := runtimeconfig.NewFileStore(filepath.Join(t.TempDir(), "runtime.json"))
	defaults := DefaultsFromConfig(validSystemConfig(false))
	service := NewService(store, defaults)
	if _, err := service.Bootstrap(ctx); err != nil {
		t.Fatal(err)
	}
	for _, model := range []string{"mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8", "openrouter:qwen/model:tag", "rerank_compatible:local-ranker", ""} {
		if _, err := service.Update(ctx, map[string]any{"rerank_model": model, "rerank_stage2_model": ""}); err != nil {
			t.Fatal(err)
		}
		restored := NewService(store, defaults)
		if _, err := restored.Bootstrap(ctx); err != nil {
			t.Fatal(err)
		}
		if restored.LiveSnapshot().RerankModel != model {
			t.Fatal("rerank model did not persist")
		}
	}

	// Stage 2 cannot be enabled when stage 1 is empty.
	if _, err := service.Update(ctx, map[string]any{
		"rerank_model":        "",
		"rerank_stage2_model": "cohere:rerank-v3.5",
	}); err == nil {
		t.Fatal("expected error when rerank_stage2_model is set without rerank_model")
	}

	// Valid two-stage cascade roundtrip (local MLX stage 1 + cloud/local stage 2).
	if _, err := service.Update(ctx, map[string]any{
		"rerank_model":         "mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8",
		"rerank_stage2_model":  "mlx:mlx-community/Qwen3-Reranker-4B-mxfp8",
		"rerank_cascade_top_k": 25,
	}); err != nil {
		t.Fatalf("two-stage cascade update failed: %v", err)
	}
	restored := NewService(store, defaults)
	if _, err := restored.Bootstrap(ctx); err != nil {
		t.Fatal(err)
	}
	snap := restored.LiveSnapshot()
	if snap.RerankModel != "mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8" ||
		snap.RerankStage2Model != "mlx:mlx-community/Qwen3-Reranker-4B-mxfp8" ||
		snap.RerankCascadeTopK != 25 {
		t.Fatalf("two-stage cascade did not persist cleanly: %+v", snap)
	}
}

func TestUnknownRuntimeFieldsRejected(t *testing.T) {
	for _, key := range []string{"rerank_score_policy", "rerank_blend_weight", "unknown_setting"} {
		for _, value := range []any{nil, "relevance_v1"} {
			if _, err := applyFieldOverrides(Overrides{}, map[string]any{key: value}); err == nil {
				t.Fatalf("accepted removed or unknown field %s", key)
			}
		}
	}
}
