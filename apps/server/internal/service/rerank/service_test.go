package rerank

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"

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
