package memory

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"strings"
	"testing"
	"time"

	memorystore "memstation/apps/server/internal/store/sql/memory"

	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/ports"
)

type rerankFunc func(context.Context, domain.RerankInput) ([]domain.RerankResult, error)

func (f rerankFunc) Rerank(ctx context.Context, input domain.RerankInput) ([]domain.RerankResult, error) {
	return f(ctx, input)
}

func TestRerankValidatesBatchAtomically(t *testing.T) {
	for _, tc := range []struct {
		name    string
		results []domain.RerankResult
		err     error
		reason  string
	}{
		{"unknown document", []domain.RerankResult{{DocumentID: "a", Score: .8}, {DocumentID: "other-user", Score: 1}}, nil, "invalid_response"},
		{"duplicate", []domain.RerankResult{{DocumentID: "a", Score: .8}, {DocumentID: "a", Score: .9}}, nil, "invalid_response"},
		{"nan", []domain.RerankResult{{DocumentID: "a", Score: .8}, {DocumentID: "b", Score: math.NaN()}}, nil, "invalid_response"},
		{"infinity", []domain.RerankResult{{DocumentID: "a", Score: .8}, {DocumentID: "b", Score: math.Inf(1)}}, nil, "invalid_response"},
		{"negative", []domain.RerankResult{{DocumentID: "a", Score: .8}, {DocumentID: "b", Score: -.1}}, nil, "invalid_response"},
		{"unbounded", []domain.RerankResult{{DocumentID: "a", Score: .8}, {DocumentID: "b", Score: 1.1}}, nil, "invalid_response"},
		{"partial", []domain.RerankResult{{DocumentID: "a", Score: .8}}, nil, "incomplete_response"},
		{"empty", nil, nil, "incomplete_response"},
		{"provider failure", nil, errors.New("private upstream prompt or credential"), "provider_error"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			e := NewEngine(nil, nil)
			e.SetRerankConfig(RerankConfig{Model: "test:model"})
			e.SetReranker(rerankFunc(func(context.Context, domain.RerankInput) ([]domain.RerankResult, error) { return tc.results, tc.err }))
			scores, ranks, d := e.rerankCandidates(context.Background(), domain.SearchInput{Query: "owner?", TopN: 2}, []searchCandidate{
				{Document: domain.MemoryDocument{NodeID: "a", Content: "first"}},
				{Document: domain.MemoryDocument{NodeID: "b", Content: "second"}},
			})
			if len(scores) != 0 || len(ranks) != 0 || d.Status != "degraded" || d.Reason != tc.reason || d.Candidates != 2 || d.Scored != 0 {
				t.Fatalf("partially applied invalid rerank: scores=%v ranks=%v diagnostics=%+v", scores, ranks, d)
			}
			raw, err := json.Marshal(d)
			if err != nil || strings.Contains(string(raw), "private") {
				t.Fatalf("unsafe diagnostics: %s, %v", raw, err)
			}
		})
	}
}

func TestRerankBudgetAndZeroScore(t *testing.T) {
	e := NewEngine(nil, nil)
	e.SetRerankConfig(RerankConfig{Model: "test:model", MinCandidates: 2, MaxCandidates: 2})
	e.SetReranker(rerankFunc(func(_ context.Context, in domain.RerankInput) ([]domain.RerankResult, error) {
		if len(in.Documents) != 2 || in.TopN != 2 || in.Documents[0].ID != "a" || in.Documents[1].ID != "b" {
			t.Fatalf("unstable or unbounded candidates: %+v", in)
		}
		return []domain.RerankResult{{DocumentID: "a", Score: 0}, {DocumentID: "b", Score: 1}}, nil
	}))
	scores, ranks, d := e.rerankCandidates(context.Background(), domain.SearchInput{Query: "owner?", TopN: 2}, []searchCandidate{
		{Document: domain.MemoryDocument{NodeID: "c", Content: "third"}},
		{Document: domain.MemoryDocument{NodeID: "b", Content: "second"}},
		{Document: domain.MemoryDocument{NodeID: "a", Content: "first"}},
		{Document: domain.MemoryDocument{NodeID: "a", Content: "duplicate"}},
	})
	if d.Status != "applied" || d.Scored != 2 || ranks["b"] != 1 || ranks["a"] != 2 || scores["a"] != 0 {
		t.Fatalf("valid zero relevance was lost: scores=%v ranks=%v diagnostics=%+v", scores, ranks, d)
	}
}

func TestRerankDisabledUnavailableAndSkippedAreDistinct(t *testing.T) {
	e := NewEngine(nil, nil)
	_, _, d := e.rerankCandidates(context.Background(), domain.SearchInput{}, nil)
	if d.Status != "disabled" {
		t.Fatalf("expected disabled: %+v", d)
	}
	e.SetRerankConfig(RerankConfig{Model: "test:model"})
	_, _, d = e.rerankCandidates(context.Background(), domain.SearchInput{}, nil)
	if d.Status != "degraded" || d.Reason != "unavailable" {
		t.Fatalf("expected unavailable: %+v", d)
	}
	e.SetReranker(rerankFunc(func(context.Context, domain.RerankInput) ([]domain.RerankResult, error) {
		t.Fatal("skipped query reached provider")
		return nil, nil
	}))
	_, _, d = e.rerankCandidates(context.Background(), domain.SearchInput{Query: "owner?"}, nil)
	if d.Status != "skipped" || d.Reason != "insufficient_candidates" {
		t.Fatalf("expected skipped: %+v", d)
	}
}

type fixedRerankVectors struct{ ports.VectorStore }

func (fixedRerankVectors) Search(context.Context, domain.VectorSearchInput) ([]domain.VectorSearchResult, error) {
	return []domain.VectorSearchResult{{NodeID: "a", Score: .9}, {NodeID: "b", Score: .7}}, nil
}

func TestSuccessfulRerankExcludesUnscoredPool(t *testing.T) {
	for _, path := range []string{"vector", "lexical", "historical"} {
		t.Run(path, func(t *testing.T) {
			ctx := context.Background()
			repo := memorystore.NewInMemoryMemoryRepository()
			now := time.Now().UTC()
			for i, id := range []string{"a", "b", "c"} {
				if err := repo.StoreDocument(ctx, domain.MemoryDocument{ID: id, NodeID: id, UserID: "u", ConversationID: "conv", Type: domain.MemoryTypeFact, Content: "owner " + id, Importance: 1 - float64(i)*.05, DecayFactor: 1, CreatedAt: now, UpdatedAt: now}); err != nil {
					t.Fatal(err)
				}
			}
			e := NewEngine(repo, nil)
			e.SetClock(func() time.Time { return now })
			input := domain.SearchInput{UserID: "u", Query: "owner", TopN: 1, IncludeConversation: true}
			if path == "historical" {
				input.AsOf = &now
			}
			// Give all scored documents zero relevance: an unscored document
			// must not win merely by retaining its first-stage score.
			submitted := map[string]bool{}
			e.SetReranker(rerankFunc(func(_ context.Context, in domain.RerankInput) ([]domain.RerankResult, error) {
				out := make([]domain.RerankResult, 0, len(in.Documents))
				for _, d := range in.Documents {
					submitted[d.ID] = true
					out = append(out, domain.RerankResult{DocumentID: d.ID, Score: 0})
				}
				return out, nil
			}))
			// Repository candidate expansion is allowed to exceed the rerank cap.
			e.SetRerankConfig(RerankConfig{Model: "test:model", MinCandidates: 2, MaxCandidates: 2})
			if path == "vector" {
				e.vectors = unboundedRerankVectors{}
			}
			got, err := e.SearchWithVariant(ctx, input, SearchVariantFull)
			if err != nil || got.Rerank.Status != "applied" || got.Rerank.Excluded != 1 || len(got.Result.Memories) != 1 {
				t.Fatalf("pool: %+v %v", got, err)
			}
			for _, d := range got.Result.Memories {
				if !submitted[d.NodeID] {
					t.Fatal("unscored document bypassed reranker")
				}
			}
		})
	}
}

type unboundedRerankVectors struct{ ports.VectorStore }

func (unboundedRerankVectors) Search(context.Context, domain.VectorSearchInput) ([]domain.VectorSearchResult, error) {
	return []domain.VectorSearchResult{{NodeID: "a", Score: .9}, {NodeID: "b", Score: .85}, {NodeID: "c", Score: .8}}, nil
}

func TestCandidateCollectionIsIndependentOfRerankToggle(t *testing.T) {
	e := NewEngine(nil, nil)
	for _, model := range []string{"", "test:model"} {
		e.SetRerankConfig(RerankConfig{Model: model, MinCandidates: 40, MaxCandidates: 50, CandidateMultiplier: 6})
		if got := e.candidateRecallLimit(1); got != 40 {
			t.Fatalf("small top_n narrowed recall: %d", got)
		}
		if got := e.candidateRecallLimit(10); got != 50 {
			t.Fatalf("candidate cap ignored: %d", got)
		}
		if got := e.candidateRecallLimit(100); got != 200 {
			t.Fatalf("final top_n underfilled: %d", got)
		}
	}
}

func TestRerankBudgetDoesNotSilentlyUnderfillRequestedPage(t *testing.T) {
	e := NewEngine(nil, nil)
	e.SetRerankConfig(RerankConfig{Model: "test:model", MinCandidates: 2, MaxCandidates: 2})
	e.SetReranker(rerankFunc(func(context.Context, domain.RerankInput) ([]domain.RerankResult, error) {
		t.Fatal("request exceeds configured inference budget")
		return nil, nil
	}))
	_, ranks, d := e.rerankCandidates(context.Background(), domain.SearchInput{Query: "owner", TopN: 3}, nil)
	if d.Status != "skipped" || d.Reason != "candidate_budget_below_top_n" || !rerankEligible("unscored", ranks, d) {
		t.Fatalf("must retain first-stage results without exceeding inference budget: %+v", d)
	}
}

func TestRerankChannelReservationsPreserveComplementaryEvidence(t *testing.T) {
	// Three broad lexical hits outrank two strong dense-only candidates under
	// max-score fusion. A three-document pool must retain both signal sources.
	ordered := []searchCandidate{
		{Document: domain.MemoryDocument{NodeID: "lexical-a", Content: "a"}, KeywordScore: .95, PreliminaryScore: .95},
		{Document: domain.MemoryDocument{NodeID: "lexical-b", Content: "b"}, KeywordScore: .94, PreliminaryScore: .94},
		{Document: domain.MemoryDocument{NodeID: "lexical-c", Content: "c"}, KeywordScore: .93, PreliminaryScore: .93},
		{Document: domain.MemoryDocument{NodeID: "dense-a", Content: "d"}, BaseSemanticScore: .8, PreliminaryScore: .8},
		{Document: domain.MemoryDocument{NodeID: "dense-b", Content: "e"}, BaseSemanticScore: .7, PreliminaryScore: .7},
	}
	got := balanceRerankChannels(ordered, 3)
	if got[0].Document.NodeID != "dense-a" || got[1].Document.NodeID != "lexical-a" || got[2].Document.NodeID != "lexical-b" {
		t.Fatalf("lost channel coverage: %+v", got)
	}
	if ordered[0].Document.NodeID != "lexical-a" {
		t.Fatal("mutated caller pool")
	}
	ordered[0].BaseSemanticScore = .9
	got = balanceRerankChannels(ordered, 3)
	seen := map[string]bool{}
	for _, c := range got {
		if seen[c.Document.NodeID] {
			t.Fatal("overlap duplicated candidate")
		}
		seen[c.Document.NodeID] = true
	}
}

func TestLexicalTypesFilteredBeforeCandidateBudget(t *testing.T) {
	ctx := context.Background()
	repo := memorystore.NewInMemoryMemoryRepository()
	for i := 0; i < 20; i++ {
		id := fmt.Sprintf("segment-%02d", i)
		if err := repo.StoreDocument(ctx, domain.MemoryDocument{ID: id, NodeID: id, UserID: "u", Type: domain.MemoryTypeSegment, Content: "northern telescope expedition", Importance: 1, DecayFactor: 1}); err != nil {
			t.Fatal(err)
		}
	}
	if err := repo.StoreDocument(ctx, domain.MemoryDocument{ID: "fact", NodeID: "fact", UserID: "u", Type: domain.MemoryTypeFact, Content: "telescope", Importance: 1, DecayFactor: 1}); err != nil {
		t.Fatal(err)
	}
	e := NewEngine(repo, nil)
	e.SetRerankConfig(RerankConfig{MinCandidates: 2, MaxCandidates: 2})
	got, err := e.Search(ctx, domain.SearchInput{UserID: "u", Query: "northern telescope expedition", TopN: 1})
	if err != nil || len(got.Memories) != 1 || got.Memories[0].ID != "fact" {
		t.Fatalf("hidden segments consumed fact budget: %+v %v", got, err)
	}
}

func TestRerankFallbackAndCancellationAcrossSearchPaths(t *testing.T) {
	for _, path := range []string{"vector", "lexical", "historical"} {
		t.Run(path, func(t *testing.T) {
			ctx := context.Background()
			repo := memorystore.NewInMemoryMemoryRepository()
			now := time.Date(2026, 10, 25, 0, 0, 0, 0, time.UTC)
			for _, id := range []string{"a", "b"} {
				if err := repo.StoreDocument(ctx, domain.MemoryDocument{ID: id, NodeID: id, UserID: "u", Type: domain.MemoryTypeFact, Content: "owner " + id, Importance: 1, DecayFactor: 1, CreatedAt: now, UpdatedAt: now}); err != nil {
					t.Fatal(err)
				}
			}
			e := NewEngine(repo, nil)
			e.SetClock(func() time.Time { return now })
			input := domain.SearchInput{UserID: "u", Query: "owner", TopN: 2}
			if path == "vector" {
				e.vectors = fixedRerankVectors{}
			}
			if path == "historical" {
				input.AsOf = &now
			}
			before, err := e.SearchWithVariant(ctx, input, SearchVariantFull)
			if err != nil || len(before.Result.Memories) != 2 {
				t.Fatalf("baseline: %+v %v", before, err)
			}
			e.SetRerankConfig(RerankConfig{Model: "test:model"})
			e.SetReranker(rerankFunc(func(context.Context, domain.RerankInput) ([]domain.RerankResult, error) {
				return []domain.RerankResult{{DocumentID: "a", Score: 1}}, nil
			}))
			after, err := e.SearchWithVariant(ctx, input, SearchVariantFull)
			if err != nil || after.Rerank.Status != "degraded" || after.Rerank.Reason != "incomplete_response" || len(after.Result.Memories) != 2 {
				t.Fatalf("fallback diagnostics: %+v %v", after, err)
			}
			for _, doc := range after.Result.Memories {
				for _, original := range before.Result.Memories {
					if doc.ID == original.ID && doc.EffectiveScore != original.EffectiveScore {
						t.Fatal("partial rerank changed fallback scores")
					}
				}
			}
			canceled, cancel := context.WithCancel(ctx)
			defer cancel()
			e.SetReranker(rerankFunc(func(context.Context, domain.RerankInput) ([]domain.RerankResult, error) {
				cancel()
				return nil, context.Canceled
			}))
			if _, err = e.SearchWithVariant(canceled, input, SearchVariantFull); !errors.Is(err, context.Canceled) {
				t.Fatalf("caller cancellation hidden by fallback: %v", err)
			}
		})
	}
}

func TestTwoStageCascadeRerank(t *testing.T) {
	t.Run("promotes_top_k_and_caps_tail", func(t *testing.T) {
		e := NewEngine(nil, nil)
		e.SetRerankConfig(RerankConfig{
			Model:         "mlx:fast-0.6b",
			Stage2Model:   "mlx:precision-4b",
			CascadeTopK:   3,
			MinCandidates: 5,
			MaxCandidates: 10,
		})
		var calls []string
		e.SetReranker(rerankFunc(func(_ context.Context, in domain.RerankInput) ([]domain.RerankResult, error) {
			calls = append(calls, fmt.Sprintf("%s:%d", in.Model, len(in.Documents)))
			out := make([]domain.RerankResult, 0, len(in.Documents))
			if in.Model == "mlx:fast-0.6b" {
				// Stage 1 promotes d3, d4, d5; drops d1, d2 to tail.
				stage1 := map[string]float64{"d1": 0.1, "d2": 0.2, "d3": 0.7, "d4": 0.8, "d5": 0.9}
				for _, d := range in.Documents {
					out = append(out, domain.RerankResult{DocumentID: d.ID, Score: stage1[d.ID]})
				}
				return out, nil
			}
			// Stage 2 re-orders promoted top-3: d3 wins over d5 and d4.
			stage2 := map[string]float64{"d3": 0.95, "d4": 0.40, "d5": 0.60}
			for _, d := range in.Documents {
				out = append(out, domain.RerankResult{DocumentID: d.ID, Score: stage2[d.ID]})
			}
			return out, nil
		}))

		candidates := make([]searchCandidate, 0, 5)
		for _, id := range []string{"d1", "d2", "d3", "d4", "d5"} {
			candidates = append(candidates, searchCandidate{
				Document: domain.MemoryDocument{NodeID: id, Content: "content " + id},
			})
		}
		scores, ranks, d := e.rerankCandidates(context.Background(), domain.SearchInput{Query: "test", TopN: 2}, candidates)
		if d.Status != "applied" || d.Reason != "" || d.Scored != 5 || d.Stage2Candidates != 3 {
			t.Fatalf("unexpected cascade diagnostics: %+v", d)
		}
		if len(calls) != 2 || calls[0] != "mlx:fast-0.6b:5" || calls[1] != "mlx:precision-4b:3" {
			t.Fatalf("unexpected stage calls: %v", calls)
		}
		if ranks["d3"] != 1 || ranks["d5"] != 2 || ranks["d4"] != 3 {
			t.Fatalf("stage 2 ordering not preserved: ranks=%v", ranks)
		}
		if scores["d3"] != 0.95 || scores["d5"] != 0.60 || scores["d4"] != 0.40 {
			t.Fatalf("stage 2 exact scores not preserved: scores=%v", scores)
		}
		if scores["d2"] >= scores["d4"] || scores["d1"] >= scores["d4"] || scores["d2"] > 0.01 {
			t.Fatalf("tail scores not strictly capped below stage 2: scores=%v", scores)
		}
	})

	t.Run("skips_stage1_when_pool_within_cascade_top_k", func(t *testing.T) {
		e := NewEngine(nil, nil)
		e.SetRerankConfig(RerankConfig{
			Model:         "mlx:fast-0.6b",
			Stage2Model:   "cohere:rerank-v3.5",
			CascadeTopK:   20,
			MinCandidates: 2,
			MaxCandidates: 50,
		})
		var calledModels []string
		e.SetReranker(rerankFunc(func(_ context.Context, in domain.RerankInput) ([]domain.RerankResult, error) {
			calledModels = append(calledModels, in.Model)
			out := make([]domain.RerankResult, 0, len(in.Documents))
			for i, d := range in.Documents {
				out = append(out, domain.RerankResult{DocumentID: d.ID, Score: 0.9 - float64(i)*0.1})
			}
			return out, nil
		}))

		candidates := []searchCandidate{
			{Document: domain.MemoryDocument{NodeID: "a", Content: "first"}},
			{Document: domain.MemoryDocument{NodeID: "b", Content: "second"}},
			{Document: domain.MemoryDocument{NodeID: "c", Content: "third"}},
		}
		_, _, d := e.rerankCandidates(context.Background(), domain.SearchInput{Query: "q", TopN: 2}, candidates)
		if d.Status != "applied" || len(calledModels) != 1 || calledModels[0] != "cohere:rerank-v3.5" {
			t.Fatalf("expected direct stage-2 bypass, got models=%v diag=%+v", calledModels, d)
		}
	})

	t.Run("falls_back_to_stage1_when_stage2_fails", func(t *testing.T) {
		e := NewEngine(nil, nil)
		e.SetRerankConfig(RerankConfig{
			Model:         "mlx:fast-0.6b",
			Stage2Model:   "cohere:rerank-v3.5",
			CascadeTopK:   2,
			MinCandidates: 4,
			MaxCandidates: 10,
		})
		e.SetReranker(rerankFunc(func(_ context.Context, in domain.RerankInput) ([]domain.RerankResult, error) {
			if in.Model == "cohere:rerank-v3.5" {
				return nil, errors.New("upstream 503")
			}
			stage1 := map[string]float64{"a": 0.1, "b": 0.9, "c": 0.5, "d": 0.2}
			out := make([]domain.RerankResult, 0, len(in.Documents))
			for _, doc := range in.Documents {
				out = append(out, domain.RerankResult{DocumentID: doc.ID, Score: stage1[doc.ID]})
			}
			return out, nil
		}))

		candidates := []searchCandidate{
			{Document: domain.MemoryDocument{NodeID: "a", Content: "a"}},
			{Document: domain.MemoryDocument{NodeID: "b", Content: "b"}},
			{Document: domain.MemoryDocument{NodeID: "c", Content: "c"}},
			{Document: domain.MemoryDocument{NodeID: "d", Content: "d"}},
		}
		scores, ranks, d := e.rerankCandidates(context.Background(), domain.SearchInput{Query: "q", TopN: 2}, candidates)
		if d.Status != "applied" || d.Reason != "stage2_degraded" || ranks["b"] != 1 || scores["b"] != 0.9 {
			t.Fatalf("expected clean fallback to stage 1 scores, got scores=%v ranks=%v diag=%+v", scores, ranks, d)
		}
	})
}

type cascadeCapableReranker struct {
	prepareCalls int
	prepareQuery string
	prepareMods  []string
	cascadeCalls int
	rerankCalls  int
	stage2Err    error
}

func (c *cascadeCapableReranker) PrepareQuery(_ context.Context, query string, models []string) {
	c.prepareCalls++
	c.prepareQuery = query
	c.prepareMods = append([]string(nil), models...)
}

func (c *cascadeCapableReranker) Rerank(_ context.Context, _ domain.RerankInput) ([]domain.RerankResult, error) {
	c.rerankCalls++
	return nil, errors.New("unexpected separate rerank call")
}

func (c *cascadeCapableReranker) RerankCascade(_ context.Context, in domain.RerankCascadeInput) (domain.RerankCascadeOutput, bool, error) {
	c.cascadeCalls++
	stage1Map := map[string]float64{"d1": 0.1, "d2": 0.2, "d3": 0.7, "d4": 0.8, "d5": 0.9}
	stage2Map := map[string]float64{"d3": 0.95, "d4": 0.40, "d5": 0.60}
	out := domain.RerankCascadeOutput{
		Stage1Millis: 8.5,
		Stage2Millis: 24.0,
		Stage2Err:    c.stage2Err,
	}
	for i, d := range in.Documents {
		out.Stage1Results = append(out.Stage1Results, domain.RerankResult{DocumentID: d.ID, Index: i, Score: stage1Map[d.ID]})
		if c.stage2Err == nil {
			if s2, ok := stage2Map[d.ID]; ok {
				out.Stage2Results = append(out.Stage2Results, domain.RerankResult{DocumentID: d.ID, Index: i, Score: s2})
			}
		}
	}
	return out, true, nil
}

func TestEngineSingleCallCascadeAndPrewarmParity(t *testing.T) {
	e := NewEngine(nil, nil)
	e.SetRerankConfig(RerankConfig{
		Model:         "mlx:fast-0.6b",
		Stage2Model:   "mlx:precision-4b",
		CascadeTopK:   3,
		MinCandidates: 5,
		MaxCandidates: 10,
	})
	stub := &cascadeCapableReranker{}
	e.SetReranker(stub)

	e.prewarmRerankQuery(context.Background(), "test query")
	if stub.prepareCalls != 1 || stub.prepareQuery != "test query" || len(stub.prepareMods) != 2 {
		t.Fatalf("unexpected prewarm call: %+v", stub)
	}

	candidates := make([]searchCandidate, 0, 5)
	for _, id := range []string{"d1", "d2", "d3", "d4", "d5"} {
		candidates = append(candidates, searchCandidate{
			Document: domain.MemoryDocument{NodeID: id, Content: "content " + id},
		})
	}
	scores, ranks, d := e.rerankCandidates(context.Background(), domain.SearchInput{Query: "test query", TopN: 2}, candidates)
	if stub.cascadeCalls != 1 || stub.rerankCalls != 0 {
		t.Fatalf("expected single-call cascade fast path, got cascade=%d rerank=%d", stub.cascadeCalls, stub.rerankCalls)
	}
	if d.Status != "applied" || d.Reason != "" || d.Scored != 5 || d.Stage2Candidates != 3 || d.Stage1Millis != 8.5 || d.Stage2Millis != 24.0 {
		t.Fatalf("unexpected cascade diagnostics: %+v", d)
	}
	if ranks["d3"] != 1 || ranks["d5"] != 2 || ranks["d4"] != 3 || scores["d3"] != 0.95 || scores["d2"] > 0.01 {
		t.Fatalf("cascade parity mismatch: ranks=%v scores=%v", ranks, scores)
	}

	// Verify Stage-2 degraded fallback preserves exact Stage-1 ordering.
	stub.stage2Err = errors.New("stage2 unavailable")
	scores2, ranks2, d2 := e.rerankCandidates(context.Background(), domain.SearchInput{Query: "test query", TopN: 2}, candidates)
	if d2.Status != "applied" || d2.Reason != "stage2_degraded" || ranks2["d5"] != 1 || scores2["d5"] != 0.9 {
		t.Fatalf("unexpected degraded single-call cascade fallback: ranks=%v scores=%v diag=%+v", ranks2, scores2, d2)
	}
}
