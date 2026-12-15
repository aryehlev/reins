package reins

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strings"
	"sync"
)

// RuntimeEnv is the environment variable that names the reins-runtime executable when
// Options.Runtime is empty.
const RuntimeEnv = "REINS_RUNTIME"

// FindRuntime returns the reins-runtime executable to start: path when it is not empty, else
// the value of REINS_RUNTIME, else "reins-runtime" looked up in PATH.
func FindRuntime(path string) (string, error) {
	if path == "" {
		path = os.Getenv(RuntimeEnv)
	}
	if path == "" {
		found, err := exec.LookPath("reins-runtime")
		if err != nil {
			return "", fmt.Errorf("reins: no runtime: Options.Runtime and %s are empty and reins-runtime is not in PATH: %w",
				RuntimeEnv, err)
		}
		return found, nil
	}
	if strings.ContainsRune(path, os.PathSeparator) {
		info, err := os.Stat(path)
		if err != nil {
			return "", fmt.Errorf("reins: the runtime %s: %w", path, err)
		}
		if info.IsDir() {
			return "", fmt.Errorf("reins: the runtime %s is a directory", path)
		}
		return path, nil
	}
	found, err := exec.LookPath(path)
	if err != nil {
		return "", fmt.Errorf("reins: the runtime %s: %w", path, err)
	}
	return found, nil
}

// Connect starts a reins-runtime process (Options.Runtime, Args, Env, Dir), connects to it
// over its standard input and output, and sends hello. ctx bounds the start and the handshake
// only; the process lives until Close or Kill.
func Connect(ctx context.Context, opts Options) (*Client, error) {
	path, err := FindRuntime(opts.Runtime)
	if err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	cmd := exec.Command(path, opts.Args...)
	cmd.Env = opts.Env
	cmd.Dir = opts.Dir
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, fmt.Errorf("reins: %w", err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, fmt.Errorf("reins: %w", err)
	}
	tail := &tailBuffer{limit: 8 << 10}
	if opts.Stderr != nil {
		cmd.Stderr = io.MultiWriter(tail, opts.Stderr)
	} else {
		cmd.Stderr = tail
	}
	if err := cmd.Start(); err != nil {
		return nil, fmt.Errorf("reins: starting the runtime %s: %w", path, err)
	}
	proc := &process{cmd: cmd, tail: tail, exited: make(chan struct{})}
	return attach(ctx, stdout, stdin, opts, proc)
}

// process is a runtime started by Connect.
type process struct {
	cmd      *exec.Cmd
	tail     *tailBuffer
	exited   chan struct{}
	exitErr  error
	killOnce sync.Once
}

// wait reaps the process once its output has been read to the end.
func (p *process) wait(readerDone <-chan struct{}) {
	<-readerDone
	p.exitErr = p.cmd.Wait()
	close(p.exited)
}

func (p *process) kill() {
	p.killOnce.Do(func() {
		_ = p.cmd.Process.Kill()
	})
}

// describedError is an error that already says how the runtime process ended.
type describedError struct{ err error }

func (e *describedError) Error() string { return e.err.Error() }
func (e *describedError) Unwrap() error { return e.err }

// describe adds how the process ended to cause, once: a cause that already says it (the
// reader's, which a failed handshake wraps) is returned as it is.
func (p *process) describe(cause error) error {
	select {
	case <-p.exited:
	default:
		return cause
	}
	var described *describedError
	if errors.As(cause, &described) {
		return cause
	}
	if p.exitErr == nil {
		return &describedError{fmt.Errorf("%w (the runtime exited)", cause)}
	}
	var exit *exec.ExitError
	if errors.As(p.exitErr, &exit) {
		return &describedError{fmt.Errorf("%w (the runtime exited with %v%s)", cause, exit, p.stderrNote())}
	}
	return &describedError{fmt.Errorf("%w (%v%s)", cause, p.exitErr, p.stderrNote())}
}

// stderrNote is the end of the runtime's diagnostics, for an error message.
func (p *process) stderrNote() string {
	text := strings.TrimSpace(p.tail.String())
	if text == "" {
		return ""
	}
	return "; its last diagnostics: " + text
}

// tailBuffer keeps the last bytes written to it.
type tailBuffer struct {
	mu    sync.Mutex
	limit int
	data  []byte
}

func (t *tailBuffer) Write(p []byte) (int, error) {
	t.mu.Lock()
	defer t.mu.Unlock()
	t.data = append(t.data, p...)
	if len(t.data) > t.limit {
		t.data = append([]byte(nil), t.data[len(t.data)-t.limit:]...)
	}
	return len(p), nil
}

func (t *tailBuffer) String() string {
	t.mu.Lock()
	defer t.mu.Unlock()
	return string(t.data)
}
