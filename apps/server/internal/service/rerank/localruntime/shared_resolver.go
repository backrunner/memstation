package localruntime

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"memstation/apps/server/internal/domain"
	"memstation/apps/server/internal/provider"
)

// SharedRuntimeDescriptor is published atomically (0600) by the supervising
// process (`memstation serve`) so sibling processes (`memstation worker`) on
// the same Apple Silicon host share the single managed MLX worker without
// duplicating model weights or contending for the Metal GPU.
type SharedRuntimeDescriptor struct {
	PID             int       `json:"pid"`
	WorkerPID       int       `json:"worker_pid,omitempty"`
	Backend         string    `json:"backend"`
	Endpoint        string    `json:"endpoint"`
	APIKey          string    `json:"api_key,omitempty"`
	RerankModels    []string  `json:"rerank_models,omitempty"`
	EmbedModel      string    `json:"embed_model,omitempty"`
	EmbedDimensions int       `json:"embed_dimensions,omitempty"`
	UpdatedAt       time.Time `json:"updated_at"`
}

func writeSharedDescriptor(path string, desc SharedRuntimeDescriptor) error {
	path = strings.TrimSpace(path)
	if path == "" {
		return nil
	}
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	raw, err := json.Marshal(desc)
	if err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, ".local-mlx-runtime-*.tmp")
	if err != nil {
		return err
	}
	tmpPath := tmp.Name()
	if err := tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpPath)
		return err
	}
	if _, err := tmp.Write(raw); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpPath)
		return err
	}
	if err := tmp.Close(); err != nil {
		_ = os.Remove(tmpPath)
		return err
	}
	if err := os.Rename(tmpPath, path); err != nil {
		_ = os.Remove(tmpPath)
		return err
	}
	return nil
}

func removeSharedDescriptor(path string) {
	path = strings.TrimSpace(path)
	if path == "" {
		return
	}
	_ = os.Remove(path)
}

// DefaultStateFilePath derives the local MLX descriptor file path alongside
// MemStation's runtime-state file so serve and worker agree automatically.
func DefaultStateFilePath(runtimeStatePath string) string {
	trimmed := strings.TrimSpace(runtimeStatePath)
	if trimmed == "" {
		return filepath.Join(".", "data", "local-mlx-runtime.json")
	}
	return filepath.Join(filepath.Dir(trimmed), "local-mlx-runtime.json")
}

// NewSharedMLXResolver routes domain.ProviderMLX calls to an explicitly
// configured shared MLX URL or to the live loopback worker published by
// `memstation serve` via stateFile. All other providers delegate to base.
func NewSharedMLXResolver(base provider.ConfigResolver, stateFile, explicitURL, explicitAPIKey string) provider.ConfigResolver {
	return &sharedMLXResolver{
		base:           base,
		stateFile:      strings.TrimSpace(stateFile),
		explicitURL:    strings.TrimSpace(explicitURL),
		explicitAPIKey: strings.TrimSpace(explicitAPIKey),
	}
}

type sharedMLXResolver struct {
	base           provider.ConfigResolver
	stateFile      string
	explicitURL    string
	explicitAPIKey string

	mu         sync.RWMutex
	lastMod    time.Time
	lastSize   int64
	cachedDesc SharedRuntimeDescriptor
	hasCached  bool
}

func (r *sharedMLXResolver) Resolve(ctx context.Context, p domain.Provider) (provider.RuntimeConfig, error) {
	if p == domain.ProviderMLX {
		if r.explicitURL != "" {
			return provider.RuntimeConfig{
				BaseURL: r.explicitURL,
				APIKey:  r.explicitAPIKey,
			}, nil
		}
		desc, err := r.loadDescriptor()
		if err != nil {
			return provider.RuntimeConfig{}, err
		}
		return provider.RuntimeConfig{
			BaseURL: desc.Endpoint,
			APIKey:  desc.APIKey,
		}, nil
	}
	if r.base == nil {
		return provider.RuntimeConfig{}, nil
	}
	return r.base.Resolve(ctx, p)
}

func (r *sharedMLXResolver) loadDescriptor() (SharedRuntimeDescriptor, error) {
	if r.stateFile == "" {
		return SharedRuntimeDescriptor{}, errors.New("shared local MLX runtime descriptor is not configured; start memstation serve or set MEMSTATION_MLX_LOCAL_URL")
	}
	info, err := os.Stat(r.stateFile)
	if err != nil {
		return SharedRuntimeDescriptor{}, errors.New("managed local MLX runtime is not running; start memstation serve or set MEMSTATION_MLX_LOCAL_URL")
	}

	r.mu.RLock()
	if r.hasCached && info.ModTime().Equal(r.lastMod) && info.Size() == r.lastSize && r.cachedDesc.Endpoint != "" {
		desc := r.cachedDesc
		r.mu.RUnlock()
		return desc, nil
	}
	r.mu.RUnlock()

	raw, err := os.ReadFile(r.stateFile)
	if err != nil {
		return SharedRuntimeDescriptor{}, err
	}
	var desc SharedRuntimeDescriptor
	if err := json.Unmarshal(raw, &desc); err != nil {
		return SharedRuntimeDescriptor{}, err
	}
	desc.Endpoint = strings.TrimSpace(desc.Endpoint)
	if desc.Endpoint == "" {
		return SharedRuntimeDescriptor{}, errors.New("shared local MLX runtime descriptor has empty endpoint")
	}

	r.mu.Lock()
	r.lastMod = info.ModTime()
	r.lastSize = info.Size()
	r.cachedDesc = desc
	r.hasCached = true
	r.mu.Unlock()
	return desc, nil
}
