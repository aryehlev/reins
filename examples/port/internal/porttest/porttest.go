// Package porttest finds what the tests of examples/port need: the example's directory, the
// reins-runtime executable and the programs the parity worker runs. The example needs Go,
// Cargo with rustc, and python3; a test that needs a missing one fails and says which.
package porttest

import (
	"bytes"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// Module is the module path of the example.
const Module = "github.com/aryehlev/reins/examples/port"

// Programs are the absolute paths of the programs the parity worker runs.
type Programs struct {
	Python, Go, Cargo string
}

var (
	dirOnce sync.Once
	dir     string
	dirErr  error

	runtimeOnce sync.Once
	runtimePath string
	runtimeErr  error
)

// Dir is the examples/port directory: the nearest directory, from the working directory up,
// whose go.mod declares the example's module.
func Dir(t testing.TB) string {
	t.Helper()
	dirOnce.Do(func() { dir, dirErr = findDir() })
	if dirErr != nil {
		t.Fatal(dirErr)
	}
	return dir
}

func findDir() (string, error) {
	at, err := os.Getwd()
	if err != nil {
		return "", err
	}
	for {
		content, err := os.ReadFile(filepath.Join(at, "go.mod"))
		if err == nil && bytes.HasPrefix(content, []byte("module "+Module+"\n")) {
			return at, nil
		}
		parent := filepath.Dir(at)
		if parent == at {
			return "", fmt.Errorf("porttest: no directory above the working directory has the go.mod of %s", Module)
		}
		at = parent
	}
}

// Need returns the programs the parity worker runs, and fails the test with a message that
// names the first one missing.
func Need(t testing.TB) Programs {
	t.Helper()
	var found Programs
	for _, program := range []struct {
		name, why string
		into      *string
	}{
		{"python3", "it runs the parity worker (parity/parity_worker.py)", &found.Python},
		{"go", "the parity worker builds the Go command with it", &found.Go},
		{"cargo", "the parity worker builds the Rust crate with it", &found.Cargo},
		{"rustc", "cargo compiles the Rust crate with it", nil},
	} {
		path, err := exec.LookPath(program.name)
		if err == nil {
			path, err = filepath.Abs(path)
		}
		if err != nil {
			t.Fatalf("examples/port needs %s on PATH: %s (%v)", program.name, program.why, err)
		}
		if program.into != nil {
			*program.into = path
		}
	}
	return found
}

// Runtime is the reins-runtime executable: the one REINS_RUNTIME names, or else the
// repository's, built with cargo (target/debug/reins-runtime). The build runs once per test
// binary; a test fails when there is no runtime, with the reason.
func Runtime(t testing.TB) string {
	t.Helper()
	example := Dir(t)
	runtimeOnce.Do(func() { runtimePath, runtimeErr = locateRuntime(example) })
	if runtimeErr != nil {
		t.Fatal(runtimeErr)
	}
	return runtimePath
}

func locateRuntime(example string) (string, error) {
	if path := os.Getenv(reins.RuntimeEnv); path != "" {
		if _, err := os.Stat(path); err != nil {
			return "", fmt.Errorf("porttest: %s=%s: %w", reins.RuntimeEnv, path, err)
		}
		return filepath.Abs(path)
	}
	root := filepath.Dir(filepath.Dir(example))
	if _, err := os.Stat(filepath.Join(root, "runtime", "Cargo.toml")); err != nil {
		return "", fmt.Errorf("porttest: the Reins workspace is not at %s and %s is not set: set it to a reins-runtime executable", root, reins.RuntimeEnv)
	}
	cargo, err := exec.LookPath("cargo")
	if err != nil {
		return "", fmt.Errorf("porttest: examples/port needs cargo on PATH to build reins-runtime (or %s set to one): %w", reins.RuntimeEnv, err)
	}
	var output bytes.Buffer
	build := exec.Command(cargo, "build", "--quiet", "-p", "reins-runtime", "--bin", "reins-runtime")
	build.Dir = root
	build.Stdout = &output
	build.Stderr = &output
	if err := build.Run(); err != nil {
		return "", fmt.Errorf("porttest: cargo build -p reins-runtime failed: %v\n%s", err, strings.TrimSpace(output.String()))
	}
	return filepath.Join(root, "target", "debug", runtimeName()), nil
}

// Log is a goroutine-safe buffer for the diagnostics of runtimes and child processes; Attach
// prints it when the test fails.
type Log struct {
	mu      sync.Mutex
	buffer  bytes.Buffer
	written chan struct{} // closed by the next Write; nil while nobody waits
}

// Write appends to the log.
func (l *Log) Write(p []byte) (int, error) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.written != nil {
		close(l.written)
		l.written = nil
	}
	return l.buffer.Write(p)
}

// Wait reports whether the log contains text, waiting for it at most within. A child process's
// standard error and standard output are separate pipes, copied by separate goroutines: a line
// the process wrote to standard error before a reply on standard output can reach the log after
// the test has read the reply, so a test checks such a line with Wait, not String.
func (l *Log) Wait(text string, within time.Duration) bool {
	timer := time.NewTimer(within)
	defer timer.Stop()
	for {
		l.mu.Lock()
		if strings.Contains(l.buffer.String(), text) {
			l.mu.Unlock()
			return true
		}
		if l.written == nil {
			l.written = make(chan struct{})
		}
		written := l.written
		l.mu.Unlock()
		select {
		case <-written:
		case <-timer.C:
			return strings.Contains(l.String(), text)
		}
	}
}

// String is the log so far.
func (l *Log) String() string {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.buffer.String()
}

// Attach logs the buffer at the end of a failed test. Register it before the cleanups that
// stop the processes writing to it: cleanups run last first.
func (l *Log) Attach(t testing.TB, what string) {
	t.Cleanup(func() {
		if t.Failed() {
			t.Logf("%s:\n%s", what, l.String())
		}
	})
}

// runtimeName is the file name of the runtime's binary on this system.
func runtimeName() string {
	if runtime.GOOS == "windows" {
		return "reins-runtime.exe"
	}
	return "reins-runtime"
}
