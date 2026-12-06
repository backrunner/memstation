package rerank

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"io"
	"math"
	"net/http"
	"sort"
	"strings"
	"time"

	"memstation/apps/server/internal/aicall"
	"memstation/apps/server/internal/cache"
	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/ports"
	"memstation/apps/server/internal/provider"
	"memstation/apps/server/internal/runtimeconfig"
	"memstation/apps/server/internal/security"
)

const (
	defaultRerankCacheEntries = 65536
	defaultRerankCacheTTL     = 15 * time.Minute
)

type rerankCacheKey struct {
	userID    string
	workspace string
	provider  domain.Provider
	baseURL   string
	model     string
	queryHash [32]byte
	docHash   [32]byte
}

type Service struct {
	processingStrategy string
	ledger             ports.AICallRepository
	client             *http.Client
	resolver           provider.ConfigResolver
	defaultModel       string
	timeout            *runtimeconfig.DurationValue
	scoreCache         *cache.LRU[rerankCacheKey, float64]
}

func NewService(resolver provider.ConfigResolver, defaultModel string, timeout time.Duration) *Service {
	if timeout <= 0 {
		timeout = 60 * time.Second
	}
	return &Service{
		client:       provider.NewHTTPClient(),
		resolver:     resolver,
		defaultModel: strings.TrimSpace(defaultModel),
		timeout:      runtimeconfig.NewDurationValue(timeout),
		scoreCache:   cache.NewLRU[rerankCacheKey, float64](defaultRerankCacheEntries, defaultRerankCacheTTL),
	}
}

func (s *Service) Rerank(ctx context.Context, input domain.RerankInput) (out []domain.RerankResult, resultErr error) {
	ctx = aicall.WithDefaults(ctx, "rerank", s.processingStrategy)
	ctx, cancel := s.withTimeout(ctx)
	defer cancel()

	if len(input.Documents) == 0 {
		return nil, nil
	}
	workspace, err := s.resolveScope(ctx, input.UserID)
	if err != nil {
		return nil, err
	}
	rt, err := s.resolveRuntime(ctx, input.Model)
	if err != nil {
		return nil, err
	}

	limit := input.TopN
	if limit <= 0 || limit > len(input.Documents) {
		limit = len(input.Documents)
	}
	query := strings.TrimSpace(input.Query)
	queryHash := sha256.Sum256([]byte(query))

	documents := make([]string, len(input.Documents))
	keys := make([]rerankCacheKey, len(input.Documents))
	cachedScores := make(map[int]float64)

	// Partition into cached hits and deduplicated cache misses so identical
	// uncached texts are scored once even on remote cloud rerankers.
	missTextIndex := make(map[[32]byte]int)
	uniqueMissTexts := make([]string, 0, len(input.Documents))
	uniqueMissKeys := make([]rerankCacheKey, 0, len(input.Documents))
	missOrigIndices := make([][]int, 0, len(input.Documents))

	for i, item := range input.Documents {
		text := strings.TrimSpace(item.Text)
		documents[i] = text
		k := rerankCacheKey{
			userID:    input.UserID,
			workspace: workspace,
			provider:  rt.Provider,
			baseURL:   rt.BaseURL,
			model:     rt.Model,
			queryHash: queryHash,
			docHash:   sha256.Sum256([]byte(text)),
		}
		keys[i] = k
		if s.scoreCache != nil {
			if score, ok := s.scoreCache.Get(k); ok {
				cachedScores[i] = score
				continue
			}
		}
		if uid, exists := missTextIndex[k.docHash]; exists {
			missOrigIndices[uid] = append(missOrigIndices[uid], i)
			continue
		}
		uid := len(uniqueMissTexts)
		missTextIndex[k.docHash] = uid
		uniqueMissTexts = append(uniqueMissTexts, text)
		uniqueMissKeys = append(uniqueMissKeys, k)
		missOrigIndices = append(missOrigIndices, []int{i})
	}

	if len(uniqueMissTexts) == 0 {
		out = make([]domain.RerankResult, 0, len(input.Documents))
		for i, doc := range input.Documents {
			out = append(out, domain.RerankResult{
				DocumentID: doc.ID,
				Index:      i,
				Score:      cachedScores[i],
			})
		}
		sortRerankResults(out)
		if len(out) > limit {
			out = out[:limit]
		}
		return out, nil
	}

	// Preserve exact upstream TopN semantics when no documents were cached and
	// the caller asked for a truncated top_n; when partial cache hits exist or
	// all documents are requested, ask upstream for every uncached document.
	upstreamTopN := len(uniqueMissTexts)
	if len(cachedScores) == 0 && limit < len(uniqueMissTexts) {
		upstreamTopN = limit
	}

	endpoint := strings.TrimRight(rt.BaseURL, "/") + "/rerank"
	rec, err := aicall.Start(ctx, s.ledger, input.UserID, "rerank", rt.Model, "memstation")
	if err != nil {
		return nil, err
	}
	defer func() { resultErr = errors.Join(resultErr, rec.Finish(ctx, resultErr)) }()
	raw, _, err := provider.DoJSONRequest(
		ctx,
		s.client,
		rt.Provider,
		http.MethodPost,
		endpoint,
		rerankHeaders(rt.APIKey),
		map[string]any{
			"model":     rt.Model,
			"query":     query,
			"documents": uniqueMissTexts,
			"top_n":     upstreamTopN,
		},
	)
	if err != nil {
		return nil, err
	}

	type rerankItem struct {
		Index          *int     `json:"index"`
		RelevanceScore *float64 `json:"relevance_score"`
	}
	type rerankResponse struct {
		Results []rerankItem `json:"results"`
		Data    struct {
			Results []rerankItem `json:"results"`
		} `json:"data"`
	}
	var response rerankResponse
	if err := json.Unmarshal(raw, &response); err != nil {
		return nil, err
	}
	results := response.Results
	if len(results) == 0 {
		results = response.Data.Results
	}

	seen := make([]bool, len(uniqueMissTexts))
	validated := make([]struct {
		uIdx  int
		score float64
	}, 0, len(results))
	for _, item := range results {
		if item.Index == nil || item.RelevanceScore == nil {
			return nil, errors.New("rerank response is missing index or relevance_score")
		}
		uIdx, score := *item.Index, *item.RelevanceScore
		if uIdx < 0 || uIdx >= len(uniqueMissTexts) || seen[uIdx] || math.IsNaN(score) || math.IsInf(score, 0) || score < 0 || score > 1 {
			return nil, errors.New("rerank response contains invalid index or relevance_score")
		}
		seen[uIdx] = true
		validated = append(validated, struct {
			uIdx  int
			score float64
		}{uIdx: uIdx, score: score})
	}

	missResults := make([]domain.RerankResult, 0, len(validated))
	for _, v := range validated {
		if s.scoreCache != nil {
			s.scoreCache.Set(uniqueMissKeys[v.uIdx], v.score)
		}
		for _, origIdx := range missOrigIndices[v.uIdx] {
			missResults = append(missResults, domain.RerankResult{
				DocumentID: input.Documents[origIdx].ID,
				Index:      origIdx,
				Score:      v.score,
			})
		}
	}

	if len(cachedScores) == 0 {
		if len(missResults) > limit {
			missResults = missResults[:limit]
		}
		return missResults, nil
	}

	out = make([]domain.RerankResult, 0, len(cachedScores)+len(missResults))
	for origIdx, score := range cachedScores {
		out = append(out, domain.RerankResult{
			DocumentID: input.Documents[origIdx].ID,
			Index:      origIdx,
			Score:      score,
		})
	}
	out = append(out, missResults...)
	sortRerankResults(out)
	if len(out) > limit {
		out = out[:limit]
	}
	return out, nil
}

func sortRerankResults(items []domain.RerankResult) {
	sort.Slice(items, func(i, j int) bool {
		if items[i].Score != items[j].Score {
			return items[i].Score > items[j].Score
		}
		return items[i].Index < items[j].Index
	})
}

func (s *Service) resolveScope(ctx context.Context, userID string) (string, error) {
	if s.ledger == nil {
		if workspace := security.WorkspaceID(ctx, userID); workspace != "" {
			return workspace, nil
		}
		return "", nil
	}
	return security.DataScope(ctx, userID, "")
}

func (s *Service) ClearCache() {
	if s != nil && s.scoreCache != nil {
		s.scoreCache.Clear()
	}
}

type runtime struct {
	Provider domain.Provider
	Model    string
	BaseURL  string
	APIKey   string
}

func (s *Service) resolveRuntime(ctx context.Context, overrideModel string) (runtime, error) {
	if s.resolver == nil {
		return runtime{}, errors.New("rerank config resolver is not configured")
	}
	modelRef := firstNonEmpty(strings.TrimSpace(overrideModel), s.defaultModel)
	providerName, modelName, err := parseModelReference(modelRef)
	if err != nil {
		return runtime{}, err
	}
	cfg, err := s.resolver.Resolve(ctx, providerName)
	if err != nil {
		return runtime{}, err
	}
	result := runtime{
		Provider: providerName,
		Model:    modelName,
		BaseURL:  strings.TrimSpace(cfg.BaseURL),
		APIKey:   strings.TrimSpace(cfg.APIKey),
	}
	switch {
	case result.Model == "":
		return runtime{}, errors.New("rerank model is not configured")
	case result.BaseURL == "":
		return runtime{}, errors.New("rerank endpoint is not configured")
	case result.APIKey == "" && !domain.RerankAPIKeyOptional(result.Provider):
		return runtime{}, errors.New("rerank api key is not configured")
	default:
		return result, nil
	}
}

func parseModelReference(value string) (domain.Provider, string, error) {
	return domain.ParseRerankModel(value)
}

func firstNonEmpty(values ...string) string {
	for _, value := range values {
		if strings.TrimSpace(value) != "" {
			return value
		}
	}
	return ""
}

func (s *Service) SetTimeout(timeout time.Duration) {
	if s == nil {
		return
	}
	if timeout <= 0 {
		timeout = 60 * time.Second
	}
	if s.timeout == nil {
		s.timeout = runtimeconfig.NewDurationValue(timeout)
		return
	}
	s.timeout.Store(timeout)
}

func (s *Service) withTimeout(ctx context.Context) (context.Context, context.CancelFunc) {
	timeout := 60 * time.Second
	if s != nil && s.timeout != nil {
		if loaded := s.timeout.Load(); loaded > 0 {
			timeout = loaded
		}
	}
	return context.WithTimeout(ctx, timeout)
}

// PrepareQuery triggers non-blocking speculative query-prefix KV prefill on
// local MLX rerankers while upstream DB/entity recall executes. Cloud rerankers
// are ignored so no external network calls or billing events are generated.
func (s *Service) PrepareQuery(ctx context.Context, query string, models []string) {
	if s == nil || s.resolver == nil || s.client == nil {
		return
	}
	trimmedQuery := strings.TrimSpace(query)
	if trimmedQuery == "" || len(models) == 0 {
		return
	}
	type endpointKey struct {
		baseURL string
		apiKey  string
	}
	grouped := make(map[endpointKey][]string)
	seenModels := make(map[string]struct{}, len(models))
	for _, rawModel := range models {
		modelRef := strings.TrimSpace(rawModel)
		if modelRef == "" {
			continue
		}
		if _, dup := seenModels[modelRef]; dup {
			continue
		}
		seenModels[modelRef] = struct{}{}
		rt, err := s.resolveRuntime(ctx, modelRef)
		if err != nil || rt.Provider != domain.ProviderMLX || rt.BaseURL == "" || rt.Model == "" {
			continue
		}
		key := endpointKey{baseURL: strings.TrimRight(rt.BaseURL, "/"), apiKey: rt.APIKey}
		grouped[key] = append(grouped[key], rt.Model)
	}
	if len(grouped) == 0 {
		return
	}
	for ep, modelList := range grouped {
		body, err := json.Marshal(map[string]any{
			"query":  trimmedQuery,
			"models": modelList,
		})
		if err != nil {
			continue
		}
		endpoint := ep.baseURL + "/rerank/prepare"
		apiKey := ep.apiKey
		go func() {
			prepCtx, cancel := context.WithTimeout(ctx, 250*time.Millisecond)
			defer cancel()
			req, reqErr := http.NewRequestWithContext(prepCtx, http.MethodPost, endpoint, bytes.NewReader(body))
			if reqErr != nil {
				return
			}
			req.Header.Set("Content-Type", "application/json")
			req.Header.Set("Accept", "application/json")
			if apiKey != "" {
				req.Header.Set("Authorization", "Bearer "+apiKey)
			}
			resp, doErr := s.client.Do(req)
			if doErr != nil || resp == nil {
				return
			}
			_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
			_ = resp.Body.Close()
		}()
	}
}

// RerankCascade executes a two-stage cascade in a single loopback HTTP call when
// both Stage-1 and Stage-2 resolve to the same local MLX worker and Stage-1 has
// no cached score hits. Returns supported=false whenever standard two-stage
// orchestration should run instead (cloud/mixed providers, or warm cache hits).
func (s *Service) RerankCascade(ctx context.Context, input domain.RerankCascadeInput) (out domain.RerankCascadeOutput, supported bool, resultErr error) {
	if s == nil || len(input.Documents) == 0 {
		return domain.RerankCascadeOutput{}, true, nil
	}
	rt1, err := s.resolveRuntime(ctx, input.Stage1Model)
	if err != nil || rt1.Provider != domain.ProviderMLX {
		return domain.RerankCascadeOutput{}, false, nil
	}
	rt2, err := s.resolveRuntime(ctx, input.Stage2Model)
	if err != nil || rt2.Provider != domain.ProviderMLX {
		return domain.RerankCascadeOutput{}, false, nil
	}
	base1 := strings.TrimRight(rt1.BaseURL, "/")
	base2 := strings.TrimRight(rt2.BaseURL, "/")
	if base1 == "" || base1 != base2 {
		return domain.RerankCascadeOutput{}, false, nil
	}

	ctx = aicall.WithDefaults(ctx, "rerank", s.processingStrategy)
	ctx, cancel := s.withTimeout(ctx)
	defer cancel()

	workspace, err := s.resolveScope(ctx, input.UserID)
	if err != nil {
		return domain.RerankCascadeOutput{}, true, err
	}

	query := strings.TrimSpace(input.Query)
	queryHash := sha256.Sum256([]byte(query))

	docTexts := make([]string, len(input.Documents))
	docIDs := make([]string, len(input.Documents))
	stage1Keys := make([]rerankCacheKey, len(input.Documents))
	stage2Keys := make([]rerankCacheKey, len(input.Documents))
	for i, item := range input.Documents {
		text := strings.TrimSpace(item.Text)
		docTexts[i] = text
		docIDs[i] = item.ID
		docHash := sha256.Sum256([]byte(text))
		k1 := rerankCacheKey{
			userID:    input.UserID,
			workspace: workspace,
			provider:  rt1.Provider,
			baseURL:   rt1.BaseURL,
			model:     rt1.Model,
			queryHash: queryHash,
			docHash:   docHash,
		}
		// If any Stage-1 document is already cached in the Go LRU, let the standard
		// two-stage path reuse cached scores cleanly rather than re-scoring it.
		if s.scoreCache != nil {
			if _, ok := s.scoreCache.Get(k1); ok {
				return domain.RerankCascadeOutput{}, false, nil
			}
		}
		stage1Keys[i] = k1
		stage2Keys[i] = rerankCacheKey{
			userID:    input.UserID,
			workspace: workspace,
			provider:  rt2.Provider,
			baseURL:   rt2.BaseURL,
			model:     rt2.Model,
			queryHash: queryHash,
			docHash:   docHash,
		}
	}

	promoteK := input.PromoteK
	if promoteK <= 0 || promoteK > len(input.Documents) {
		promoteK = len(input.Documents)
	}

	rec1, err := aicall.Start(ctx, s.ledger, input.UserID, "rerank", rt1.Model, "memstation")
	if err != nil {
		return domain.RerankCascadeOutput{}, true, err
	}
	var s1FinishErr error
	defer func() { resultErr = errors.Join(resultErr, rec1.Finish(ctx, s1FinishErr)) }()

	endpoint := base1 + "/rerank/cascade"
	raw, _, err := provider.DoJSONRequest(
		ctx,
		s.client,
		rt1.Provider,
		http.MethodPost,
		endpoint,
		rerankHeaders(rt1.APIKey),
		map[string]any{
			"stage1_model": rt1.Model,
			"stage2_model": rt2.Model,
			"query":        query,
			"documents":    docTexts,
			"document_ids": docIDs,
			"promote_k":    promoteK,
		},
	)
	if err != nil {
		s1FinishErr = err
		return domain.RerankCascadeOutput{}, true, err
	}

	type cascadeItem struct {
		Index          *int     `json:"index"`
		RelevanceScore *float64 `json:"relevance_score"`
	}
	type cascadeResponse struct {
		Stage1Results []cascadeItem `json:"stage1_results"`
		Stage2Results []cascadeItem `json:"stage2_results"`
		Stage2Error   string        `json:"stage2_error"`
		Meta          struct {
			Stage1MS float64 `json:"stage1_ms"`
			Stage2MS float64 `json:"stage2_ms"`
		} `json:"meta"`
	}
	var resp cascadeResponse
	if err := json.Unmarshal(raw, &resp); err != nil {
		s1FinishErr = err
		return domain.RerankCascadeOutput{}, true, err
	}
	if len(resp.Stage1Results) != len(input.Documents) {
		s1FinishErr = errors.New("cascade stage1 response is incomplete")
		return domain.RerankCascadeOutput{}, true, s1FinishErr
	}

	seen1 := make([]bool, len(input.Documents))
	stage1Results := make([]domain.RerankResult, 0, len(resp.Stage1Results))
	for _, item := range resp.Stage1Results {
		if item.Index == nil || item.RelevanceScore == nil {
			s1FinishErr = errors.New("cascade stage1 response is missing index or relevance_score")
			return domain.RerankCascadeOutput{}, true, s1FinishErr
		}
		idx, score := *item.Index, *item.RelevanceScore
		if idx < 0 || idx >= len(input.Documents) || seen1[idx] || math.IsNaN(score) || math.IsInf(score, 0) || score < 0 || score > 1 {
			s1FinishErr = errors.New("cascade stage1 response contains invalid index or relevance_score")
			return domain.RerankCascadeOutput{}, true, s1FinishErr
		}
		seen1[idx] = true
		stage1Results = append(stage1Results, domain.RerankResult{
			DocumentID: input.Documents[idx].ID,
			Index:      idx,
			Score:      score,
		})
	}
	if s.scoreCache != nil {
		for _, r := range stage1Results {
			s.scoreCache.Set(stage1Keys[r.Index], r.Score)
		}
	}

	out = domain.RerankCascadeOutput{
		Stage1Results: stage1Results,
		Stage1Millis:  resp.Meta.Stage1MS,
		Stage2Millis:  resp.Meta.Stage2MS,
	}

	// Record Stage-2 ledger entry cleanly to match two-call observability.
	rec2, ledgerErr := aicall.Start(ctx, s.ledger, input.UserID, "rerank", rt2.Model, "memstation")
	if ledgerErr != nil {
		out.Stage2Err = ledgerErr
		return out, true, nil
	}
	if strings.TrimSpace(resp.Stage2Error) != "" {
		out.Stage2Err = errors.New(strings.TrimSpace(resp.Stage2Error))
		_ = rec2.Finish(ctx, out.Stage2Err)
		return out, true, nil
	}
	if len(resp.Stage2Results) != promoteK {
		out.Stage2Err = errors.New("cascade stage2 response is incomplete")
		_ = rec2.Finish(ctx, out.Stage2Err)
		return out, true, nil
	}

	seen2 := make([]bool, len(input.Documents))
	stage2Results := make([]domain.RerankResult, 0, len(resp.Stage2Results))
	for _, item := range resp.Stage2Results {
		if item.Index == nil || item.RelevanceScore == nil {
			out.Stage2Err = errors.New("cascade stage2 response is missing index or relevance_score")
			_ = rec2.Finish(ctx, out.Stage2Err)
			return out, true, nil
		}
		idx, score := *item.Index, *item.RelevanceScore
		if idx < 0 || idx >= len(input.Documents) || seen2[idx] || math.IsNaN(score) || math.IsInf(score, 0) || score < 0 || score > 1 {
			out.Stage2Err = errors.New("cascade stage2 response contains invalid index or relevance_score")
			_ = rec2.Finish(ctx, out.Stage2Err)
			return out, true, nil
		}
		seen2[idx] = true
		stage2Results = append(stage2Results, domain.RerankResult{
			DocumentID: input.Documents[idx].ID,
			Index:      idx,
			Score:      score,
		})
	}
	if s.scoreCache != nil {
		for _, r := range stage2Results {
			s.scoreCache.Set(stage2Keys[r.Index], r.Score)
		}
	}
	_ = rec2.Finish(ctx, nil)
	out.Stage2Results = stage2Results
	return out, true, nil
}

var (
	_ ports.Reranker        = (*Service)(nil)
	_ ports.QueryPreparer   = (*Service)(nil)
	_ ports.CascadeReranker = (*Service)(nil)
)

func rerankHeaders(key string) map[string]string {
	headers := map[string]string{}
	if key != "" {
		headers["Authorization"] = "Bearer " + key
	}
	return headers
}

func (s *Service) SetLedger(ledger ports.AICallRepository) { s.ledger = ledger }

func (s *Service) SetProcessingStrategy(strategy string) { s.processingStrategy = strategy }
