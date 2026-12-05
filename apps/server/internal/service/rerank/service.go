package rerank

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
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

var _ ports.Reranker = (*Service)(nil)

func rerankHeaders(key string) map[string]string {
	headers := map[string]string{}
	if key != "" {
		headers["Authorization"] = "Bearer " + key
	}
	return headers
}

func (s *Service) SetLedger(ledger ports.AICallRepository) { s.ledger = ledger }

func (s *Service) SetProcessingStrategy(strategy string) { s.processingStrategy = strategy }
