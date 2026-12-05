package embedding

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"math"
	"net/http"
	"net/url"
	"slices"
	"strings"
	"sync"
	"time"

	"memstation/apps/server/internal/aicall"
	"memstation/apps/server/internal/cache"
	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/ports"
	"memstation/apps/server/internal/provider"
	"memstation/apps/server/internal/runtimeconfig"
	"memstation/apps/server/internal/security"
	settingsservice "memstation/apps/server/internal/service/settings"
)

const (
	defaultEmbeddingCacheEntries = 16384
	defaultEmbeddingCacheTTL     = 30 * time.Minute
	maxEmbeddingBatchSize        = 64
)

type embeddingCacheKey struct {
	userID     string
	workspace  string
	provider   domain.Provider
	baseURL    string
	model      string
	inputType  string
	dimensions int
	textHash   [32]byte
}

type embeddingRuntime struct {
	Provider domain.Provider
	Model    string
	BaseURL  string
	APIKey   string
}

type coalesceKey struct {
	userID     string
	workspace  string
	provider   domain.Provider
	baseURL    string
	apiKey     string
	model      string
	inputType  string
	dimensions int
}

type embedWaiter struct {
	ctx   context.Context
	input domain.EmbeddingInput
	resCh chan embedWaiterResult
}

type embedWaiterResult struct {
	result domain.EmbeddingResult
	err    error
}

type coalesceSlot struct {
	inFlight int
	waiters  []*embedWaiter
}

type Service struct {
	processingStrategy string
	ledger             ports.AICallRepository
	client             *http.Client
	resolver           provider.ConfigResolver
	settings           *settingsservice.Service
	timeout            *runtimeconfig.DurationValue
	defaultDimensions  int
	cache              *cache.LRU[embeddingCacheKey, domain.EmbeddingResult]

	coalesceMu sync.Mutex
	coalesce   map[coalesceKey]*coalesceSlot
}

func NewService(resolver provider.ConfigResolver, settings *settingsservice.Service, timeout time.Duration) *Service {
	if timeout <= 0 {
		timeout = 60 * time.Second
	}
	return &Service{
		client:   provider.NewHTTPClient(),
		resolver: resolver,
		settings: settings,
		timeout:  runtimeconfig.NewDurationValue(timeout),
		cache:    cache.NewLRU[embeddingCacheKey, domain.EmbeddingResult](defaultEmbeddingCacheEntries, defaultEmbeddingCacheTTL),
		coalesce: make(map[coalesceKey]*coalesceSlot),
	}
}

func (s *Service) Embed(ctx context.Context, input domain.EmbeddingInput) (domain.EmbeddingResult, error) {
	ctx = aicall.WithDefaults(ctx, "embedding.query", s.processingStrategy)
	workspace, err := s.resolveScope(ctx, input.UserID)
	if err != nil {
		return domain.EmbeddingResult{}, err
	}
	rt, err := s.resolveRuntime(ctx, input)
	if err != nil {
		return domain.EmbeddingResult{}, err
	}
	inputType := normalizeInputType(input.InputType)
	dimensions := s.effectiveDimensions(input.Dimensions)
	input.Dimensions = dimensions
	key := makeEmbeddingCacheKey(input.UserID, workspace, rt, inputType, dimensions, input.Text)
	if cached, ok := s.getCached(key); ok {
		return cached, nil
	}

	return s.embedCoalesced(ctx, workspace, rt, inputType, input)
}

func (s *Service) EmbedBatch(ctx context.Context, inputs []domain.EmbeddingInput) ([]domain.EmbeddingResult, error) {
	if len(inputs) == 0 {
		return nil, nil
	}
	ctx = aicall.WithDefaults(ctx, "embedding.generate", s.processingStrategy)
	if err := ctx.Err(); err != nil {
		return nil, err
	}

	results := make([]domain.EmbeddingResult, len(inputs))

	type groupItem struct {
		origIdx int
		text    string
		key     embeddingCacheKey
	}
	type batchGroup struct {
		meta  coalesceKey
		rt    embeddingRuntime
		items []groupItem
	}

	groupIndex := make(map[coalesceKey]int)
	var groups []*batchGroup

	for i, input := range inputs {
		workspace, err := s.resolveScope(ctx, input.UserID)
		if err != nil {
			return nil, err
		}
		rt, err := s.resolveRuntime(ctx, input)
		if err != nil {
			return nil, err
		}
		inputType := normalizeInputType(input.InputType)
		dimensions := s.effectiveDimensions(input.Dimensions)
		ck := makeEmbeddingCacheKey(input.UserID, workspace, rt, inputType, dimensions, input.Text)
		if cached, ok := s.getCached(ck); ok {
			results[i] = cached
			continue
		}
		gk := coalesceKey{
			userID:     input.UserID,
			workspace:  workspace,
			provider:   rt.Provider,
			baseURL:    rt.BaseURL,
			apiKey:     rt.APIKey,
			model:      rt.Model,
			inputType:  inputType,
			dimensions: dimensions,
		}
		idx, ok := groupIndex[gk]
		if !ok {
			idx = len(groups)
			groupIndex[gk] = idx
			groups = append(groups, &batchGroup{meta: gk, rt: rt})
		}
		groups[idx].items = append(groups[idx].items, groupItem{
			origIdx: i,
			text:    input.Text,
			key:     ck,
		})
	}

	for _, group := range groups {
		uniqueIndex := make(map[[32]byte]int, len(group.items))
		uniqueTexts := make([]string, 0, len(group.items))
		uniqueKeys := make([]embeddingCacheKey, 0, len(group.items))
		dupTargets := make([][]int, 0, len(group.items))

		for _, item := range group.items {
			if uid, exists := uniqueIndex[item.key.textHash]; exists {
				dupTargets[uid] = append(dupTargets[uid], item.origIdx)
				continue
			}
			uid := len(uniqueTexts)
			uniqueIndex[item.key.textHash] = uid
			uniqueTexts = append(uniqueTexts, item.text)
			uniqueKeys = append(uniqueKeys, item.key)
			dupTargets = append(dupTargets, []int{item.origIdx})
		}

		for start := 0; start < len(uniqueTexts); start += maxEmbeddingBatchSize {
			end := min(start+maxEmbeddingBatchSize, len(uniqueTexts))
			chunkTexts := uniqueTexts[start:end]
			chunkKeys := uniqueKeys[start:end]

			chunkResults, err := s.executeBatchHTTP(ctx, group.meta.userID, group.rt, group.meta.inputType, group.meta.dimensions, chunkTexts)
			if err != nil {
				return nil, err
			}
			for j, res := range chunkResults {
				s.putCached(chunkKeys[j], res)
				targets := dupTargets[start+j]
				for tIdx, origIdx := range targets {
					itemRes := cloneEmbeddingResult(res)
					if tIdx > 0 {
						itemRes.PromptTokens = 0
					}
					results[origIdx] = itemRes
				}
			}
		}
	}

	return results, nil
}

func (s *Service) embedCoalesced(
	ctx context.Context,
	workspace string,
	rt embeddingRuntime,
	inputType string,
	input domain.EmbeddingInput,
) (domain.EmbeddingResult, error) {
	gk := coalesceKey{
		userID:     input.UserID,
		workspace:  workspace,
		provider:   rt.Provider,
		baseURL:    rt.BaseURL,
		apiKey:     rt.APIKey,
		model:      rt.Model,
		inputType:  inputType,
		dimensions: input.Dimensions,
	}
	maxInFlight := maxInFlightForEndpoint(rt.Provider, rt.BaseURL)

	s.coalesceMu.Lock()
	slot, ok := s.coalesce[gk]
	if !ok {
		slot = &coalesceSlot{}
		s.coalesce[gk] = slot
	}
	if slot.inFlight < maxInFlight {
		slot.inFlight++
		s.coalesceMu.Unlock()

		res, err := s.runDirectSingle(ctx, gk, rt, input)
		s.releaseOrDispatchNext(gk, rt)
		return res, err
	}

	waiter := &embedWaiter{
		ctx:   ctx,
		input: input,
		resCh: make(chan embedWaiterResult, 1),
	}
	slot.waiters = append(slot.waiters, waiter)
	s.coalesceMu.Unlock()

	select {
	case out := <-waiter.resCh:
		return out.result, out.err
	case <-ctx.Done():
		return domain.EmbeddingResult{}, ctx.Err()
	}
}

func (s *Service) runDirectSingle(
	ctx context.Context,
	gk coalesceKey,
	rt embeddingRuntime,
	input domain.EmbeddingInput,
) (domain.EmbeddingResult, error) {
	ck := makeEmbeddingCacheKey(gk.userID, gk.workspace, rt, gk.inputType, gk.dimensions, input.Text)
	if cached, ok := s.getCached(ck); ok {
		return cached, nil
	}
	results, err := s.executeBatchHTTP(ctx, gk.userID, rt, gk.inputType, gk.dimensions, []string{input.Text})
	if err != nil {
		return domain.EmbeddingResult{}, err
	}
	s.putCached(ck, results[0])
	return cloneEmbeddingResult(results[0]), nil
}

func (s *Service) releaseOrDispatchNext(gk coalesceKey, rt embeddingRuntime) {
	s.coalesceMu.Lock()
	slot, ok := s.coalesce[gk]
	if !ok {
		s.coalesceMu.Unlock()
		return
	}
	// Drop any already-cancelled waiters before deciding whether to run another batch.
	live := make([]*embedWaiter, 0, min(len(slot.waiters), maxEmbeddingBatchSize))
	consumed := 0
	for consumed < len(slot.waiters) && len(live) < maxEmbeddingBatchSize {
		w := slot.waiters[consumed]
		consumed++
		if w.ctx.Err() != nil {
			continue
		}
		live = append(live, w)
	}
	slot.waiters = slot.waiters[consumed:]
	if len(live) == 0 {
		slot.inFlight--
		if slot.inFlight <= 0 && len(slot.waiters) == 0 {
			delete(s.coalesce, gk)
		}
		s.coalesceMu.Unlock()
		return
	}
	// Retain the inFlight slot and execute the drained waiters asynchronously
	// so the finished caller returns immediately without blocking on peers.
	s.coalesceMu.Unlock()

	go func(batch []*embedWaiter) {
		defer s.releaseOrDispatchNext(gk, rt)
		s.executeCoalescedWaiters(gk, rt, batch)
	}(live)
}

func (s *Service) executeCoalescedWaiters(gk coalesceKey, rt embeddingRuntime, batch []*embedWaiter) {
	if len(batch) == 0 {
		return
	}
	// Detach cancellation from any single waiter so one cancelled caller does
	// not abort sibling waiters in the same batch; preserve scope and metadata.
	batchCtx := context.WithoutCancel(batch[0].ctx)

	uniqueIndex := make(map[[32]byte]int, len(batch))
	uniqueTexts := make([]string, 0, len(batch))
	uniqueKeys := make([]embeddingCacheKey, 0, len(batch))
	dupWaiters := make([][]*embedWaiter, 0, len(batch))

	for _, w := range batch {
		if w.ctx.Err() != nil {
			continue
		}
		ck := makeEmbeddingCacheKey(gk.userID, gk.workspace, rt, gk.inputType, gk.dimensions, w.input.Text)
		if cached, ok := s.getCached(ck); ok {
			w.resCh <- embedWaiterResult{result: cached}
			continue
		}
		if uid, exists := uniqueIndex[ck.textHash]; exists {
			dupWaiters[uid] = append(dupWaiters[uid], w)
			continue
		}
		uid := len(uniqueTexts)
		uniqueIndex[ck.textHash] = uid
		uniqueTexts = append(uniqueTexts, w.input.Text)
		uniqueKeys = append(uniqueKeys, ck)
		dupWaiters = append(dupWaiters, []*embedWaiter{w})
	}
	if len(uniqueTexts) == 0 {
		return
	}

	results, err := s.executeBatchHTTP(batchCtx, gk.userID, rt, gk.inputType, gk.dimensions, uniqueTexts)
	if err != nil {
		for _, targets := range dupWaiters {
			for _, w := range targets {
				w.resCh <- embedWaiterResult{err: err}
			}
		}
		return
	}
	for idx, res := range results {
		s.putCached(uniqueKeys[idx], res)
		for tIdx, w := range dupWaiters[idx] {
			out := cloneEmbeddingResult(res)
			if tIdx > 0 {
				out.PromptTokens = 0
			}
			w.resCh <- embedWaiterResult{result: out}
		}
	}
}

func (s *Service) executeBatchHTTP(
	ctx context.Context,
	userID string,
	rt embeddingRuntime,
	inputType string,
	dimensions int,
	texts []string,
) (out []domain.EmbeddingResult, resultErr error) {
	ctx, cancel := s.withTimeout(ctx)
	defer cancel()

	rec, err := aicall.Start(ctx, s.ledger, userID, "embedding", rt.Model, "memstation")
	if err != nil {
		return nil, err
	}
	var totalPromptTokens int
	var reportedModel string
	defer func() {
		rec.Call.InputTokens = totalPromptTokens
		rec.Call.ModelVersion = reportedModel
		rec.Call.UsageKnown = totalPromptTokens > 0
		resultErr = errors.Join(resultErr, rec.Finish(ctx, resultErr))
	}()

	payload := map[string]any{
		"model": rt.Model,
	}
	if len(texts) == 1 {
		payload["input"] = texts[0]
	} else {
		payload["input"] = texts
	}
	if dimensions > 0 {
		payload["dimensions"] = dimensions
	}
	if rt.Provider == domain.ProviderMLX && inputType != "" {
		payload["input_type"] = inputType
	}

	headers := map[string]string{}
	if rt.APIKey != "" {
		headers["Authorization"] = "Bearer " + rt.APIKey
	}

	raw, _, err := provider.DoJSONRequest(
		ctx,
		s.client,
		rt.Provider,
		http.MethodPost,
		strings.TrimRight(rt.BaseURL, "/")+"/embeddings",
		headers,
		payload,
	)
	if err != nil {
		return nil, err
	}

	var response struct {
		Model string `json:"model"`
		Data  []struct {
			Index     *int      `json:"index"`
			Embedding []float32 `json:"embedding"`
		} `json:"data"`
		Usage struct {
			PromptTokens int `json:"prompt_tokens"`
		} `json:"usage"`
	}
	if err := json.Unmarshal(raw, &response); err != nil {
		return nil, err
	}
	if len(response.Data) != len(texts) {
		if len(response.Data) == 0 {
			return nil, errors.New("embedding provider returned an empty vector")
		}
		return nil, errors.New("embedding provider returned unexpected batch length")
	}

	resolvedModel := firstNonEmpty(strings.TrimSpace(response.Model), rt.Model)
	if rt.Provider == domain.ProviderMLX && !strings.HasPrefix(resolvedModel, string(domain.ProviderMLX)+":") {
		resolvedModel = string(domain.ProviderMLX) + ":" + resolvedModel
	}
	reportedModel = resolvedModel
	totalPromptTokens = response.Usage.PromptTokens

	out = make([]domain.EmbeddingResult, len(texts))
	seen := make([]bool, len(texts))
	for pos, item := range response.Data {
		idx := pos
		if item.Index != nil {
			idx = *item.Index
		}
		if idx < 0 || idx >= len(texts) || seen[idx] {
			return nil, errors.New("embedding provider returned invalid batch index")
		}
		if len(item.Embedding) == 0 {
			return nil, errors.New("embedding provider returned an empty vector")
		}
		for _, v := range item.Embedding {
			if math.IsNaN(float64(v)) || math.IsInf(float64(v), 0) {
				return nil, errors.New("embedding provider returned non-finite vector value")
			}
		}
		seen[idx] = true
		tokens := 0
		if len(texts) == 1 {
			tokens = totalPromptTokens
		} else if pos == 0 {
			tokens = totalPromptTokens
		}
		out[idx] = domain.EmbeddingResult{
			Vector:       item.Embedding,
			Model:        resolvedModel,
			PromptTokens: tokens,
			Dimensions:   len(item.Embedding),
		}
	}
	return out, nil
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

func (s *Service) getCached(key embeddingCacheKey) (domain.EmbeddingResult, bool) {
	if s == nil || s.cache == nil {
		return domain.EmbeddingResult{}, false
	}
	val, ok := s.cache.Get(key)
	if !ok {
		return domain.EmbeddingResult{}, false
	}
	out := cloneEmbeddingResult(val)
	out.PromptTokens = 0
	return out, true
}

func (s *Service) putCached(key embeddingCacheKey, res domain.EmbeddingResult) {
	if s == nil || s.cache == nil || len(res.Vector) == 0 {
		return
	}
	stored := cloneEmbeddingResult(res)
	stored.PromptTokens = 0
	s.cache.Set(key, stored)
}

func (s *Service) ClearCache() {
	if s != nil && s.cache != nil {
		s.cache.Clear()
	}
}

func (s *Service) resolveRuntime(ctx context.Context, input domain.EmbeddingInput) (embeddingRuntime, error) {
	if s.resolver == nil {
		return embeddingRuntime{}, errors.New("embedding config resolver is not configured")
	}

	modelProvider, modelName, err := domain.ParseEmbeddingModel(input.Model)
	if err != nil {
		return embeddingRuntime{}, err
	}
	if s.settings != nil && strings.TrimSpace(input.UserID) != "" {
		snapshot, err := s.settings.SnapshotForUser(ctx, input.UserID)
		if err != nil {
			return embeddingRuntime{}, err
		}
		overrideProvider, overrideModel, err := domain.ParseEmbeddingModel(anyString(snapshot["embedding_model"]))
		if err != nil {
			return embeddingRuntime{}, err
		}
		if modelName == "" {
			modelProvider = overrideProvider
			modelName = overrideModel
		}
	}

	if modelProvider == "" {
		modelProvider = domain.ProviderOpenAICompatible
	}

	baseConfig, err := s.resolver.Resolve(ctx, modelProvider)
	if err != nil {
		return embeddingRuntime{}, err
	}
	rt := embeddingRuntime{
		Provider: modelProvider,
		Model:    strings.TrimSpace(modelName),
		BaseURL:  strings.TrimSpace(baseConfig.BaseURL),
		APIKey:   strings.TrimSpace(baseConfig.APIKey),
	}

	switch {
	case rt.Model == "":
		return embeddingRuntime{}, errors.New("embedding model is not configured")
	case rt.BaseURL == "":
		return embeddingRuntime{}, errors.New("embedding endpoint is not configured")
	case rt.APIKey == "" && rt.Provider != domain.ProviderMLX:
		return embeddingRuntime{}, errors.New("embedding api key is not configured")
	default:
		return rt, nil
	}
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

func makeEmbeddingCacheKey(
	userID, workspace string,
	rt embeddingRuntime,
	inputType string,
	dimensions int,
	text string,
) embeddingCacheKey {
	return embeddingCacheKey{
		userID:     userID,
		workspace:  workspace,
		provider:   rt.Provider,
		baseURL:    rt.BaseURL,
		model:      rt.Model,
		inputType:  inputType,
		dimensions: dimensions,
		textHash:   sha256.Sum256([]byte(text)),
	}
}

func cloneEmbeddingResult(res domain.EmbeddingResult) domain.EmbeddingResult {
	res.Vector = slices.Clone(res.Vector)
	return res
}

func normalizeInputType(value string) string {
	switch strings.ToLower(strings.TrimSpace(value)) {
	case domain.EmbeddingInputQuery:
		return domain.EmbeddingInputQuery
	case domain.EmbeddingInputDocument:
		return domain.EmbeddingInputDocument
	default:
		return ""
	}
}

func maxInFlightForEndpoint(p domain.Provider, rawURL string) int {
	if p == domain.ProviderMLX {
		return 1
	}
	if parsed, err := url.Parse(rawURL); err == nil {
		host := strings.ToLower(parsed.Hostname())
		if host == "127.0.0.1" || host == "localhost" || host == "::1" {
			return 1
		}
	}
	return 2
}

func anyString(value any) string {
	typed, _ := value.(string)
	return typed
}

func firstNonEmpty(values ...string) string {
	for _, value := range values {
		if strings.TrimSpace(value) != "" {
			return value
		}
	}
	return ""
}

var _ ports.EmbeddingClient = (*Service)(nil)

func (s *Service) SetLedger(ledger ports.AICallRepository) { s.ledger = ledger }

func (s *Service) SetProcessingStrategy(strategy string) { s.processingStrategy = strategy }

func (s *Service) SetDefaultDimensions(dims int) {
	if s == nil {
		return
	}
	if dims < 0 {
		dims = 0
	}
	s.defaultDimensions = dims
}

func (s *Service) effectiveDimensions(requested int) int {
	if requested > 0 {
		return requested
	}
	if s != nil && s.defaultDimensions > 0 {
		return s.defaultDimensions
	}
	return 0
}
