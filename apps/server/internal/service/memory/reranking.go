package memory

import (
	"context"
	"math"
	"sort"
	"strings"
	"time"

	"go.opentelemetry.io/otel/attribute"

	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/observability"
	"memstation/apps/server/internal/ports"
)

// RerankDiagnostics distinguishes an absent reranker from failed inference and
// genuine zero relevance. Reasons are fixed codes, never provider error bodies.
type RerankDiagnostics struct {
	InputBytes       int                        `json:"input_bytes"`
	MaxDocumentBytes int                        `json:"max_document_bytes"`
	ScorePolicy      string                     `json:"score_policy"`
	Status           string                     `json:"status"`
	Reason           string                     `json:"reason,omitempty"`
	Candidates       int                        `json:"candidates"`
	Scored           int                        `json:"scored"`
	Excluded         int                        `json:"excluded"`
	Selection        string                     `json:"selection,omitempty"`
	Stage1Model      string                     `json:"stage1_model,omitempty"`
	Stage2Model      string                     `json:"stage2_model,omitempty"`
	Stage2Candidates int                        `json:"stage2_candidates,omitempty"`
	Stage1Millis     float64                    `json:"stage1_millis,omitempty"`
	Stage2Millis     float64                    `json:"stage2_millis,omitempty"`
	Millis           float64                    `json:"millis"`
	Admission        RerankAdmissionDiagnostics `json:"admission"`
}

// Counts describe the admission boundary, not answer support or recall quality.
// A source mention can also be query-scored, so these groups can overlap.
type RerankAdmissionCounts struct {
	Available int `json:"available"`
	Submitted int `json:"submitted"`
}

type RerankAdmissionDiagnostics struct {
	QueryScored   RerankAdmissionCounts `json:"query_scored"`
	ExpansionOnly RerankAdmissionCounts `json:"expansion_only"`
	SourceMention RerankAdmissionCounts `json:"source_mention"`
}

// prewarmRerankQuery kicks off non-blocking query-prefix KV warmup on local
// rerankers (e.g. MLX) while DB and entity recall execute.
func (e *Engine) prewarmRerankQuery(ctx context.Context, query string) {
	if e == nil || e.reranker == nil || strings.TrimSpace(query) == "" {
		return
	}
	preparer, ok := e.reranker.(ports.QueryPreparer)
	if !ok {
		return
	}
	cfg := e.RerankConfig()
	if !cfg.enabled() {
		return
	}
	models := []string{cfg.Model}
	if cfg.cascadeEnabled() {
		models = append(models, cfg.Stage2Model)
	}
	preparer.PrepareQuery(ctx, query, models)
}

func (e *Engine) rerankCandidates(ctx context.Context, input domain.SearchInput, candidates []searchCandidate) (scores map[string]float64, ranks map[string]int, diagnostic RerankDiagnostics) {
	scores, ranks = map[string]float64{}, map[string]int{}
	diagnostic.Status, diagnostic.ScorePolicy = "disabled", "hybrid_v2"
	ctx, span := observability.TraceSpan(ctx, "memory.rerank")
	start := time.Now()
	defer func() {
		diagnostic.Millis = float64(time.Since(start).Microseconds()) / 1000
		span.SetAttributes(
			attribute.String("memory.rerank.status", diagnostic.Status),
			attribute.String("memory.rerank.reason", diagnostic.Reason),
			attribute.String("memory.rerank.score_policy", diagnostic.ScorePolicy),
			attribute.Int("memory.rerank.candidates", diagnostic.Candidates),
			attribute.Int("memory.rerank.scored", diagnostic.Scored),
		)
		span.End()
	}()
	if e == nil {
		diagnostic.Reason = "no_engine"
		return
	}
	cfg := e.RerankConfig()
	diagnostic.Selection = cfg.CandidateSelection
	if !cfg.enabled() {
		diagnostic.Reason = "configuration"
		return
	}
	if e.reranker == nil {
		diagnostic.Status, diagnostic.Reason = "degraded", "unavailable"
		return
	}
	diagnostic.Status = "skipped"
	if strings.TrimSpace(input.Query) == "" {
		diagnostic.Reason = "empty_query"
		return
	}
	if input.TopN > cfg.MaxCandidates {
		diagnostic.Reason = "candidate_budget_below_top_n"
		return
	}
	ordered := append([]searchCandidate{}, candidates...)
	sort.Slice(ordered, func(i, j int) bool {
		a, b := ordered[i], ordered[j]
		if a.PreliminaryScore != b.PreliminaryScore {
			return a.PreliminaryScore > b.PreliminaryScore
		}
		if !a.Document.UpdatedAt.Equal(b.Document.UpdatedAt) {
			return a.Document.UpdatedAt.After(b.Document.UpdatedAt)
		}
		return a.Document.NodeID < b.Document.NodeID
	})
	limit := min(cfg.candidateLimit(input.TopN), len(ordered))
	if cfg.CandidateSelection == "balanced" {
		ordered = balanceRerankChannels(ordered, limit)
	}
	documents := make([]domain.RerankDocument, 0, limit)
	allowed := map[string]bool{}
	for _, candidate := range ordered {
		if len(documents) >= limit {
			break
		}
		id, text := candidate.Document.NodeID, rerankDocumentText(candidate.Document)
		if id == "" || text == "" || allowed[id] {
			continue
		}
		allowed[id] = true
		documents = append(documents, domain.RerankDocument{ID: id, Text: text})
		diagnostic.InputBytes += len(text)
		diagnostic.MaxDocumentBytes = max(diagnostic.MaxDocumentBytes, len(text))
	}
	diagnostic.Candidates = len(documents)
	diagnostic.Admission = describeRerankAdmission(candidates, allowed)
	if len(documents) < 2 {
		diagnostic.Reason = "insufficient_candidates"
		return
	}
	diagnostic.Status = "degraded"

	if !cfg.cascadeEnabled() {
		stageStart := time.Now()
		results, failReason := e.runRerankStage(ctx, input.UserID, input.Query, cfg.Model, documents, allowed)
		diagnostic.Stage1Model = cfg.Model
		diagnostic.Stage1Millis = float64(time.Since(stageStart).Microseconds()) / 1000
		if failReason != "" {
			diagnostic.Reason = failReason
			return
		}
		for i, item := range results {
			scores[item.DocumentID], ranks[item.DocumentID] = item.Score, i+1
		}
		diagnostic.Status, diagnostic.Reason, diagnostic.Scored = "applied", "", len(results)
		diagnostic.ScorePolicy = "relevance_v1"
		diagnostic.Excluded = len(candidates) - len(results)
		return
	}

	// Two-stage cascade: when the candidate pool is already within the Stage-2
	// promotion budget, skip Stage 1 completely and score directly with Stage 2.
	diagnostic.Stage1Model = cfg.Model
	diagnostic.Stage2Model = cfg.Stage2Model
	promoteK := min(max(cfg.CascadeTopK, input.TopN), len(documents))
	if len(documents) <= promoteK {
		s2Start := time.Now()
		results, failReason := e.runRerankStage(ctx, input.UserID, input.Query, cfg.Stage2Model, documents, allowed)
		diagnostic.Stage2Candidates = len(documents)
		diagnostic.Stage2Millis = float64(time.Since(s2Start).Microseconds()) / 1000
		if failReason != "" {
			diagnostic.Reason = failReason
			return
		}
		for i, item := range results {
			scores[item.DocumentID], ranks[item.DocumentID] = item.Score, i+1
		}
		diagnostic.Status, diagnostic.Reason, diagnostic.Scored = "applied", "", len(results)
		diagnostic.ScorePolicy = "relevance_v1"
		diagnostic.Excluded = len(candidates) - len(results)
		return
	}

	// Single-call local MLX cascade fast path when both stages reside on the
	// same local runtime and Stage-1 has no cached score hits.
	if cascader, ok := e.reranker.(ports.CascadeReranker); ok {
		cascadeStart := time.Now()
		cascadeOut, supported, cascadeErr := cascader.RerankCascade(ctx, domain.RerankCascadeInput{
			UserID:      input.UserID,
			Query:       input.Query,
			Stage1Model: cfg.Model,
			Stage2Model: cfg.Stage2Model,
			PromoteK:    promoteK,
			Documents:   documents,
		})
		if supported {
			totalMS := float64(time.Since(cascadeStart).Microseconds()) / 1000
			if cascadeOut.Stage1Millis > 0 {
				diagnostic.Stage1Millis = cascadeOut.Stage1Millis
			} else {
				diagnostic.Stage1Millis = totalMS
			}
			if cascadeErr != nil {
				diagnostic.Reason = "provider_error"
				return
			}
			stage1Results, s1Fail := validateAndSortRerankResults(cascadeOut.Stage1Results, len(documents), allowed)
			if s1Fail != "" {
				diagnostic.Reason = s1Fail
				return
			}
			stage2Allowed := make(map[string]bool, promoteK)
			for _, item := range stage1Results[:promoteK] {
				stage2Allowed[item.DocumentID] = true
			}
			diagnostic.Stage2Candidates = len(stage2Allowed)
			diagnostic.Stage2Millis = cascadeOut.Stage2Millis
			if cascadeOut.Stage2Err != nil {
				applySingleStageRerank(scores, ranks, stage1Results, len(candidates), "stage2_degraded", &diagnostic)
				return
			}
			stage2Results, s2Fail := validateAndSortRerankResults(cascadeOut.Stage2Results, len(stage2Allowed), stage2Allowed)
			if s2Fail != "" {
				applySingleStageRerank(scores, ranks, stage1Results, len(candidates), "stage2_degraded", &diagnostic)
				return
			}
			applyCascadeRerankScores(scores, ranks, stage1Results, stage2Results, promoteK, len(candidates), &diagnostic)
			return
		}
	}

	// Stage 1: fast broad filter over the full candidate pool.
	s1Start := time.Now()
	stage1Results, s1Fail := e.runRerankStage(ctx, input.UserID, input.Query, cfg.Model, documents, allowed)
	diagnostic.Stage1Millis = float64(time.Since(s1Start).Microseconds()) / 1000
	if s1Fail != "" {
		diagnostic.Reason = s1Fail
		return
	}

	docByID := make(map[string]domain.RerankDocument, len(documents))
	for _, d := range documents {
		docByID[d.ID] = d
	}
	stage2Docs := make([]domain.RerankDocument, 0, promoteK)
	stage2Allowed := make(map[string]bool, promoteK)
	for _, item := range stage1Results[:promoteK] {
		if d, ok := docByID[item.DocumentID]; ok {
			stage2Docs = append(stage2Docs, d)
			stage2Allowed[d.ID] = true
		}
	}

	// Stage 2: precision reranker over the top-K Stage-1 survivors.
	s2Start := time.Now()
	stage2Results, s2Fail := e.runRerankStage(ctx, input.UserID, input.Query, cfg.Stage2Model, stage2Docs, stage2Allowed)
	diagnostic.Stage2Candidates = len(stage2Docs)
	diagnostic.Stage2Millis = float64(time.Since(s2Start).Microseconds()) / 1000
	if s2Fail != "" {
		// Stage 2 failed (e.g., transient cloud outage), retain validated Stage-1
		// full-pool ordering rather than discarding all reranking signal.
		applySingleStageRerank(scores, ranks, stage1Results, len(candidates), "stage2_degraded", &diagnostic)
		return
	}

	applyCascadeRerankScores(scores, ranks, stage1Results, stage2Results, promoteK, len(candidates), &diagnostic)
	return
}

func applySingleStageRerank(scores map[string]float64, ranks map[string]int, results []domain.RerankResult, totalCandidates int, reason string, diagnostic *RerankDiagnostics) {
	for i, item := range results {
		scores[item.DocumentID], ranks[item.DocumentID] = item.Score, i+1
	}
	diagnostic.Status, diagnostic.Reason, diagnostic.Scored = "applied", reason, len(results)
	diagnostic.ScorePolicy = "relevance_v1"
	diagnostic.Excluded = totalCandidates - len(results)
}

func applyCascadeRerankScores(scores map[string]float64, ranks map[string]int, stage1Results, stage2Results []domain.RerankResult, promoteK, totalCandidates int, diagnostic *RerankDiagnostics) {
	// Top-K survivors keep pure Stage-2 scores & ordering. Tail documents remain
	// strictly below the lowest Stage-2 score so Top-K ordering is 100% Stage-2.
	minStage2 := stage2Results[len(stage2Results)-1].Score
	tailCap := min(minStage2*0.5, 0.01)
	if tailCap < 0 {
		tailCap = 0
	}
	rank := 1
	for _, item := range stage2Results {
		scores[item.DocumentID], ranks[item.DocumentID] = item.Score, rank
		rank++
	}
	for _, item := range stage1Results[promoteK:] {
		tailScore := item.Score * tailCap
		if tailScore > tailCap {
			tailScore = tailCap
		}
		scores[item.DocumentID], ranks[item.DocumentID] = tailScore, rank
		rank++
	}
	diagnostic.Status, diagnostic.Reason, diagnostic.Scored = "applied", "", len(scores)
	diagnostic.ScorePolicy = "relevance_v1"
	diagnostic.Excluded = totalCandidates - len(scores)
}

func validateAndSortRerankResults(results []domain.RerankResult, expectedCount int, allowed map[string]bool) ([]domain.RerankResult, string) {
	// The engine requests every submitted document. Applying a partial batch
	// mixes reranked and unranked candidates without a common score scale.
	if len(results) != expectedCount {
		return nil, "incomplete_response"
	}
	seen := make(map[string]bool, len(results))
	for _, item := range results {
		if !allowed[item.DocumentID] || seen[item.DocumentID] || math.IsNaN(item.Score) || math.IsInf(item.Score, 0) || item.Score < 0 || item.Score > 1 {
			return nil, "invalid_response"
		}
		seen[item.DocumentID] = true
	}
	// Work on our own slice: implementations may cache or reuse their results.
	sorted := append([]domain.RerankResult(nil), results...)
	sort.Slice(sorted, func(i, j int) bool {
		if sorted[i].Score == sorted[j].Score {
			return sorted[i].DocumentID < sorted[j].DocumentID
		}
		return sorted[i].Score > sorted[j].Score
	})
	return sorted, ""
}

func (e *Engine) runRerankStage(ctx context.Context, userID, query, model string, documents []domain.RerankDocument, allowed map[string]bool) ([]domain.RerankResult, string) {
	results, err := e.reranker.Rerank(ctx, domain.RerankInput{
		UserID: userID, Query: query, Model: model,
		TopN: len(documents), Documents: documents,
	})
	if err != nil {
		return nil, "provider_error"
	}
	return validateAndSortRerankResults(results, len(documents), allowed)
}

func describeRerankAdmission(candidates []searchCandidate, submitted map[string]bool) RerankAdmissionDiagnostics {
	var diagnostic RerankAdmissionDiagnostics
	seen := map[string]bool{}
	for _, c := range candidates {
		id := c.Document.NodeID
		if id == "" || seen[id] || rerankDocumentText(c.Document) == "" {
			continue
		}
		seen[id] = true
		count := func(group *RerankAdmissionCounts) {
			group.Available++
			if submitted[id] {
				group.Submitted++
			}
		}
		scored := c.BaseSemanticScore > 0 || c.KeywordScore > 0 || c.EntityScore > 0 || c.RelationExpansion > 0
		if scored {
			count(&diagnostic.QueryScored)
		} else if c.ConversationBoost > 0 || c.SupersessionBoost > 0 {
			count(&diagnostic.ExpansionOnly)
		}
		if c.Document.Type == domain.MemoryTypeEntity && c.Document.Metadata["interpretation"] == "source_mention" {
			count(&diagnostic.SourceMention)
		}
	}
	return diagnostic
}

// Candidate collection uses the same bounded budget with reranking enabled or
// disabled, so toggling the model does not silently change recall coverage.
func (e *Engine) candidateRecallLimit(topN int) int {
	// Preserve the original four-times prefetch when it is wider than the
	// rerank pool, while allowing small final pages to collect enough evidence.
	return max(min(max(topN, 0), 50)*4, e.RerankConfig().candidateLimit(topN))
}

func (cfg RerankConfig) candidateLimit(topN int) int {
	cfg = cfg.normalized()
	// Cap before multiplication to avoid overflow on large internal requests.
	return min(max(min(max(topN, 0), cfg.MaxCandidates)*cfg.CandidateMultiplier, cfg.MinCandidates), cfg.MaxCandidates)
}

// A successful second stage defines the eligible pool. On any failure, retain
// the complete first-stage pool and scores instead of mixing score scales.
func rerankEligible(nodeID string, ranks map[string]int, diagnostic RerankDiagnostics) bool {
	if diagnostic.Status != "applied" {
		return true
	}
	_, ok := ranks[nodeID]
	return ok
}

// Reserve one third of the inference pool for each direct recall channel; fill
// the remainder by the existing preliminary score. A broad lexical match must
// not crowd every strong dense candidate out before the model can see it (or
// vice versa). This changes candidate admission, not the final ranking formula.
func balanceRerankChannels(ordered []searchCandidate, limit int) []searchCandidate {
	quota := limit / 3
	if quota == 0 || len(ordered) <= limit {
		return ordered
	}
	out := make([]searchCandidate, 0, len(ordered))
	seen := map[string]bool{}
	appendCandidate := func(c searchCandidate) bool {
		id := c.Document.NodeID
		if id == "" || seen[id] || rerankDocumentText(c.Document) == "" {
			return false
		}
		seen[id] = true
		out = append(out, c)
		return true
	}
	for _, signal := range []func(searchCandidate) float64{
		func(c searchCandidate) float64 { return c.BaseSemanticScore },
		func(c searchCandidate) float64 { return c.KeywordScore },
		func(c searchCandidate) float64 {
			// Literal mentions route retrieval to their sources. Their bare names
			// must not consume the reservation intended for answer evidence.
			if c.Document.Type == domain.MemoryTypeEntity && c.Document.Metadata["interpretation"] == "source_mention" {
				return 0
			}
			return c.EntityScore
		},
	} {
		channel := append([]searchCandidate(nil), ordered...)
		// Stable sorting preserves the preliminary score and deterministic ID
		// tie breaker within each channel.
		sort.SliceStable(channel, func(i, j int) bool { return signal(channel[i]) > signal(channel[j]) })
		selected := 0
		for _, c := range channel {
			if signal(c) <= 0 || selected >= quota {
				break
			}
			// A shared high-ranking candidate counts toward both reservations.
			if seen[c.Document.NodeID] || appendCandidate(c) {
				selected++
			}
		}
	}
	for _, c := range ordered {
		appendCandidate(c)
	}
	return out
}
