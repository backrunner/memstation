package vector

import (
	"context"
	"testing"

	"memstation/apps/server/internal/domain"
)

type mockEmbeddingClient struct {
	results map[string]domain.EmbeddingResult
}

func (s mockEmbeddingClient) Embed(_ context.Context, input domain.EmbeddingInput) (domain.EmbeddingResult, error) {
	key := input.Model + "::" + input.Text
	if result, ok := s.results[key]; ok {
		return result, nil
	}
	return domain.EmbeddingResult{
		Vector: []float32{0.1, 0.1},
		Model:  input.Model,
	}, nil
}

func (s mockEmbeddingClient) EmbedBatch(ctx context.Context, inputs []domain.EmbeddingInput) ([]domain.EmbeddingResult, error) {
	out := make([]domain.EmbeddingResult, len(inputs))
	for i, input := range inputs {
		res, err := s.Embed(ctx, input)
		if err != nil {
			return nil, err
		}
		out[i] = res
	}
	return out, nil
}

func TestPGVectorStoreUsesEmbedderAndFiltersByModel(t *testing.T) {
	t.Parallel()

	store := NewPGVectorStore(nil)
	store.SetEmbedder(mockEmbeddingClient{
		results: map[string]domain.EmbeddingResult{
			"model-a::alpha memory": {Vector: []float32{1, 0}, Model: "model-a"},
			"model-b::beta memory":  {Vector: []float32{0, 1}, Model: "model-b"},
			"model-a::alpha query":  {Vector: []float32{1, 0}, Model: "model-a"},
		},
	})

	if err := store.Upsert(context.Background(), domain.VectorUpsertRequest{
		UserID:           "user-1",
		NodeID:           "node-a",
		NodeType:         "summary",
		EmbeddingVersion: 1,
		EmbeddingModel:   "model-a",
		Content:          "alpha memory",
	}); err != nil {
		t.Fatalf("upsert model-a: %v", err)
	}
	if err := store.Upsert(context.Background(), domain.VectorUpsertRequest{
		UserID:           "user-1",
		NodeID:           "node-b",
		NodeType:         "summary",
		EmbeddingVersion: 1,
		EmbeddingModel:   "model-b",
		Content:          "beta memory",
	}); err != nil {
		t.Fatalf("upsert model-b: %v", err)
	}

	results, err := store.Search(context.Background(), domain.VectorSearchInput{
		UserID:           "user-1",
		Query:            "alpha query",
		TopK:             5,
		EmbeddingVersion: 1,
		EmbeddingModel:   "model-a",
	})
	if err != nil {
		t.Fatalf("search: %v", err)
	}
	if len(results) != 1 {
		t.Fatalf("expected one result, got %d", len(results))
	}
	if results[0].NodeID != "node-a" {
		t.Fatalf("unexpected node id: %s", results[0].NodeID)
	}
}

type countingEmbeddingClient struct {
	singleCalls int
	batchCalls  int
	lastTypes   []string
}

func (c *countingEmbeddingClient) Embed(_ context.Context, input domain.EmbeddingInput) (domain.EmbeddingResult, error) {
	c.singleCalls++
	c.lastTypes = append(c.lastTypes, input.InputType)
	return domain.EmbeddingResult{Vector: []float32{0.6, 0.8}, Model: input.Model}, nil
}

func (c *countingEmbeddingClient) EmbedBatch(_ context.Context, inputs []domain.EmbeddingInput) ([]domain.EmbeddingResult, error) {
	c.batchCalls++
	out := make([]domain.EmbeddingResult, len(inputs))
	for i, input := range inputs {
		c.lastTypes = append(c.lastTypes, input.InputType)
		out[i] = domain.EmbeddingResult{Vector: []float32{float32(len(input.Text)), 1}, Model: input.Model}
	}
	return out, nil
}

func TestPGVectorStoreUpsertBatchDedupAndContentHashReuse(t *testing.T) {
	t.Parallel()

	store := NewPGVectorStore(nil)
	embedder := &countingEmbeddingClient{}
	store.SetEmbedder(embedder)

	// Batch with duplicate content ("Alice") and distinct content ("Bob").
	if err := store.UpsertBatch(context.Background(), []domain.VectorUpsertRequest{
		{UserID: "u1", NodeID: "n1", NodeType: "entity", EmbeddingVersion: 1, EmbeddingModel: "m1", Content: "Alice"},
		{UserID: "u1", NodeID: "n2", NodeType: "entity", EmbeddingVersion: 1, EmbeddingModel: "m1", Content: "Alice"},
		{UserID: "u1", NodeID: "n3", NodeType: "entity", EmbeddingVersion: 1, EmbeddingModel: "m1", Content: "Bob"},
	}); err != nil {
		t.Fatalf("UpsertBatch: %v", err)
	}
	if embedder.batchCalls != 1 || len(embedder.lastTypes) != 2 {
		t.Fatalf("expected 1 deduped batch call of 2 docs, got batchCalls=%d types=%v", embedder.batchCalls, embedder.lastTypes)
	}
	if embedder.lastTypes[0] != domain.EmbeddingInputDocument {
		t.Fatalf("expected document input_type, got %q", embedder.lastTypes[0])
	}

	// Subsequent Upsert of identical content in same scope & model must reuse vector without calling embedder.
	if err := store.Upsert(context.Background(), domain.VectorUpsertRequest{
		UserID: "u1", NodeID: "n4", NodeType: "entity", EmbeddingVersion: 1, EmbeddingModel: "m1", Content: "Alice",
	}); err != nil {
		t.Fatalf("reused Upsert: %v", err)
	}
	if embedder.singleCalls != 0 || embedder.batchCalls != 1 {
		t.Fatalf("expected content-hash vector reuse, got single=%d batch=%d", embedder.singleCalls, embedder.batchCalls)
	}

	// Different model must NOT reuse vector from m1.
	if err := store.Upsert(context.Background(), domain.VectorUpsertRequest{
		UserID: "u1", NodeID: "n5", NodeType: "entity", EmbeddingVersion: 1, EmbeddingModel: "m2", Content: "Alice",
	}); err != nil {
		t.Fatalf("different model Upsert: %v", err)
	}
	if embedder.singleCalls != 1 {
		t.Fatalf("expected embed call for different model, got single=%d", embedder.singleCalls)
	}

	// Query search must propagate query input_type.
	if _, err := store.Search(context.Background(), domain.VectorSearchInput{
		UserID: "u1", Query: "Alice", TopK: 5, EmbeddingVersion: 1, EmbeddingModel: "m1",
	}); err != nil {
		t.Fatalf("Search: %v", err)
	}
	if embedder.lastTypes[len(embedder.lastTypes)-1] != domain.EmbeddingInputQuery {
		t.Fatalf("expected query input_type on search, got %v", embedder.lastTypes)
	}
}
