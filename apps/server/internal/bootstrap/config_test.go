package bootstrap

import (
	"strings"
	"testing"
	"time"
)

func TestEmptyAutoKeyWhitelistDisablesLLMConsolidation(t *testing.T) {
	setTestMemoryEncoderConfig(t)
	t.Setenv("MEMSTATION_KEY_MEMORY_AUTO_KEYS", "")
	cfg, err := LoadConfig()
	if err != nil {
		t.Fatal(err)
	}
	if len(cfg.KeyMemoryAutoKeys) != 0 {
		t.Fatal("empty whitelist unexpectedly enabled automatic writes", cfg.KeyMemoryAutoKeys)
	}
}

func TestLoadConfigRejectsWildcardCredentialedCORSOrigin(t *testing.T) {
	setTestMemoryEncoderConfig(t)
	t.Setenv("MEMSTATION_CORS_ALLOWED_ORIGINS", "*")

	_, err := LoadConfig()
	if err == nil {
		t.Fatal("expected wildcard CORS origin to be rejected")
	}
	if !strings.Contains(err.Error(), "cors_allowed_origins must list explicit origins") {
		t.Fatalf("unexpected error: %v", err)
	}
}

func TestLoadConfigRejectsCrossSiteAdminCookieWithoutSecureFlag(t *testing.T) {
	setTestMemoryEncoderConfig(t)
	t.Setenv("MEMSTATION_SESSION_COOKIE_CROSS_SITE", "true")
	t.Setenv("MEMSTATION_SESSION_COOKIE_SECURE", "false")

	_, err := LoadConfig()
	if err == nil {
		t.Fatal("expected insecure cross-site admin cookie config to be rejected")
	}
	if !strings.Contains(err.Error(), "session_cookie_secure must be true") {
		t.Fatalf("unexpected error: %v", err)
	}
}

func TestRemovedRerankSettingsRejected(t *testing.T) {
	for _, key := range []string{"MEMSTATION_RERANK_SCORE_POLICY", "MEMSTATION_RERANK_BLEND_WEIGHT"} {
		t.Run(key, func(t *testing.T) {
			t.Setenv(key, "")
			if _, err := LoadConfig(); err == nil || !strings.Contains(err.Error(), key) {
				t.Fatalf("removed setting silently ignored: %v", err)
			}
		})
	}
}

func TestMemoryLLMBudgetConfiguration(t *testing.T) {
	setTestMemoryEncoderConfig(t)
	t.Setenv("MEMSTATION_MEMORY_MIN_OUTPUT_TOKENS", "32768")
	t.Setenv("MEMSTATION_MEMORY_MAX_OUTPUT_TOKENS", "131072")
	t.Setenv("MEMSTATION_MEMORY_LLM_TIMEOUT_SECONDS", "600")
	cfg, err := LoadConfig()
	if err != nil || cfg.MemoryMinOutputTokens != 32768 || cfg.MemoryMaxOutputTokens != 131072 || cfg.MemoryLLMTimeout != 10*time.Minute {
		t.Fatal(cfg.MemoryMinOutputTokens, cfg.MemoryMaxOutputTokens, cfg.MemoryLLMTimeout, err)
	}
	t.Setenv("MEMSTATION_MEMORY_MAX_OUTPUT_TOKENS", "16384")
	if _, err = LoadConfig(); err == nil {
		t.Fatal("inverted memory output limits accepted")
	}
}

func setTestMemoryEncoderConfig(t *testing.T) {
	t.Helper()
	t.Setenv("MEMSTATION_MEMORY_PROCESSING_ENDPOINT", "http://127.0.0.1:8092")
	t.Setenv("MEMSTATION_MEMORY_PROCESSING_TOKEN", "test-only-extractor-token")
	t.Setenv("MEMSTATION_MEMORY_PROCESSING_MODEL", "fixture-encoder")
	t.Setenv("MEMSTATION_MEMORY_PROCESSING_REVISION", "fixture-pinned-revision")
}

func TestEntityRecallRequiresConfigurationAndRejectsRemovedSwitch(t *testing.T) {
	setTestMemoryEncoderConfig(t)
	cfg, err := LoadConfig()
	if err != nil || cfg.MemoryProcessing.EntityRecallTimeoutMS != 200 {
		t.Fatalf("mandatory entity recall configuration: %+v %v", cfg.MemoryProcessing, err)
	}
	for _, value := range []string{"true", "false", ""} {
		t.Run("removed_switch_"+value, func(t *testing.T) {
			t.Setenv("MEMSTATION_MEMORY_PROCESSING_ENTITY_RECALL_ENABLED", value)
			if _, err := LoadConfig(); err == nil || !strings.Contains(err.Error(), "unsupported") {
				t.Fatalf("removed switch accepted: %v", err)
			}
		})
	}
	for _, key := range []string{"ENDPOINT", "TOKEN", "MODEL", "REVISION"} {
		t.Setenv("MEMSTATION_MEMORY_PROCESSING_"+key, "")
	}
	if _, err := LoadConfig(); err == nil || !strings.Contains(err.Error(), "MEMSTATION_MEMORY_PROCESSING_ENDPOINT") {
		t.Fatalf("mandatory extractor settings missing without error: %v", err)
	}
}

func TestLocalRerankRuntimeConfigValidation(t *testing.T) {
	setTestMemoryEncoderConfig(t)
	cfg, err := LoadConfig()
	if err != nil {
		t.Fatalf("default config failed: %v", err)
	}
	if cfg.RerankLocalRuntime.Enabled() {
		t.Fatalf("local rerank runtime should default to off, got %q", cfg.RerankLocalRuntime.Mode)
	}

	t.Setenv("MEMSTATION_RERANK_LOCAL_RUNTIME", "auto")
	if _, err := LoadConfig(); err == nil || !strings.Contains(err.Error(), "MEMSTATION_RERANK_LOCAL_MODEL") {
		t.Fatalf("expected missing local model error, got %v", err)
	}

	t.Setenv("MEMSTATION_RERANK_LOCAL_MODEL", "mlx-community/Qwen3-Reranker-4B-mxfp8")
	t.Setenv("MEMSTATION_RERANK_LOCAL_ALIAS", "qwen3-4b-mlx")
	t.Setenv("MEMSTATION_RERANK_LOCAL_MAX_BATCH_DOCS", "16")
	t.Setenv("MEMSTATION_RERANK_LOCAL_PARALLEL", "8")
	cfg, err = LoadConfig()
	if err != nil {
		t.Fatalf("valid local rerank config rejected: %v", err)
	}
	if cfg.RerankLocalRuntime.Mode != "auto" || cfg.RerankLocalRuntime.Alias != "qwen3-4b-mlx" || cfg.RerankLocalRuntime.MaxBatchDocs != 16 || cfg.RerankLocalRuntime.Parallel != 8 {
		t.Fatalf("unexpected local rerank config: %+v", cfg.RerankLocalRuntime)
	}
}
