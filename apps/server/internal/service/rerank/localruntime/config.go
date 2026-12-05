package localruntime

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"
)

const (
	ModeOff   = "off"
	ModeAuto  = "auto"
	ModeMLX   = "mlx"
	ModeLlama = "llama"

	BackendMLX   = "mlx"
	BackendLlama = "llama"
)

// Config configures MemStation's built-in managed local MLX / llama.cpp sidecar
// supporting both reranking and Apple Silicon MLX embeddings in one process.
type Config struct {
	Mode            string
	Model           string
	EmbedModel      string
	EmbedDimensions int
	Alias           string
	PythonBin       string
	LlamaBin        string
	Port            int
	APIKey          string
	StateFile       string
	MaxBatchDocs    int
	MaxBatchTokens  int
	MaxDocTokens    int
	CacheLimitMB    int
	Parallel        int
	ContextSize     int
	BatchSize       int
	UBatchSize      int
	StartupTimeout  time.Duration
	DisablePrefix   bool
}

func DefaultConfig() Config {
	return Config{
		Mode:           ModeOff,
		Alias:          "local-ranker",
		LlamaBin:       "llama-server",
		Port:           0,
		MaxBatchDocs:   64,
		MaxBatchTokens: 16384,
		MaxDocTokens:   24576,
		CacheLimitMB:   2048,
		Parallel:       8,
		ContextSize:    32768,
		BatchSize:      8192,
		UBatchSize:     4096,
		StartupTimeout: 120 * time.Second,
	}
}

func (c Config) Normalized() Config {
	def := DefaultConfig()
	c.Mode = strings.ToLower(strings.TrimSpace(c.Mode))
	if c.Mode == "" {
		c.Mode = ModeOff
	}
	c.Model = strings.TrimSpace(c.Model)
	c.EmbedModel = strings.TrimSpace(c.EmbedModel)
	c.StateFile = strings.TrimSpace(c.StateFile)
	c.Alias = strings.TrimSpace(c.Alias)
	if c.Alias == "" {
		c.Alias = def.Alias
	}
	c.PythonBin = strings.TrimSpace(c.PythonBin)
	c.LlamaBin = strings.TrimSpace(c.LlamaBin)
	if c.LlamaBin == "" {
		c.LlamaBin = def.LlamaBin
	}
	c.APIKey = strings.TrimSpace(c.APIKey)
	if c.MaxBatchDocs <= 0 {
		c.MaxBatchDocs = def.MaxBatchDocs
	}
	if c.MaxBatchTokens <= 0 {
		c.MaxBatchTokens = def.MaxBatchTokens
	}
	if c.MaxDocTokens <= 0 {
		c.MaxDocTokens = def.MaxDocTokens
	}
	if c.CacheLimitMB <= 0 {
		c.CacheLimitMB = def.CacheLimitMB
	}
	if c.Parallel <= 0 {
		c.Parallel = def.Parallel
	}
	if c.ContextSize <= 0 {
		c.ContextSize = def.ContextSize
	}
	if c.BatchSize <= 0 {
		c.BatchSize = def.BatchSize
	}
	if c.UBatchSize <= 0 {
		c.UBatchSize = def.UBatchSize
	}
	if c.StartupTimeout <= 0 {
		c.StartupTimeout = def.StartupTimeout
	}
	return c
}

func (c Config) Enabled() bool {
	mode := strings.ToLower(strings.TrimSpace(c.Mode))
	return mode != "" && mode != ModeOff
}

func (c Config) Validate() error {
	mode := strings.ToLower(strings.TrimSpace(c.Mode))
	if mode == "" {
		mode = ModeOff
	}
	switch mode {
	case ModeOff:
		return nil
	case ModeAuto, ModeMLX, ModeLlama:
	default:
		return fmt.Errorf("invalid MEMSTATION_RERANK_LOCAL_RUNTIME %q: expected off, auto, mlx, or llama", c.Mode)
	}
	if strings.TrimSpace(c.Model) == "" && strings.TrimSpace(c.EmbedModel) == "" {
		return errors.New("MEMSTATION_RERANK_LOCAL_MODEL or MEMSTATION_EMBEDDING_LOCAL_MODEL is required when MEMSTATION_RERANK_LOCAL_RUNTIME is enabled")
	}
	if c.EmbedDimensions < 0 || c.EmbedDimensions > 8192 {
		return fmt.Errorf("invalid MEMSTATION_EMBEDDING_DIMENSIONS %d", c.EmbedDimensions)
	}
	if c.Port < 0 || c.Port > 65535 {
		return fmt.Errorf("invalid MEMSTATION_RERANK_LOCAL_PORT %d", c.Port)
	}
	if c.MaxBatchDocs < 0 || c.MaxBatchDocs > 512 {
		return fmt.Errorf("invalid MEMSTATION_RERANK_LOCAL_MAX_BATCH_DOCS %d", c.MaxBatchDocs)
	}
	if c.MaxBatchTokens < 0 || c.MaxBatchTokens > 262144 {
		return fmt.Errorf("invalid MEMSTATION_RERANK_LOCAL_MAX_BATCH_TOKENS %d", c.MaxBatchTokens)
	}
	if c.MaxDocTokens < 0 || c.MaxDocTokens > 131072 {
		return fmt.Errorf("invalid MEMSTATION_RERANK_LOCAL_MAX_DOC_TOKENS %d", c.MaxDocTokens)
	}
	if c.CacheLimitMB < 0 || c.CacheLimitMB > 65536 {
		return fmt.Errorf("invalid MEMSTATION_RERANK_LOCAL_CACHE_LIMIT_MB %d", c.CacheLimitMB)
	}
	if c.Parallel < 0 || c.Parallel > 64 {
		return fmt.Errorf("invalid MEMSTATION_RERANK_LOCAL_PARALLEL %d", c.Parallel)
	}
	if c.ContextSize < 0 || c.ContextSize > 262144 {
		return fmt.Errorf("invalid MEMSTATION_RERANK_LOCAL_CONTEXT %d", c.ContextSize)
	}
	if c.StartupTimeout < 0 || c.StartupTimeout > 30*time.Minute {
		return fmt.Errorf("invalid MEMSTATION_RERANK_LOCAL_STARTUP_TIMEOUT %s", c.StartupTimeout)
	}
	return nil
}

type ResolvedRuntime struct {
	Backend         string
	Binary          string
	Model           string
	EmbedModel      string
	EmbedDimensions int
	Alias           string
	IsAppleM        bool
}

func isGGUFModel(model string) bool {
	return strings.HasSuffix(strings.ToLower(strings.TrimSpace(model)), ".gguf")
}

// ResolveBackend selects the local inference backend for the current host.
// On macOS Apple Silicon (darwin/arm64), auto mode prioritizes MLX for non-GGUF
// models and uses parallel llama-server for GGUF models or other platforms.
func ResolveBackend(
	cfg Config,
	goos, goarch string,
	lookPath func(string) (string, error),
	probeMLX func(string) bool,
) (ResolvedRuntime, error) {
	cfg = cfg.Normalized()
	if err := cfg.Validate(); err != nil {
		return ResolvedRuntime{}, err
	}
	if !cfg.Enabled() {
		return ResolvedRuntime{}, errors.New("local rerank runtime is disabled")
	}
	if lookPath == nil {
		lookPath = exec.LookPath
	}
	if probeMLX == nil {
		probeMLX = defaultProbeMLX
	}

	appleSilicon := goos == "darwin" && goarch == "arm64"
	resolveMLX := func() (ResolvedRuntime, error) {
		if !appleSilicon {
			return ResolvedRuntime{}, fmt.Errorf("mlx local runtime requires macOS Apple Silicon (darwin/arm64), got %s/%s", goos, goarch)
		}
		if cfg.Model != "" && isGGUFModel(cfg.Model) {
			return ResolvedRuntime{}, fmt.Errorf("mlx rerank runtime requires an MLX model directory or Hugging Face repo, not a GGUF file (%q)", cfg.Model)
		}
		if cfg.EmbedModel != "" && isGGUFModel(cfg.EmbedModel) {
			return ResolvedRuntime{}, fmt.Errorf("mlx embedding runtime requires an MLX model directory or Hugging Face repo, not a GGUF file (%q)", cfg.EmbedModel)
		}
		pyBin, err := resolvePythonBinary(cfg.PythonBin, lookPath)
		if err != nil {
			return ResolvedRuntime{}, err
		}
		if !probeMLX(pyBin) {
			return ResolvedRuntime{}, fmt.Errorf("mlx Python environment %q is missing required packages (mlx, mlx-lm, starlette, uvicorn)", pyBin)
		}
		return ResolvedRuntime{
			Backend:         BackendMLX,
			Binary:          pyBin,
			Model:           cfg.Model,
			EmbedModel:      cfg.EmbedModel,
			EmbedDimensions: cfg.EmbedDimensions,
			Alias:           cfg.Alias,
			IsAppleM:        true,
		}, nil
	}

	resolveLlama := func() (ResolvedRuntime, error) {
		if cfg.Model == "" {
			return ResolvedRuntime{}, errors.New("llama local runtime requires MEMSTATION_RERANK_LOCAL_MODEL")
		}
		bin, err := lookPath(cfg.LlamaBin)
		if err != nil {
			return ResolvedRuntime{}, fmt.Errorf("llama-server binary %q not found: %w", cfg.LlamaBin, err)
		}
		return ResolvedRuntime{
			Backend:  BackendLlama,
			Binary:   bin,
			Model:    cfg.Model,
			Alias:    cfg.Alias,
			IsAppleM: appleSilicon,
		}, nil
	}

	switch cfg.Mode {
	case ModeMLX:
		return resolveMLX()
	case ModeLlama:
		return resolveLlama()
	case ModeAuto:
		if appleSilicon && !isGGUFModel(cfg.Model) && !isGGUFModel(cfg.EmbedModel) {
			return resolveMLX()
		}
		return resolveLlama()
	default:
		return ResolvedRuntime{}, fmt.Errorf("unsupported local rerank mode %q", cfg.Mode)
	}
}

func resolvePythonBinary(configured string, lookPath func(string) (string, error)) (string, error) {
	if configured != "" {
		if filepath.IsAbs(configured) || strings.Contains(configured, string(os.PathSeparator)) {
			if info, err := os.Stat(configured); err != nil || info.IsDir() {
				return "", fmt.Errorf("configured MLX python %q is not executable", configured)
			}
			return configured, nil
		}
		return lookPath(configured)
	}
	if cwd, err := os.Getwd(); err == nil {
		dir := cwd
		for range 8 {
			candidate := filepath.Join(dir, ".artifacts", "mlx-rerank-venv", "bin", "python")
			if info, err := os.Stat(candidate); err == nil && !info.IsDir() {
				return candidate, nil
			}
			parent := filepath.Dir(dir)
			if parent == dir {
				break
			}
			dir = parent
		}
	}
	bin, err := lookPath("python3")
	if err != nil {
		return "", errors.New("no python3 interpreter found for MLX rerank runtime; set MEMSTATION_RERANK_LOCAL_PYTHON")
	}
	return bin, nil
}

func defaultProbeMLX(pythonBin string) bool {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, pythonBin, "-c", "import mlx, mlx_lm, starlette, uvicorn")
	return cmd.Run() == nil
}
