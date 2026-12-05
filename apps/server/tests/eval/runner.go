package eval

import (
	"context"
	"fmt"
	"sort"
	"sync"
	"time"

	memorystore "memstation/apps/server/internal/store/sql/memory"

	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/ports"
	memoryservice "memstation/apps/server/internal/service/memory"
	vectorstore "memstation/apps/server/internal/store/vector"
)

type RunOptions struct {
	Variants  []memoryservice.SearchVariant `json:"variants,omitempty"`
	TopN      int                           `json:"top_n,omitempty"`
	Embedding EmbeddingOptions              `json:"embedding,omitempty"`
}

type BenchmarkReport struct {
	Coverage     *DatasetCoverage    `json:"coverage,omitempty"`
	Dataset      string              `json:"dataset"`
	Description  string              `json:"description,omitempty"`
	GeneratedAt  time.Time           `json:"generated_at"`
	Embedding    EmbeddingRunInfo    `json:"embedding"`
	Variants     []VariantReport     `json:"variants"`
	Comparisons  []VariantComparison `json:"comparisons,omitempty"`
	Failures     []FailureSample     `json:"failures,omitempty"`
	Performance  *PerformanceReport  `json:"performance,omitempty"`
	Expectations SmokeExpectations   `json:"expectations,omitempty"`
}

type VariantReport struct {
	Variant   memoryservice.SearchVariant `json:"variant"`
	Aggregate AggregateMetrics            `json:"aggregate"`
	Cases     []CaseReport                `json:"cases"`
}

type CaseReport struct {
	Rerank       memoryservice.RerankDiagnostics `json:"rerank"`
	CaseID       string                          `json:"case_id"`
	UserID       string                          `json:"user_id"`
	GenerationID string                          `json:"generation_id,omitempty"`
	Query        string                          `json:"query"`
	Variant      memoryservice.SearchVariant     `json:"variant"`
	TopN         int                             `json:"top_n"`
	Metrics      CaseMetrics                     `json:"metrics"`
	Results      []RankedResult                  `json:"results"`
	Notes        string                          `json:"notes,omitempty"`
	Metadata     map[string]any                  `json:"metadata,omitempty"`
}

type RankedResult struct {
	Rank           int                           `json:"rank"`
	Relevant       bool                          `json:"relevant"`
	Negative       bool                          `json:"negative"`
	Stale          bool                          `json:"stale"`
	Document       domain.MemoryDocument         `json:"document"`
	ScoreBreakdown memoryservice.ScoreComponents `json:"score_breakdown"`
}

type FailureSample struct {
	Variant string   `json:"variant"`
	CaseID  string   `json:"case_id"`
	Reasons []string `json:"reasons"`
}

type harness struct {
	engine    *memoryservice.Engine
	vectors   *vectorstore.PGVectorStore
	repo      *memorystore.InMemoryMemoryRepository
	embedding EmbeddingRunInfo
	observed  *observedEmbeddingClient
}

// The online engine may degrade to lexical retrieval when a vector provider fails.
// A provider quality evaluation must not count that fallback as a model result.
type observedEmbeddingClient struct {
	ports.EmbeddingClient
	mu  sync.Mutex
	err error
}

func (c *observedEmbeddingClient) Embed(ctx context.Context, input domain.EmbeddingInput) (domain.EmbeddingResult, error) {
	result, err := c.EmbeddingClient.Embed(ctx, input)
	if err != nil {
		c.mu.Lock()
		c.err = err
		c.mu.Unlock()
	}
	return result, err
}

func (c *observedEmbeddingClient) EmbedBatch(ctx context.Context, inputs []domain.EmbeddingInput) ([]domain.EmbeddingResult, error) {
	results, err := c.EmbeddingClient.EmbedBatch(ctx, inputs)
	if err != nil {
		c.mu.Lock()
		c.err = err
		c.mu.Unlock()
	}
	return results, err
}

func (h *harness) embeddingError() error {
	if h.observed == nil {
		return nil
	}
	h.observed.mu.Lock()
	defer h.observed.mu.Unlock()
	if h.observed.err != nil {
		return fmt.Errorf("provider embedding failed; lexical fallback is not a quality measurement: %w", h.observed.err)
	}
	return nil
}

func RunBenchmark(ctx context.Context, dataset Dataset, options RunOptions) (BenchmarkReport, error) {
	if err := dataset.Validate(); err != nil {
		return BenchmarkReport{}, err
	}
	variants := options.Variants
	if len(variants) == 0 {
		variants = []memoryservice.SearchVariant{
			memoryservice.SearchVariantFull,
			memoryservice.SearchVariantFullNoRelations,
			memoryservice.SearchVariantSemanticOnly,
			memoryservice.SearchVariantSemanticImportance,
		}
	}
	bench, err := newHarness(ctx, dataset, options.Embedding)
	if err != nil {
		return BenchmarkReport{}, err
	}

	report := BenchmarkReport{
		Coverage:     dataset.Coverage,
		Dataset:      dataset.Name,
		Description:  dataset.Description,
		GeneratedAt:  time.Now().UTC(),
		Embedding:    bench.embedding,
		Expectations: dataset.SmokeExpectations,
	}
	for _, variant := range variants {
		variantReport, failures, err := runVariant(ctx, bench, dataset, variant, options.TopN)
		if err != nil {
			return BenchmarkReport{}, err
		}
		report.Variants = append(report.Variants, variantReport)
		report.Failures = append(report.Failures, failures...)
	}

	report.Comparisons = buildComparisons(report.Variants)
	return report, nil
}

func newHarness(ctx context.Context, dataset Dataset, embeddingOptions EmbeddingOptions) (*harness, error) {
	normalizedEmbedding, err := normalizeEmbeddingOptions(embeddingOptions)
	if err != nil {
		return nil, err
	}
	embedder, err := newEvalEmbeddingClient(normalizedEmbedding)
	if err != nil {
		return nil, err
	}
	return newHarnessWithClient(ctx, dataset, normalizedEmbedding, embedder)
}

func newHarnessWithClient(ctx context.Context, dataset Dataset, normalizedEmbedding EmbeddingOptions, embedder ports.EmbeddingClient) (*harness, error) {
	referenceTime := datasetReferenceTime(dataset)
	repo := memorystore.NewInMemoryMemoryRepository()
	vectors := vectorstore.NewPGVectorStore(nil)
	var observed *observedEmbeddingClient
	if embedder != nil {
		observed = &observedEmbeddingClient{EmbeddingClient: embedder}
		vectors.SetEmbedder(observed)
	}
	for _, item := range dataset.Documents {
		doc := item.ToDomain()
		if doc.CreatedAt.IsZero() {
			doc.CreatedAt = referenceTime
		}
		if doc.UpdatedAt.IsZero() {
			doc.UpdatedAt = referenceTime
		}
		if err := repo.StoreDocument(ctx, doc); err != nil {
			return nil, err
		}
		generationID := doc.GenerationID
		if generationID == "" && doc.Type != domain.MemoryTypeKeyMemory {
			generationID = memorygenCurrentGenerationID(doc.UserID)
		}
		if err := vectors.Upsert(ctx, domain.VectorUpsertRequest{
			GenerationID:     generationID,
			UserID:           doc.UserID,
			NodeID:           doc.NodeID,
			NodeType:         string(doc.Type),
			EmbeddingVersion: 1,
			EmbeddingModel:   normalizedEmbedding.Model,
			Content:          doc.Content,
		}); err != nil {
			return nil, err
		}
	}
	for _, item := range dataset.Relations {
		if err := repo.LinkDocuments(ctx, item.ToDomain()); err != nil {
			return nil, err
		}
	}
	for _, alias := range dataset.Aliases {
		if alias.GenerationID == "" {
			alias.GenerationID = memorygenCurrentGenerationID(alias.UserID)
		}
		if _, err := repo.PutEntityAlias(ctx, alias); err != nil {
			return nil, err
		}
	}
	engine := memoryservice.NewEngine(repo, vectors)
	engine.SetClock(func() time.Time {
		return referenceTime
	})
	return &harness{
		engine:    engine,
		vectors:   vectors,
		repo:      repo,
		embedding: normalizedEmbedding.runInfo(),
		observed:  observed,
	}, nil
}

func datasetReferenceTime(dataset Dataset) time.Time {
	referenceTime := time.Date(2026, 3, 15, 0, 0, 0, 0, time.UTC)
	for _, doc := range dataset.Documents {
		for _, candidate := range []time.Time{doc.UpdatedAt, doc.CreatedAt} {
			if candidate.IsZero() || !candidate.After(referenceTime) {
				continue
			}
			referenceTime = candidate.UTC()
		}
	}
	return referenceTime.Add(24 * time.Hour)
}

func memorygenCurrentGenerationID(userID string) string {
	return "gen:current:" + domain.PersonalWorkspaceID(userID)
}

func runVariant(ctx context.Context, bench *harness, dataset Dataset, variant memoryservice.SearchVariant, topN int) (VariantReport, []FailureSample, error) {
	cases := dataset.SortedQueries()
	report := VariantReport{
		Variant: variant,
		Cases:   make([]CaseReport, 0, len(cases)),
	}
	failures := make([]FailureSample, 0)
	for _, query := range cases {
		limit := query.TopN
		if limit <= 0 && topN > 0 {
			limit = topN
		}
		if limit <= 0 {
			limit = 10
		}
		debug, err := bench.engine.SearchWithVariant(ctx, searchInputForCase(query, limit), variant)
		if err != nil {
			return VariantReport{}, nil, fmt.Errorf("run case %s: %w", query.CaseID, err)
		}
		if err := bench.embeddingError(); err != nil {
			return VariantReport{}, nil, fmt.Errorf("run case %s: %w", query.CaseID, err)
		}
		results := rankResults(query, debug)
		caseReport := CaseReport{
			Rerank:       debug.Rerank,
			CaseID:       query.CaseID,
			UserID:       query.UserID,
			GenerationID: query.GenerationID,
			Query:        query.Query,
			Variant:      variant,
			TopN:         limit,
			Metrics:      computeCaseMetrics(query, results),
			Results:      results,
			Notes:        query.Notes,
			Metadata:     query.Metadata,
		}
		report.Cases = append(report.Cases, caseReport)
		if sample := buildFailure(caseReport); sample != nil {
			failures = append(failures, *sample)
		}
	}
	report.Aggregate = summarizeCases(report.Cases)
	return report, failures, nil
}

func searchInputForCase(query QueryCase, limit int) domain.SearchInput {
	return domain.SearchInput{
		AsOf: query.AsOf, RelationMode: query.RelationMode, EntityScope: query.EntityScope,
		UserID: query.UserID, GenerationID: query.GenerationID, Query: query.Query, TopN: limit,
		IncludeConversation: query.IncludeConversation, IncludeSegments: query.IncludeSegments,
		MemoryTypes: query.MemoryTypes,
	}
}

func rankResults(query QueryCase, debug memoryservice.DebugSearchResult) []RankedResult {
	positives := asSet(query.Positives)
	negatives := asSet(query.Negatives)
	stale := asSet(query.StaleDocumentIDs)
	out := make([]RankedResult, 0, len(debug.Result.Memories))
	for idx, doc := range debug.Result.Memories {
		components := debug.Components[doc.ID]
		_, relevant := positives[doc.ID]
		_, negative := negatives[doc.ID]
		_, staleHit := stale[doc.ID]
		out = append(out, RankedResult{
			Rank:           idx + 1,
			Relevant:       relevant,
			Negative:       negative,
			Stale:          staleHit,
			Document:       doc,
			ScoreBreakdown: components,
		})
	}
	return out
}

func buildFailure(report CaseReport) *FailureSample {
	reasons := make([]string, 0, 4)
	if len(report.Metrics.MissingPositiveIDs) > 0 {
		reasons = append(reasons, "missing_positives")
	}
	if len(report.Metrics.UnexpectedNegativeIDs) > 0 {
		reasons = append(reasons, "unexpected_negative")
	}
	if report.Metrics.WrongUserLeak {
		reasons = append(reasons, "wrong_user_leak")
	}
	if report.Metrics.StaleFactTop3Rate > 0 {
		reasons = append(reasons, "stale_fact_in_top3")
	}
	if len(reasons) == 0 {
		return nil
	}
	return &FailureSample{
		Variant: string(report.Variant),
		CaseID:  report.CaseID,
		Reasons: reasons,
	}
}

func buildComparisons(variants []VariantReport) []VariantComparison {
	if len(variants) < 2 {
		return nil
	}
	indexed := make(map[memoryservice.SearchVariant]VariantReport, len(variants))
	for _, variant := range variants {
		indexed[variant.Variant] = variant
	}
	pairs := [][2]memoryservice.SearchVariant{
		{memoryservice.SearchVariantFullNoRelations, memoryservice.SearchVariantFull},
		{memoryservice.SearchVariantSemanticOnly, memoryservice.SearchVariantSemanticImportance},
		{memoryservice.SearchVariantSemanticImportance, memoryservice.SearchVariantFull},
	}
	comparisons := make([]VariantComparison, 0, len(pairs))
	for _, pair := range pairs {
		baseline, ok := indexed[pair[0]]
		if !ok {
			continue
		}
		candidate, ok := indexed[pair[1]]
		if !ok {
			continue
		}
		comparisons = append(comparisons, compareVariants(baseline, candidate))
	}
	sort.Slice(comparisons, func(i, j int) bool {
		if comparisons[i].BaselineVariant == comparisons[j].BaselineVariant {
			return comparisons[i].CandidateVariant < comparisons[j].CandidateVariant
		}
		return comparisons[i].BaselineVariant < comparisons[j].BaselineVariant
	})
	return comparisons
}

func ValidateSmokeExpectations(report BenchmarkReport) error {
	if report.Expectations == (SmokeExpectations{}) {
		return nil
	}
	full, ok := report.findVariant(memoryservice.SearchVariantFull)
	if !ok {
		return fmt.Errorf("full variant is missing from benchmark report")
	}
	if full.Aggregate.RecallAt3 < report.Expectations.MinRecallAt3 {
		return fmt.Errorf("full recall@3 %.4f is below %.4f", full.Aggregate.RecallAt3, report.Expectations.MinRecallAt3)
	}
	if full.Aggregate.MRR < report.Expectations.MinMRR {
		return fmt.Errorf("full mrr %.4f is below %.4f", full.Aggregate.MRR, report.Expectations.MinMRR)
	}
	if full.Aggregate.NDCGAt5 < report.Expectations.MinNDCGAt5 {
		return fmt.Errorf("full ndcg@5 %.4f is below %.4f", full.Aggregate.NDCGAt5, report.Expectations.MinNDCGAt5)
	}
	if full.Aggregate.NegativeLeakage > report.Expectations.MaxNegativeLeakage {
		return fmt.Errorf("negative leakage %.4f exceeds %.4f", full.Aggregate.NegativeLeakage, report.Expectations.MaxNegativeLeakage)
	}
	if full.Aggregate.WrongUserLeakage > report.Expectations.MaxWrongUserLeakage {
		return fmt.Errorf("wrong-user leakage %.4f exceeds %.4f", full.Aggregate.WrongUserLeakage, report.Expectations.MaxWrongUserLeakage)
	}
	if full.Aggregate.StaleFactTop3Rate > report.Expectations.MaxStaleFactTop3Rate {
		return fmt.Errorf("stale fact top3 rate %.4f exceeds %.4f", full.Aggregate.StaleFactTop3Rate, report.Expectations.MaxStaleFactTop3Rate)
	}
	comparison, ok := report.findComparison(memoryservice.SearchVariantFullNoRelations, memoryservice.SearchVariantFull)
	if report.Expectations.MinRelationExpansionGain > 0 {
		if !ok {
			return fmt.Errorf("full vs full_no_relations comparison is missing")
		}
		if comparison.RelationPositiveGain < report.Expectations.MinRelationExpansionGain {
			return fmt.Errorf("relation expansion gain %.4f is below %.4f", comparison.RelationPositiveGain, report.Expectations.MinRelationExpansionGain)
		}
	}
	return nil
}

func (r BenchmarkReport) findVariant(variant memoryservice.SearchVariant) (VariantReport, bool) {
	for _, item := range r.Variants {
		if item.Variant == variant {
			return item, true
		}
	}
	return VariantReport{}, false
}

func (r BenchmarkReport) findComparison(baseline, candidate memoryservice.SearchVariant) (VariantComparison, bool) {
	for _, item := range r.Comparisons {
		if item.BaselineVariant == string(baseline) && item.CandidateVariant == string(candidate) {
			return item, true
		}
	}
	return VariantComparison{}, false
}

func asSet(values []string) map[string]struct{} {
	if len(values) == 0 {
		return nil
	}
	out := make(map[string]struct{}, len(values))
	for _, value := range values {
		out[value] = struct{}{}
	}
	return out
}
