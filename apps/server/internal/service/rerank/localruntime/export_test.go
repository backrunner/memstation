package localruntime

import (
	"context"
	"log/slog"
	"os/exec"
)

// NewManagerForTest constructs a Manager with injectable platform and command
// hooks for deterministic lifecycle tests.
func NewManagerForTest(
	cfg Config,
	logger *slog.Logger,
	goos, goarch string,
	lookPath func(string) (string, error),
	probeMLX func(string) bool,
	buildCommand func(ctx context.Context, resolved ResolvedRuntime, port int, scriptPath string) *exec.Cmd,
) *Manager {
	m := NewManager(cfg, logger)
	m.goos = goos
	m.goarch = goarch
	m.lookPath = lookPath
	m.probeMLX = probeMLX
	m.buildCommand = buildCommand
	return m
}

// KillProcessForTest abruptly terminates the managed child process to verify
// supervisor crash recovery in tests.
func (m *Manager) KillProcessForTest() {
	m.mu.RLock()
	cmd := m.cmd
	m.mu.RUnlock()
	killProcessGroup(cmd)
}
