package localruntime

import (
	"bufio"
	"bytes"
	"context"
	"crypto/rand"
	_ "embed"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/provider"
)

//go:embed mlx_worker.py
var embeddedMLXWorker []byte

// Status describes the current state of MemStation's built-in local MLX /
// llama.cpp runtime (reranking + Apple Silicon embeddings) for display in the
// Manager dashboard and admin API.
type Status struct {
	MLXSupported      bool              `json:"mlx_supported"`
	Backend           string            `json:"backend,omitempty"`
	State             string            `json:"state"`
	ActiveModel       string            `json:"active_model,omitempty"`
	ActiveModels      []string          `json:"active_models,omitempty"`
	ActiveEmbedModel  string            `json:"active_embed_model,omitempty"`
	EmbedDimensions   int               `json:"embed_dimensions,omitempty"`
	EmbedProfile      string            `json:"embed_profile,omitempty"`
	Profile           string            `json:"profile,omitempty"`
	Profiles          map[string]string `json:"profiles,omitempty"`
	Device            string            `json:"device,omitempty"`
	CachedModels      []string          `json:"cached_models"`
	CachedEmbedModels []string          `json:"cached_embed_models"`
	Error             string            `json:"error,omitempty"`
}

// Manager supervises a single local loopback inference process (unified MLX
// reranker + embedding worker on Apple Silicon, or parallel llama-server),
// supports live MLX model hot-swapping, dual-model cascade residency, and
// cross-process discovery for `memstation worker`.
type Manager struct {
	cfg      Config
	logger   *slog.Logger
	client   *http.Client
	goos     string
	goarch   string
	lookPath func(string) (string, error)
	probeMLX func(string) bool

	// buildCommand is overridable in unit tests to run lightweight mock workers.
	buildCommand func(ctx context.Context, resolved ResolvedRuntime, port int, scriptPath string) *exec.Cmd

	opMu sync.Mutex

	mu                 sync.RWMutex
	resolved           ResolvedRuntime
	port               int
	endpoint           string
	apiKey             string
	scriptPath         string
	activeModels       []string
	activeEmbedModel   string
	activeEmbedDims    int
	activeEmbedProfile string
	activeProfile      string
	activeProfiles     map[string]string
	deviceName         string
	cmd                *exec.Cmd
	exitCh             chan error
	stopCh             chan struct{}
	supDone            chan struct{}
	started            bool
	closed             bool
	lastErr            error
}

func NewManager(cfg Config, logger *slog.Logger) *Manager {
	if logger == nil {
		logger = slog.Default()
	}
	client := provider.NewHTTPClient()
	client.Timeout = 3 * time.Second
	return &Manager{
		cfg:      cfg.Normalized(),
		logger:   logger,
		client:   client,
		goos:     runtime.GOOS,
		goarch:   runtime.GOARCH,
		lookPath: exec.LookPath,
		probeMLX: defaultProbeMLX,
	}
}

func (m *Manager) Start(ctx context.Context) error {
	m.opMu.Lock()
	defer m.opMu.Unlock()
	return m.startLocked(ctx, m.cfg, nil)
}

func (m *Manager) startLocked(ctx context.Context, cfg Config, extraModels []string) error {
	m.mu.Lock()
	if m.started {
		m.mu.Unlock()
		return nil
	}
	if m.closed {
		m.mu.Unlock()
		return errors.New("local rerank manager is closed")
	}
	m.mu.Unlock()

	resolved, err := ResolveBackend(cfg, m.goos, m.goarch, m.lookPath, m.probeMLX)
	if err != nil {
		return err
	}

	port := cfg.Port
	if port == 0 {
		port, err = allocateLoopbackPort()
		if err != nil {
			return fmt.Errorf("allocate local rerank port: %w", err)
		}
	}

	apiKey := cfg.APIKey
	if apiKey == "" {
		apiKey, err = randomBearerToken()
		if err != nil {
			return fmt.Errorf("generate local rerank token: %w", err)
		}
	}

	var scriptPath string
	if resolved.Backend == BackendMLX && m.buildCommand == nil {
		scriptPath, err = writeEmbeddedWorker()
		if err != nil {
			return fmt.Errorf("materialize embedded mlx worker: %w", err)
		}
	}

	var activeModels []string
	if resolved.Model != "" {
		activeModels = append(activeModels, resolved.Model)
	}
	if resolved.Backend == BackendMLX {
		for _, extra := range extraModels {
			extra = strings.TrimSpace(extra)
			if extra != "" && !slices.Contains(activeModels, extra) {
				activeModels = append(activeModels, extra)
			}
		}
	}

	endpoint := fmt.Sprintf("http://127.0.0.1:%d", port)
	m.mu.Lock()
	m.cfg = cfg.Normalized()
	m.resolved = resolved
	m.port = port
	m.endpoint = endpoint
	m.apiKey = apiKey
	m.scriptPath = scriptPath
	m.activeModels = activeModels
	m.activeEmbedModel = resolved.EmbedModel
	m.activeEmbedDims = resolved.EmbedDimensions
	m.activeEmbedProfile = ""
	m.activeProfiles = nil
	m.stopCh = make(chan struct{})
	m.supDone = make(chan struct{})
	m.mu.Unlock()

	if err := m.spawnAndWait(ctx); err != nil {
		m.cleanupScript()
		m.mu.Lock()
		m.endpoint = ""
		m.activeModels = nil
		m.activeEmbedModel = ""
		m.activeEmbedDims = 0
		m.activeEmbedProfile = ""
		m.activeProfiles = nil
		m.lastErr = err
		m.mu.Unlock()
		return err
	}

	m.mu.Lock()
	m.started = true
	m.lastErr = nil
	m.mu.Unlock()

	m.publishSharedDescriptor()

	m.logger.InfoContext(ctx, "managed local runtime ready",
		"backend", resolved.Backend,
		"model", resolved.Model,
		"models", activeModels,
		"embed_model", resolved.EmbedModel,
		"embed_dimensions", resolved.EmbedDimensions,
		"alias", resolved.Alias,
		"endpoint", endpoint,
	)

	go m.supervise()
	return nil
}

// EnsureMLXModel ensures the managed MLX worker is running and has loaded the
// requested MLX reranker model ID or local directory.
func (m *Manager) EnsureMLXModel(ctx context.Context, modelID string) error {
	return m.EnsureMLXModels(ctx, []string{modelID})
}

// EnsureMLXModels ensures the managed MLX worker is running with the exact set
// of 1-2 resident MLX rerank models while preserving any resident MLX embedding model.
func (m *Manager) EnsureMLXModels(ctx context.Context, modelIDs []string) error {
	cleanIDs := cleanModelList(modelIDs)
	if len(cleanIDs) == 0 {
		return errors.New("mlx rerank model name is required")
	}
	if len(cleanIDs) > 2 {
		return fmt.Errorf("at most 2 concurrent MLX rerank models are supported, got %d", len(cleanIDs))
	}

	m.opMu.Lock()
	defer m.opMu.Unlock()

	m.mu.RLock()
	embedModel := m.activeEmbedModel
	embedDims := m.activeEmbedDims
	m.mu.RUnlock()

	return m.ensureMLXRuntimeLocked(ctx, cleanIDs, embedModel, embedDims)
}

// EnsureMLXEmbeddingModel ensures the managed MLX worker is running with the
// requested MLX embedding model while preserving any resident MLX rerankers.
func (m *Manager) EnsureMLXEmbeddingModel(ctx context.Context, embedModelID string, embedDimensions int) error {
	embedModelID = strings.TrimSpace(embedModelID)
	if embedModelID == "" {
		return errors.New("mlx embedding model name is required")
	}
	if embedDimensions < 0 || embedDimensions > 8192 {
		return fmt.Errorf("invalid MLX embedding dimensions %d", embedDimensions)
	}

	m.opMu.Lock()
	defer m.opMu.Unlock()

	m.mu.RLock()
	rerankModels := slices.Clone(m.activeModels)
	m.mu.RUnlock()

	return m.ensureMLXRuntimeLocked(ctx, rerankModels, embedModelID, embedDimensions)
}

// EnsureMLXRuntime atomically reconciles both MLX rerank models (0-2) and MLX
// embedding model (0-1) inside a single shared Apple Silicon MLX worker process.
// If both sets are empty, any running MLX worker is released cleanly.
func (m *Manager) EnsureMLXRuntime(ctx context.Context, rerankModelIDs []string, embedModelID string, embedDimensions int) error {
	cleanRerank := cleanModelList(rerankModelIDs)
	if len(cleanRerank) > 2 {
		return fmt.Errorf("at most 2 concurrent MLX rerank models are supported, got %d", len(cleanRerank))
	}
	embedModelID = strings.TrimSpace(embedModelID)
	if embedDimensions < 0 || embedDimensions > 8192 {
		return fmt.Errorf("invalid MLX embedding dimensions %d", embedDimensions)
	}

	m.opMu.Lock()
	defer m.opMu.Unlock()

	return m.ensureMLXRuntimeLocked(ctx, cleanRerank, embedModelID, embedDimensions)
}

func (m *Manager) ensureMLXRuntimeLocked(ctx context.Context, cleanRerank []string, embedModel string, embedDims int) error {
	m.mu.RLock()
	closed := m.closed
	started := m.started
	backend := m.resolved.Backend
	currentModels := slices.Clone(m.activeModels)
	currentEmbed := m.activeEmbedModel
	currentEmbedDims := m.activeEmbedDims
	endpoint := m.endpoint
	apiKey := m.apiKey
	baseCfg := m.cfg
	m.mu.RUnlock()

	if closed {
		return errors.New("local rerank manager is closed")
	}
	if len(cleanRerank) == 0 && embedModel == "" {
		if started && backend == BackendMLX {
			m.stopWorkerLocked(ctx)
			m.logger.InfoContext(ctx, "released managed local MLX runtime")
		}
		return nil
	}

	if started && backend == BackendMLX {
		if slices.Equal(currentModels, cleanRerank) && currentEmbed == embedModel && currentEmbedDims == embedDims {
			if err := m.checkHealthOnce(ctx, endpoint); err == nil {
				return nil
			}
		}
		return m.syncMLXRuntimeLocked(ctx, endpoint, apiKey, cleanRerank, embedModel, embedDims)
	}

	if started && backend != BackendMLX {
		m.stopWorkerLocked(ctx)
	}

	nextCfg := baseCfg
	nextCfg.Mode = ModeMLX
	if len(cleanRerank) > 0 {
		nextCfg.Model = cleanRerank[0]
		nextCfg.Alias = cleanRerank[0]
	} else {
		nextCfg.Model = ""
		nextCfg.Alias = embedModel
	}
	nextCfg.EmbedModel = embedModel
	nextCfg.EmbedDimensions = embedDims
	var extra []string
	if len(cleanRerank) > 1 {
		extra = cleanRerank[1:]
	}
	return m.startLocked(ctx, nextCfg, extra)
}

// ReleaseMLX unloads MLX reranker models when switching reranking away from
// local MLX. The MLX worker process stays alive if an MLX embedding model is
// still resident, otherwise it stops completely to free unified memory.
func (m *Manager) ReleaseMLX(ctx context.Context) error {
	m.opMu.Lock()
	defer m.opMu.Unlock()

	m.mu.RLock()
	started := m.started
	backend := m.resolved.Backend
	embedModel := m.activeEmbedModel
	embedDims := m.activeEmbedDims
	m.mu.RUnlock()

	if !started || backend != BackendMLX {
		return nil
	}
	if embedModel != "" {
		return m.ensureMLXRuntimeLocked(ctx, nil, embedModel, embedDims)
	}
	m.stopWorkerLocked(ctx)
	m.logger.InfoContext(ctx, "released managed local MLX rerank runtime")
	return nil
}

// ReleaseMLXEmbedding unloads the MLX embedding model. Stops the MLX worker if
// no MLX rerankers remain resident.
func (m *Manager) ReleaseMLXEmbedding(ctx context.Context) error {
	m.opMu.Lock()
	defer m.opMu.Unlock()

	m.mu.RLock()
	started := m.started
	backend := m.resolved.Backend
	rerankModels := slices.Clone(m.activeModels)
	m.mu.RUnlock()

	if !started || backend != BackendMLX {
		return nil
	}
	if len(rerankModels) > 0 {
		return m.ensureMLXRuntimeLocked(ctx, rerankModels, "", 0)
	}
	m.stopWorkerLocked(ctx)
	m.logger.InfoContext(ctx, "released managed local MLX embedding runtime")
	return nil
}

func (m *Manager) syncMLXRuntimeLocked(ctx context.Context, endpoint, apiKey string, rerankModels []string, embedModel string, embedDims int) error {
	loadTimeout := m.cfg.StartupTimeout
	if loadTimeout <= 0 {
		loadTimeout = 120 * time.Second
	}
	reqCtx, cancel := context.WithTimeout(ctx, loadTimeout)
	defer cancel()

	modelsPayload := rerankModels
	if modelsPayload == nil {
		modelsPayload = []string{}
	}
	reqBody := map[string]any{
		"models": modelsPayload,
	}
	if embedModel != "" || m.hasActiveEmbedModel() {
		reqBody["embed_model"] = embedModel
		reqBody["embed_dimensions"] = embedDims
	}
	body, err := json.Marshal(reqBody)
	if err != nil {
		return err
	}
	req, err := http.NewRequestWithContext(reqCtx, http.MethodPost, strings.TrimRight(endpoint, "/")+"/admin/load", bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	if apiKey != "" {
		req.Header.Set("Authorization", "Bearer "+apiKey)
	}

	swapClient := provider.NewHTTPClient()
	swapClient.Timeout = loadTimeout
	resp, err := swapClient.Do(req)
	if err != nil {
		return fmt.Errorf("sync MLX models rerank=%v embed=%q: %w", rerankModels, embedModel, err)
	}
	defer resp.Body.Close()

	raw, _ := io.ReadAll(io.LimitReader(resp.Body, 16*1024))
	var payload struct {
		Status          string            `json:"status"`
		Model           string            `json:"model"`
		Models          []string          `json:"models"`
		EmbedModel      string            `json:"embed_model"`
		EmbedDimensions int               `json:"embed_dimensions"`
		EmbedProfile    string            `json:"embed_profile"`
		Alias           string            `json:"alias"`
		Profile         string            `json:"profile"`
		Profiles        map[string]string `json:"profiles"`
		Device          string            `json:"device"`
		LoadMS          float64           `json:"load_ms"`
		Error           string            `json:"error"`
	}
	_ = json.Unmarshal(raw, &payload)

	if resp.StatusCode != http.StatusOK {
		msg := strings.TrimSpace(payload.Error)
		if msg == "" {
			msg = fmt.Sprintf("status %d", resp.StatusCode)
		}
		return fmt.Errorf("load MLX models rerank=%v embed=%q: %s", rerankModels, embedModel, msg)
	}

	primary := ""
	resident := slices.Clone(rerankModels)
	if len(payload.Models) > 0 || len(rerankModels) == 0 {
		resident = slices.Clone(payload.Models)
	}
	if len(resident) > 0 {
		primary = resident[0]
	}
	resolvedEmbed := embedModel
	if payload.EmbedModel != "" || embedModel == "" {
		resolvedEmbed = strings.TrimSpace(payload.EmbedModel)
	}
	resolvedEmbedDims := embedDims
	if payload.EmbedDimensions > 0 {
		resolvedEmbedDims = payload.EmbedDimensions
	}

	m.mu.Lock()
	m.resolved.Model = primary
	if primary != "" {
		m.resolved.Alias = primary
	} else if resolvedEmbed != "" {
		m.resolved.Alias = resolvedEmbed
	}
	m.resolved.EmbedModel = resolvedEmbed
	m.resolved.EmbedDimensions = resolvedEmbedDims
	m.cfg.Model = primary
	m.cfg.Alias = m.resolved.Alias
	m.cfg.EmbedModel = resolvedEmbed
	m.cfg.EmbedDimensions = resolvedEmbedDims
	m.activeModels = resident
	m.activeEmbedModel = resolvedEmbed
	m.activeEmbedDims = resolvedEmbedDims
	m.activeEmbedProfile = strings.TrimSpace(payload.EmbedProfile)
	m.activeProfile = payload.Profile
	if len(payload.Profiles) > 0 {
		m.activeProfiles = make(map[string]string, len(payload.Profiles))
		for k, v := range payload.Profiles {
			m.activeProfiles[k] = v
		}
	} else if payload.Profile != "" && primary != "" {
		m.activeProfiles = map[string]string{primary: payload.Profile}
	} else {
		m.activeProfiles = nil
	}
	if payload.Device != "" {
		m.deviceName = payload.Device
	}
	m.lastErr = nil
	m.mu.Unlock()

	m.publishSharedDescriptor()

	m.logger.InfoContext(ctx, "synced managed MLX runtime models",
		"models", resident,
		"embed_model", resolvedEmbed,
		"embed_dimensions", resolvedEmbedDims,
		"profiles", payload.Profiles,
		"load_ms", payload.LoadMS,
	)
	return nil
}

func (m *Manager) hasActiveEmbedModel() bool {
	m.mu.RLock()
	defer m.mu.RUnlock()
	return m.activeEmbedModel != ""
}

func (m *Manager) stopWorkerLocked(ctx context.Context) {
	m.mu.Lock()
	stopCh := m.stopCh
	supDone := m.supDone
	started := m.started
	stateFile := m.cfg.StateFile
	m.stopCh = nil
	m.supDone = nil
	m.started = false
	m.endpoint = ""
	m.activeModels = nil
	m.activeEmbedModel = ""
	m.activeEmbedDims = 0
	m.activeEmbedProfile = ""
	m.activeProfile = ""
	m.activeProfiles = nil
	m.mu.Unlock()

	removeSharedDescriptor(stateFile)

	if stopCh != nil {
		close(stopCh)
	}
	m.stopCurrentProcess(ctx)
	if started && supDone != nil {
		select {
		case <-supDone:
		case <-ctx.Done():
		case <-time.After(6 * time.Second):
		}
	}
	m.cleanupScript()
	m.mu.Lock()
	m.lastErr = nil
	m.mu.Unlock()
}

func (m *Manager) publishSharedDescriptor() {
	m.mu.RLock()
	stateFile := m.cfg.StateFile
	backend := m.resolved.Backend
	endpoint := m.endpoint
	apiKey := m.apiKey
	models := slices.Clone(m.activeModels)
	embedModel := m.activeEmbedModel
	embedDims := m.activeEmbedDims
	var workerPID int
	if m.cmd != nil && m.cmd.Process != nil {
		workerPID = m.cmd.Process.Pid
	}
	m.mu.RUnlock()

	if stateFile == "" || backend != BackendMLX || endpoint == "" {
		return
	}
	if err := writeSharedDescriptor(stateFile, SharedRuntimeDescriptor{
		PID:             os.Getpid(),
		WorkerPID:       workerPID,
		Backend:         backend,
		Endpoint:        endpoint,
		APIKey:          apiKey,
		RerankModels:    models,
		EmbedModel:      embedModel,
		EmbedDimensions: embedDims,
		UpdatedAt:       time.Now().UTC(),
	}); err != nil {
		m.logger.Warn("failed to write shared MLX runtime descriptor", "path", stateFile, "error", err)
	}
}

func (m *Manager) Endpoint() string {
	m.mu.RLock()
	defer m.mu.RUnlock()
	return m.endpoint
}

func (m *Manager) APIKey() string {
	m.mu.RLock()
	defer m.mu.RUnlock()
	return m.apiKey
}

func (m *Manager) Backend() string {
	m.mu.RLock()
	defer m.mu.RUnlock()
	return m.resolved.Backend
}

func (m *Manager) Alias() string {
	m.mu.RLock()
	defer m.mu.RUnlock()
	return m.resolved.Alias
}

func (m *Manager) ModelRef() string {
	m.mu.RLock()
	backend := m.resolved.Backend
	model := m.resolved.Model
	alias := m.resolved.Alias
	m.mu.RUnlock()
	if backend == BackendMLX {
		if model == "" {
			return ""
		}
		return string(domain.ProviderMLX) + ":" + model
	}
	if alias == "" {
		return ""
	}
	return string(domain.ProviderRerankCompatible) + ":" + alias
}

func (m *Manager) EmbedModelRef() string {
	m.mu.RLock()
	backend := m.resolved.Backend
	embedModel := m.activeEmbedModel
	m.mu.RUnlock()
	if backend == BackendMLX && embedModel != "" {
		return string(domain.ProviderMLX) + ":" + embedModel
	}
	return ""
}

func (m *Manager) Status() Status {
	m.mu.RLock()
	started := m.started
	closed := m.closed
	backend := m.resolved.Backend
	model := m.resolved.Model
	activeModels := slices.Clone(m.activeModels)
	activeEmbed := m.activeEmbedModel
	embedDims := m.activeEmbedDims
	embedProfile := m.activeEmbedProfile
	profile := m.activeProfile
	var profiles map[string]string
	if len(m.activeProfiles) > 0 {
		profiles = make(map[string]string, len(m.activeProfiles))
		for k, v := range m.activeProfiles {
			profiles[k] = v
		}
	}
	device := m.deviceName
	lastErr := m.lastErr
	m.mu.RUnlock()

	mlxSupported := m.goos == "darwin" && m.goarch == "arm64"
	st := Status{
		MLXSupported:      mlxSupported,
		Backend:           backend,
		CachedModels:      DiscoverCachedMLXModels(),
		CachedEmbedModels: DiscoverCachedMLXEmbeddingModels(),
	}
	if closed {
		st.State = "stopped"
		return st
	}
	if started {
		st.ActiveModel = model
		if len(activeModels) > 0 {
			st.ActiveModels = activeModels
		} else if model != "" {
			st.ActiveModels = []string{model}
		}
		st.ActiveEmbedModel = activeEmbed
		st.EmbedDimensions = embedDims
		st.EmbedProfile = embedProfile
		st.Profile = profile
		st.Profiles = profiles
		st.Device = device
		if lastErr != nil {
			st.State = "error"
			st.Error = lastErr.Error()
		} else {
			st.State = "ready"
		}
		return st
	}
	if !mlxSupported {
		st.State = "unsupported"
		return st
	}
	st.State = "idle"
	if lastErr != nil {
		st.Error = lastErr.Error()
	}
	return st
}

func (m *Manager) Health(ctx context.Context) error {
	m.mu.RLock()
	endpoint := m.endpoint
	started := m.started
	closed := m.closed
	lastErr := m.lastErr
	m.mu.RUnlock()

	if closed {
		return errors.New("local rerank runtime is stopped")
	}
	if !started || endpoint == "" {
		// Idle (not currently using local runtime) is healthy.
		if lastErr != nil {
			return fmt.Errorf("local rerank runtime unavailable: %w", lastErr)
		}
		return nil
	}
	return m.checkHealthOnce(ctx, endpoint)
}

// WrapResolver routes mlx calls (both rerank and embedding scopes) to the
// managed MLX loopback worker and routes rerank_compatible calls to the
// managed llama-server only when llama backend is active. Cloud providers and
// external endpoints pass through untouched to base.
func (m *Manager) WrapResolver(base provider.ConfigResolver) provider.ConfigResolver {
	return managedResolver{base: base, manager: m}
}

type managedResolver struct {
	base    provider.ConfigResolver
	manager *Manager
}

func (r managedResolver) Resolve(ctx context.Context, p domain.Provider) (provider.RuntimeConfig, error) {
	if r.manager != nil {
		switch p {
		case domain.ProviderMLX:
			if ep := r.manager.Endpoint(); ep != "" && r.manager.Backend() == BackendMLX {
				return provider.RuntimeConfig{
					BaseURL: ep,
					APIKey:  r.manager.APIKey(),
				}, nil
			}
			return provider.RuntimeConfig{}, errors.New("managed local MLX runtime is not running")
		case domain.ProviderRerankCompatible:
			if ep := r.manager.Endpoint(); ep != "" && r.manager.Backend() == BackendLlama {
				return provider.RuntimeConfig{
					BaseURL: ep,
					APIKey:  r.manager.APIKey(),
				}, nil
			}
		}
	}
	if r.base == nil {
		return provider.RuntimeConfig{}, nil
	}
	return r.base.Resolve(ctx, p)
}

func (m *Manager) Close(ctx context.Context) error {
	m.opMu.Lock()
	defer m.opMu.Unlock()

	m.mu.Lock()
	if m.closed {
		m.mu.Unlock()
		return nil
	}
	m.closed = true
	m.mu.Unlock()

	m.stopWorkerLocked(ctx)
	return nil
}

func (m *Manager) spawnAndWait(ctx context.Context) error {
	m.mu.RLock()
	resolved := m.resolved
	port := m.port
	endpoint := m.endpoint
	scriptPath := m.scriptPath
	apiKey := m.apiKey
	activeModels := slices.Clone(m.activeModels)
	m.mu.RUnlock()

	var cmd *exec.Cmd
	if m.buildCommand != nil {
		cmd = m.buildCommand(ctx, resolved, port, scriptPath)
	} else {
		var extraModels []string
		if len(activeModels) > 1 {
			extraModels = activeModels[1:]
		}
		cmd = m.defaultCommand(resolved, port, scriptPath, extraModels)
	}
	configureProcessGroup(cmd)
	env := cmd.Env
	if len(env) == 0 {
		env = os.Environ()
	}
	if apiKey != "" {
		env = append(env, "MEMSTATION_RERANK_API_KEY="+apiKey)
		if resolved.Backend == BackendLlama {
			env = append(env, "LLAMA_API_KEY="+apiKey)
		}
	}
	cmd.Env = env

	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return err
	}
	stderr, err := cmd.StderrPipe()
	if err != nil {
		return err
	}
	if err := cmd.Start(); err != nil {
		return fmt.Errorf("start local rerank worker (%s): %w", resolved.Backend, err)
	}

	exitCh := make(chan error, 1)
	go m.forwardLogs(stdout, "stdout", resolved.Backend)
	go m.forwardLogs(stderr, "stderr", resolved.Backend)
	go func() {
		exitCh <- cmd.Wait()
	}()

	m.mu.Lock()
	m.cmd = cmd
	m.exitCh = exitCh
	m.mu.Unlock()

	deadline := time.NewTimer(m.cfg.StartupTimeout)
	defer deadline.Stop()
	ticker := time.NewTicker(150 * time.Millisecond)
	defer ticker.Stop()

	for {
		if err := m.checkHealthOnce(ctx, endpoint); err == nil {
			return nil
		}
		select {
		case err := <-exitCh:
			m.clearCmd(cmd)
			if err == nil {
				return fmt.Errorf("local rerank worker (%s) exited before becoming ready", resolved.Backend)
			}
			return fmt.Errorf("local rerank worker (%s) exited during startup: %w", resolved.Backend, err)
		case <-deadline.C:
			m.stopCurrentProcess(context.Background())
			return fmt.Errorf("local rerank worker (%s) failed health check within %s", resolved.Backend, m.cfg.StartupTimeout)
		case <-ctx.Done():
			m.stopCurrentProcess(context.Background())
			return ctx.Err()
		case <-ticker.C:
		}
	}
}

func (m *Manager) supervise() {
	m.mu.RLock()
	supDone := m.supDone
	m.mu.RUnlock()
	defer func() {
		if supDone != nil {
			close(supDone)
		}
	}()

	backoff := time.Second
	const maxBackoff = 10 * time.Second

	for {
		m.mu.RLock()
		exitCh := m.exitCh
		stopCh := m.stopCh
		backend := m.resolved.Backend
		m.mu.RUnlock()

		if exitCh == nil || stopCh == nil {
			return
		}

		select {
		case <-stopCh:
			return
		case err := <-exitCh:
			m.mu.Lock()
			closed := m.closed || m.stopCh != stopCh
			m.lastErr = err
			m.cmd = nil
			m.exitCh = nil
			m.mu.Unlock()
			if closed {
				return
			}
			m.logger.Warn("managed local worker exited unexpectedly; restarting",
				"backend", backend,
				"error", err,
				"backoff", backoff.String(),
			)

			timer := time.NewTimer(backoff)
			select {
			case <-stopCh:
				timer.Stop()
				return
			case <-timer.C:
			}

			restartCtx, cancel := context.WithTimeout(context.Background(), m.cfg.StartupTimeout)
			restartErr := m.spawnAndWait(restartCtx)
			cancel()
			if restartErr != nil {
				m.mu.Lock()
				m.lastErr = restartErr
				closed = m.closed || m.stopCh != stopCh
				m.mu.Unlock()
				if closed {
					return
				}
				m.logger.Error("managed local worker restart failed",
					"backend", backend,
					"error", restartErr,
				)
				backoff = min(backoff*2, maxBackoff)
				retryTimer := time.NewTimer(backoff)
				select {
				case <-stopCh:
					retryTimer.Stop()
					return
				case <-retryTimer.C:
				}
				retryCh := make(chan error, 1)
				retryCh <- restartErr
				m.mu.Lock()
				if !m.closed && m.stopCh == stopCh {
					m.exitCh = retryCh
				}
				m.mu.Unlock()
				continue
			}

			backoff = time.Second
			m.mu.Lock()
			m.lastErr = nil
			m.mu.Unlock()
			m.publishSharedDescriptor()
			m.logger.Info("managed local worker restarted", "backend", backend)
		}
	}
}

func (m *Manager) defaultCommand(resolved ResolvedRuntime, port int, scriptPath string, extraModels []string) *exec.Cmd {
	if resolved.Backend == BackendMLX {
		args := []string{
			scriptPath,
			"--alias", resolved.Alias,
			"--host", "127.0.0.1",
			"--port", strconv.Itoa(port),
			"--max-batch-docs", strconv.Itoa(m.cfg.MaxBatchDocs),
			"--max-batch-tokens", strconv.Itoa(m.cfg.MaxBatchTokens),
			"--max-doc-tokens", strconv.Itoa(m.cfg.MaxDocTokens),
			"--cache-limit-mb", strconv.Itoa(m.cfg.CacheLimitMB),
		}
		if resolved.Model != "" {
			args = append(args, "--model", resolved.Model)
		}
		for _, extra := range extraModels {
			extra = strings.TrimSpace(extra)
			if extra != "" && extra != resolved.Model {
				args = append(args, "--extra-model", extra)
			}
		}
		if resolved.EmbedModel != "" {
			args = append(args, "--embed-model", resolved.EmbedModel)
			if resolved.EmbedDimensions > 0 {
				args = append(args, "--embed-dimensions", strconv.Itoa(resolved.EmbedDimensions))
			}
		}
		if m.cfg.DisablePrefix {
			args = append(args, "--no-prefix-cache")
		}
		return exec.Command(resolved.Binary, args...)
	}

	args := []string{
		"--model", resolved.Model,
		"--alias", resolved.Alias,
		"--reranking",
		"--host", "127.0.0.1",
		"--port", strconv.Itoa(port),
		"--ctx-size", strconv.Itoa(m.cfg.ContextSize),
		"--batch-size", strconv.Itoa(m.cfg.BatchSize),
		"--ubatch-size", strconv.Itoa(m.cfg.UBatchSize),
		"--parallel", strconv.Itoa(m.cfg.Parallel),
		"-kvu",
		"--log-verbosity", "1",
	}
	return exec.Command(resolved.Binary, args...)
}

func (m *Manager) checkHealthOnce(ctx context.Context, endpoint string) error {
	reqCtx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	req, err := http.NewRequestWithContext(reqCtx, http.MethodGet, strings.TrimRight(endpoint, "/")+"/health", nil)
	if err != nil {
		return err
	}
	resp, err := m.client.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	raw, _ := io.ReadAll(io.LimitReader(resp.Body, 8192))
	if resp.StatusCode != http.StatusOK {
		return fmt.Errorf("health endpoint returned status %d", resp.StatusCode)
	}
	var meta struct {
		Models          []string          `json:"models"`
		EmbedModel      string            `json:"embed_model"`
		EmbedDimensions int               `json:"embed_dimensions"`
		EmbedProfile    string            `json:"embed_profile"`
		Profile         string            `json:"profile"`
		Profiles        map[string]string `json:"profiles"`
		Device          string            `json:"device"`
	}
	if json.Unmarshal(raw, &meta) == nil && (len(meta.Models) > 0 || meta.EmbedModel != "" || meta.Profile != "" || len(meta.Profiles) > 0 || meta.Device != "") {
		m.mu.Lock()
		if len(meta.Models) > 0 {
			m.activeModels = slices.Clone(meta.Models)
		}
		if meta.EmbedModel != "" {
			m.activeEmbedModel = strings.TrimSpace(meta.EmbedModel)
		}
		if meta.EmbedDimensions > 0 {
			m.activeEmbedDims = meta.EmbedDimensions
		}
		if meta.EmbedProfile != "" {
			m.activeEmbedProfile = strings.TrimSpace(meta.EmbedProfile)
		}
		if meta.Profile != "" {
			m.activeProfile = meta.Profile
		}
		if len(meta.Profiles) > 0 {
			m.activeProfiles = make(map[string]string, len(meta.Profiles))
			for k, v := range meta.Profiles {
				m.activeProfiles[k] = v
			}
		}
		if meta.Device != "" {
			m.deviceName = meta.Device
		}
		m.mu.Unlock()
	}
	return nil
}

func (m *Manager) stopCurrentProcess(ctx context.Context) {
	m.mu.Lock()
	cmd := m.cmd
	exitCh := m.exitCh
	m.mu.Unlock()
	if cmd == nil || cmd.Process == nil {
		return
	}
	terminateProcessGroup(cmd)
	timer := time.NewTimer(5 * time.Second)
	defer timer.Stop()
	select {
	case err := <-exitCh:
		_ = err
	case <-ctx.Done():
		killProcessGroup(cmd)
	case <-timer.C:
		killProcessGroup(cmd)
		select {
		case err := <-exitCh:
			_ = err
		case <-time.After(1 * time.Second):
		}
	}
	m.clearCmd(cmd)
}

func (m *Manager) clearCmd(target *exec.Cmd) {
	m.mu.Lock()
	if m.cmd == target {
		m.cmd = nil
	}
	m.mu.Unlock()
}

func (m *Manager) cleanupScript() {
	m.mu.Lock()
	path := m.scriptPath
	m.scriptPath = ""
	m.mu.Unlock()
	if path != "" {
		_ = os.Remove(path)
	}
}

func (m *Manager) forwardLogs(r io.Reader, stream, backend string) {
	scanner := bufio.NewScanner(r)
	scanner.Buffer(make([]byte, 0, 16*1024), 256*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		m.logger.Debug("local runtime worker output", "backend", backend, "stream", stream, "line", line)
	}
}

// DiscoverCachedMLXModels scans standard Hugging Face hub cache directories for
// locally cached MLX reranker repositories so the Manager UI can offer them as
// quick-select options without hardcoding a closed list.
func DiscoverCachedMLXModels() []string {
	return discoverCachedHFRepos(func(lower string) bool {
		return strings.Contains(lower, "rerank") && !strings.Contains(lower, "gguf")
	})
}

// DiscoverCachedMLXEmbeddingModels scans standard Hugging Face hub cache
// directories for locally cached MLX embedding repositories.
func DiscoverCachedMLXEmbeddingModels() []string {
	return discoverCachedHFRepos(func(lower string) bool {
		if strings.Contains(lower, "rerank") || strings.Contains(lower, "gguf") {
			return false
		}
		return strings.Contains(lower, "embed") ||
			strings.Contains(lower, "bge-") ||
			strings.Contains(lower, "gte-") ||
			strings.Contains(lower, "e5-")
	})
}

func discoverCachedHFRepos(match func(lower string) bool) []string {
	var dirs []string
	if hub := strings.TrimSpace(os.Getenv("HF_HUB_CACHE")); hub != "" {
		dirs = append(dirs, hub)
	}
	if hfHome := strings.TrimSpace(os.Getenv("HF_HOME")); hfHome != "" {
		dirs = append(dirs, filepath.Join(hfHome, "hub"))
	}
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		dirs = append(dirs, filepath.Join(home, ".cache", "huggingface", "hub"))
	}

	seen := map[string]bool{}
	var out []string
	for _, dir := range dirs {
		entries, err := os.ReadDir(dir)
		if err != nil {
			continue
		}
		for _, entry := range entries {
			if !entry.IsDir() {
				continue
			}
			name := entry.Name()
			if !strings.HasPrefix(name, "models--") {
				continue
			}
			if !match(strings.ToLower(name)) {
				continue
			}
			// Verify at least one snapshot exists so incomplete empty dirs are excluded.
			snaps, err := os.ReadDir(filepath.Join(dir, name, "snapshots"))
			if err != nil || len(snaps) == 0 {
				continue
			}
			repo := strings.ReplaceAll(strings.TrimPrefix(name, "models--"), "--", "/")
			if repo != "" && !seen[repo] {
				seen[repo] = true
				out = append(out, repo)
			}
		}
	}
	slices.Sort(out)
	if out == nil {
		return []string{}
	}
	return out
}

func cleanModelList(modelIDs []string) []string {
	cleanIDs := make([]string, 0, len(modelIDs))
	for _, raw := range modelIDs {
		id := strings.TrimSpace(raw)
		if id == "" || slices.Contains(cleanIDs, id) {
			continue
		}
		cleanIDs = append(cleanIDs, id)
	}
	return cleanIDs
}

func allocateLoopbackPort() (int, error) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return 0, err
	}
	defer ln.Close()
	addr, ok := ln.Addr().(*net.TCPAddr)
	if !ok {
		return 0, errors.New("unexpected listener address type")
	}
	return addr.Port, nil
}

func randomBearerToken() (string, error) {
	buf := make([]byte, 24)
	if _, err := rand.Read(buf); err != nil {
		return "", err
	}
	return hex.EncodeToString(buf), nil
}

func writeEmbeddedWorker() (string, error) {
	f, err := os.CreateTemp("", "memstation-mlx-worker-*.py")
	if err != nil {
		return "", err
	}
	path := f.Name()
	if err := f.Chmod(0o600); err != nil {
		_ = f.Close()
		_ = os.Remove(path)
		return "", err
	}
	if _, err := f.Write(embeddedMLXWorker); err != nil {
		_ = f.Close()
		_ = os.Remove(path)
		return "", err
	}
	if err := f.Close(); err != nil {
		_ = os.Remove(path)
		return "", err
	}
	return path, nil
}
