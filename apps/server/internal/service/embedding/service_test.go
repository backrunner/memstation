package embedding

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/provider"
	"memstation/apps/server/internal/security"
	settingsservice "memstation/apps/server/internal/service/settings"
)

func TestServiceEmbedsWithOpenAICompatibleEndpoint(t *testing.T) {
	t.Parallel()

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/v1/embeddings" {
			t.Fatalf("unexpected path: %s", r.URL.Path)
		}
		if got := r.Header.Get("Authorization"); got != "Bearer sk-global" {
			t.Fatalf("unexpected auth header: %s", got)
		}
		var body map[string]any
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Fatalf("decode request: %v", err)
		}
		if got := body["model"]; got != "text-embedding-3-large" {
			t.Fatalf("unexpected model: %v", got)
		}
		if got := body["input"]; got != "hello world" {
			t.Fatalf("unexpected input: %v", got)
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"model": "text-embedding-3-large",
			"data": []map[string]any{{
				"embedding": []float32{0.1, 0.2, 0.3, 0.4},
			}},
			"usage": map[string]any{
				"prompt_tokens": 8,
			},
		})
	}))
	defer server.Close()

	service := NewService(provider.StaticConfigResolver{
		domain.ProviderOpenAICompatible: {
			APIKey:  "sk-global",
			BaseURL: server.URL + "/v1",
		},
	}, settingsservice.NewService(nil, nil, "", "", "", "text-embedding-3-large", 2048), time.Second)

	result, err := service.Embed(context.Background(), domain.EmbeddingInput{
		UserID: "user-1",
		Text:   "hello world",
	})
	if err != nil {
		t.Fatalf("embed: %v", err)
	}
	if result.Model != "text-embedding-3-large" {
		t.Fatalf("unexpected result model: %s", result.Model)
	}
	if result.PromptTokens != 8 {
		t.Fatalf("unexpected prompt tokens: %d", result.PromptTokens)
	}
	if len(result.Vector) != 4 {
		t.Fatalf("unexpected vector size: %d", len(result.Vector))
	}
}

func TestServicePrefersUserEmbeddingModelOverride(t *testing.T) {
	t.Parallel()

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if got := r.Header.Get("Authorization"); got != "Bearer sk-embed" {
			t.Fatalf("unexpected auth header: %s", got)
		}
		var body map[string]any
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Fatalf("decode request: %v", err)
		}
		if got := body["model"]; got != "text-embedding-3-small" {
			t.Fatalf("unexpected model: %v", got)
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"model": "text-embedding-3-small",
			"data": []map[string]any{{
				"embedding": []float32{0.9, 0.8, 0.7},
			}},
		})
	}))
	defer server.Close()

	encryptor, err := security.NewAESGCMEncryptor("embedding-test-master-key")
	if err != nil {
		t.Fatalf("new encryptor: %v", err)
	}
	settings := settingsservice.NewService(nil, encryptor, "", "", "", "text-embedding-3-large", 2048)
	if _, err := settings.UpdateForUser(context.Background(), "user-1", map[string]any{
		"embedding_model": "text-embedding-3-small",
	}); err != nil {
		t.Fatalf("update settings: %v", err)
	}

	service := NewService(provider.StaticConfigResolver{
		domain.ProviderOpenAICompatible: {
			APIKey:  "sk-embed",
			BaseURL: server.URL,
		},
	}, settings, time.Second)

	result, err := service.Embed(context.Background(), domain.EmbeddingInput{
		UserID: "user-1",
		Text:   "remember me",
	})
	if err != nil {
		t.Fatalf("embed: %v", err)
	}
	if result.Model != "text-embedding-3-small" {
		t.Fatalf("unexpected result model: %s", result.Model)
	}
	if len(result.Vector) != 3 {
		t.Fatalf("unexpected vector size: %d", len(result.Vector))
	}
}

func TestServiceEmbedBatchDedupCacheAndOutOfOrderIndices(t *testing.T) {
	t.Parallel()

	var httpCalls atomic.Int32
	var receivedBatchSizes []int
	var mu sync.Mutex

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		httpCalls.Add(1)
		var body struct {
			Model string `json:"model"`
			Input any    `json:"input"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Fatalf("decode request: %v", err)
		}
		var inputs []string
		switch v := body.Input.(type) {
		case string:
			inputs = []string{v}
		case []any:
			for _, item := range v {
				inputs = append(inputs, item.(string))
			}
		default:
			t.Fatalf("unexpected input type %T", body.Input)
		}
		mu.Lock()
		receivedBatchSizes = append(receivedBatchSizes, len(inputs))
		mu.Unlock()

		// Return items in reverse index order to verify index mapping.
		data := make([]map[string]any, 0, len(inputs))
		for i := len(inputs) - 1; i >= 0; i-- {
			data = append(data, map[string]any{
				"index":     i,
				"embedding": []float32{float32(len(inputs[i])), float32(i + 1)},
			})
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"model": body.Model,
			"data":  data,
			"usage": map[string]any{"prompt_tokens": len(inputs) * 4},
		})
	}))
	defer server.Close()

	service := NewService(provider.StaticConfigResolver{
		domain.ProviderOpenAICompatible: {
			APIKey:  "sk-batch",
			BaseURL: server.URL,
		},
	}, nil, 5*time.Second)

	inputs := []domain.EmbeddingInput{
		{UserID: "u1", Model: "embed-v1", Text: "alpha", InputType: domain.EmbeddingInputDocument},
		{UserID: "u1", Model: "embed-v1", Text: "beta-long", InputType: domain.EmbeddingInputDocument},
		{UserID: "u1", Model: "embed-v1", Text: "alpha", InputType: domain.EmbeddingInputDocument},
	}
	results, err := service.EmbedBatch(context.Background(), inputs)
	if err != nil {
		t.Fatalf("EmbedBatch: %v", err)
	}
	if len(results) != 3 {
		t.Fatalf("expected 3 results, got %d", len(results))
	}
	if httpCalls.Load() != 1 {
		t.Fatalf("expected 1 upstream batch call, got %d", httpCalls.Load())
	}
	if len(receivedBatchSizes) != 1 || receivedBatchSizes[0] != 2 {
		t.Fatalf("expected deduped batch size 2, got %v", receivedBatchSizes)
	}
	if results[0].Vector[0] != 5 || results[1].Vector[0] != 9 || results[2].Vector[0] != 5 {
		t.Fatalf("unexpected vectors: %+v", results)
	}
	// Mutating caller vector must not corrupt cache.
	results[0].Vector[0] = 999

	// Second call for cached text must hit LRU cache with 0 upstream calls.
	cached, err := service.Embed(context.Background(), inputs[0])
	if err != nil {
		t.Fatalf("cached Embed: %v", err)
	}
	if httpCalls.Load() != 1 {
		t.Fatalf("expected cache hit with no upstream call, got %d calls", httpCalls.Load())
	}
	if cached.Vector[0] != 5 {
		t.Fatalf("cache was mutated by caller: got %v", cached.Vector)
	}

	// Same text with a different InputType ("query" vs "document") must miss cache.
	qInput := inputs[0]
	qInput.InputType = domain.EmbeddingInputQuery
	if _, err := service.Embed(context.Background(), qInput); err != nil {
		t.Fatalf("query Embed: %v", err)
	}
	if httpCalls.Load() != 2 {
		t.Fatalf("expected separate cache key for query input_type, got %d calls", httpCalls.Load())
	}
}

func TestServiceEmbedCoalescesConcurrentCallers(t *testing.T) {
	t.Parallel()

	var httpCalls atomic.Int32
	gate := make(chan struct{})
	firstEntered := make(chan struct{})
	var firstOnce sync.Once

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		callNum := httpCalls.Add(1)
		if callNum == 1 {
			firstOnce.Do(func() { close(firstEntered) })
			<-gate
		}
		var body struct {
			Model string `json:"model"`
			Input any    `json:"input"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Fatalf("decode: %v", err)
		}
		var inputs []string
		switch v := body.Input.(type) {
		case string:
			inputs = []string{v}
		case []any:
			for _, item := range v {
				inputs = append(inputs, item.(string))
			}
		}
		data := make([]map[string]any, len(inputs))
		for i, text := range inputs {
			data[i] = map[string]any{
				"index":     i,
				"embedding": []float32{float32(len(text)), 1},
			}
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"model": body.Model,
			"data":  data,
		})
	}))
	defer server.Close()

	service := NewService(provider.StaticConfigResolver{
		domain.ProviderOpenAICompatible: {
			APIKey:  "sk-coalesce",
			BaseURL: server.URL,
		},
	}, nil, 5*time.Second)

	const total = 8
	errs := make(chan error, total)
	var wg sync.WaitGroup

	// Launch first caller so it occupies the loopback inFlight=1 slot.
	wg.Go(func() {
		_, err := service.Embed(context.Background(), domain.EmbeddingInput{
			UserID:    "u1",
			Model:     "embed-v1",
			Text:      "doc-0",
			InputType: domain.EmbeddingInputDocument,
		})
		errs <- err
	})
	<-firstEntered

	// Queue 7 concurrent callers while the first request is in flight.
	for i := 1; i < total; i++ {
		i := i
		wg.Go(func() {
			text := fmt.Sprintf("doc-%02d", i)
			res, err := service.Embed(context.Background(), domain.EmbeddingInput{
				UserID:    "u1",
				Model:     "embed-v1",
				Text:      text,
				InputType: domain.EmbeddingInputDocument,
			})
			if err == nil && res.Vector[0] != float32(len(text)) {
				err = fmt.Errorf("wrong vector for %s: %v", text, res.Vector)
			}
			errs <- err
		})
	}
	// Give queued goroutines a brief moment to enqueue onto the coalescer slot.
	deadline := time.Now().Add(time.Second)
	for time.Now().Before(deadline) {
		service.coalesceMu.Lock()
		queued := 0
		for _, slot := range service.coalesce {
			queued += len(slot.waiters)
		}
		service.coalesceMu.Unlock()
		if queued == total-1 {
			break
		}
		time.Sleep(2 * time.Millisecond)
	}
	close(gate)
	wg.Wait()
	close(errs)
	for err := range errs {
		if err != nil {
			t.Fatalf("coalesced embed failed: %v", err)
		}
	}
	if calls := httpCalls.Load(); calls != 2 {
		t.Fatalf("expected 2 HTTP calls (1 leader + 1 coalesced batch of 7), got %d", calls)
	}
}
