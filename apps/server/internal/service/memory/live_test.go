package memory

import (
	"context"
	"sync/atomic"
	"testing"
	"time"

	memorystore "memstation/apps/server/internal/store/sql/memory"

	"memstation/apps/server/internal/aicall"
	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/ports"
)

type projectedSearchEngine struct {
	ports.MemoryEngine
	document    domain.MemoryDocument
	failureCode string
}

func (e projectedSearchEngine) Search(ctx context.Context, _ domain.SearchInput) (domain.SearchResult, error) {
	if e.failureCode != "" {
		aicall.RecordFailure(ctx, e.failureCode)
	}
	return domain.SearchResult{Memories: []domain.MemoryDocument{e.document}, Total: 1}, nil
}

type liveIdentityRepository struct {
	ports.MemoryRepository
	documents []domain.MemoryDocument
}

func (r liveIdentityRepository) ListDocumentsByNodeIDsInGeneration(context.Context, string, string, []string) ([]domain.MemoryDocument, error) {
	return r.documents, nil
}

func TestHistoricalRecallPreservesProjectionButRequiresLiveIdentity(t *testing.T) {
	now := time.Now().UTC()
	old := domain.MemoryDocument{ID: "fact", NodeID: "node", UserID: "owner", Type: domain.MemoryTypeFact, GenerationID: "generation", Content: "Shanghai", Revision: 1}
	current := old
	current.Content = "Beijing"
	current.Revision = 2
	for _, test := range []struct {
		name          string
		asOf, knownAt *time.Time
		live          []domain.MemoryDocument
		want          int
	}{
		{name: "as_of", asOf: &now, live: []domain.MemoryDocument{current}, want: 1},
		{name: "known_at", knownAt: &now, live: []domain.MemoryDocument{current}, want: 1},
		{name: "current_changed", live: []domain.MemoryDocument{current}},
		{name: "withdrawn_history", asOf: &now},
		{name: "unchanged_current", live: []domain.MemoryDocument{old}, want: 1},
	} {
		t.Run(test.name, func(t *testing.T) {
			service := NewService(projectedSearchEngine{document: old}, liveIdentityRepository{MemoryRepository: memorystore.NewInMemoryMemoryRepository(), documents: test.live})
			got, err := service.Search(context.Background(), domain.SearchInput{UserID: "owner", Query: "where", AsOf: test.asOf, KnownAt: test.knownAt})
			if err != nil || len(got.Memories) != test.want {
				t.Fatalf("recall=%+v err=%v", got, err)
			}
			if test.want > 0 && got.Memories[0].Content != "Shanghai" {
				t.Fatalf("lost historical projection: %+v", got.Memories[0])
			}
		})
	}
	current.Content = old.Content
	service := NewService(projectedSearchEngine{document: old}, liveIdentityRepository{MemoryRepository: memorystore.NewInMemoryMemoryRepository(), documents: []domain.MemoryDocument{current}})
	got, err := service.Search(context.Background(), domain.SearchInput{UserID: "owner", Query: "where"})
	if err != nil || len(got.Memories) != 0 {
		t.Fatalf("revision changed during current recall: %+v %v", got, err)
	}
}

func TestRecallExposesDegradedBrokerResultWithoutDiscardingFallback(t *testing.T) {
	doc := domain.MemoryDocument{ID: "fact", NodeID: "node", UserID: "owner", Type: domain.MemoryTypeFact, Content: "retained fallback", Revision: 1}
	service := NewService(projectedSearchEngine{document: doc, failureCode: "broker_rerank_failed"}, liveIdentityRepository{MemoryRepository: memorystore.NewInMemoryMemoryRepository(), documents: []domain.MemoryDocument{doc}})
	result, err := service.Search(context.Background(), domain.SearchInput{UserID: "owner", Query: "fact"})
	if err != nil || len(result.Memories) != 1 || result.Trace == nil || !result.Trace.Degraded || result.Trace.FailureCode != "broker_rerank_failed" {
		t.Fatalf("degraded result lost: %+v %v", result, err)
	}
}

type countingLiveRepository struct {
	ports.MemoryRepository
	listDocCalls atomic.Int32
	documents    []domain.MemoryDocument
}

func (r *countingLiveRepository) ListDocumentsByNodeIDsInGeneration(_ context.Context, _, _ string, _ []string) ([]domain.MemoryDocument, error) {
	r.listDocCalls.Add(1)
	return r.documents, nil
}

type overlapWatermarkReader struct {
	started chan struct{}
	release chan struct{}
}

func (w *overlapWatermarkReader) Watermarks(ctx context.Context) ([]domain.StreamWatermark, bool, error) {
	close(w.started)
	select {
	case <-w.release:
	case <-ctx.Done():
		return nil, false, ctx.Err()
	}
	return []domain.StreamWatermark{{StreamID: "s1", Accepted: 10, Indexed: 10}}, false, nil
}

type overlapSearchEngine struct {
	ports.MemoryEngine
	doc     domain.MemoryDocument
	started chan struct{}
	release chan struct{}
}

func (e overlapSearchEngine) Search(ctx context.Context, _ domain.SearchInput) (domain.SearchResult, error) {
	// Proves Watermarks was started concurrently BEFORE Search finished.
	select {
	case <-e.started:
		close(e.release)
	case <-time.After(2 * time.Second):
		return domain.SearchResult{}, context.DeadlineExceeded
	}
	return domain.SearchResult{Memories: []domain.MemoryDocument{e.doc}, Total: 1}, nil
}

func TestFusedLiveHydrationSingleReadAndParallelWatermarks(t *testing.T) {
	liveSeed := domain.MemoryDocument{
		ID:           "fact-1",
		NodeID:       "node-1",
		UserID:       "owner",
		Type:         domain.MemoryTypeFact,
		GenerationID: "gen-1",
		Content:      "Alice visited Kyoto",
		Revision:     1,
		Related: []domain.RelatedMemory{
			{NodeID: "rel-live", RelationType: "related_to", Weight: 0.8},
			{NodeID: "rel-revoked", RelationType: "related_to", Weight: 0.7},
		},
	}
	liveRelated := domain.MemoryDocument{
		ID:           "sum-2",
		NodeID:       "rel-live",
		UserID:       "owner",
		Type:         domain.MemoryTypeSummary,
		GenerationID: "gen-1",
		Content:      "Summer travel summary",
		Revision:     1,
	}
	repo := &countingLiveRepository{
		MemoryRepository: memorystore.NewInMemoryMemoryRepository(),
		documents:        []domain.MemoryDocument{liveSeed, liveRelated},
	}
	started := make(chan struct{})
	release := make(chan struct{})
	svc := NewService(overlapSearchEngine{doc: liveSeed, started: started, release: release}, repo)
	svc.SetWatermarks(&overlapWatermarkReader{started: started, release: release})

	got, err := svc.Search(context.Background(), domain.SearchInput{UserID: "owner", Query: "Kyoto"})
	if err != nil {
		t.Fatalf("search failed: %v", err)
	}
	if repo.listDocCalls.Load() != 1 {
		t.Fatalf("expected fused live hydration+revalidation to issue 1 ListDocuments call, got %d", repo.listDocCalls.Load())
	}
	if len(got.Memories) != 1 || len(got.Memories[0].Related) != 1 || got.Memories[0].Related[0].DocumentID != "sum-2" {
		t.Fatalf("expected live related doc hydrated and revoked related doc stripped, got %+v", got.Memories)
	}
	if got.Trace == nil || len(got.Trace.Watermarks) != 1 || got.Trace.Watermarks[0].StreamID != "s1" {
		t.Fatalf("expected concurrent watermarks attached to trace, got %+v", got.Trace)
	}
}
