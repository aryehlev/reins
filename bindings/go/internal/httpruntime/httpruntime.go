// Package httpruntime starts a reins-runtime that serves its HTTP endpoint, for the tests of the
// binding and the conformance runner. Tokens are random test strings written to files in the
// test's directory; they never appear in arguments, settings values or output.
package httpruntime

import (
	"bytes"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"syscall"
	"time"
)

// Principal is one principal of the endpoint.
type Principal struct {
	Name           string
	Host           bool
	Workers        []string
	ActForOthers   bool
	ProcessWorkers bool
	// Runs is the principal's run scope (protocol section 11.2, revision 1.4): "" leaves the
	// setting out (every run), "own" limits the principal to the runs it started.
	Runs string
}

// Options configure the runtime.
type Options struct {
	// Runtime is the reins-runtime binary.
	Runtime string
	// Dir holds the settings, the token files and the address file.
	Dir        string
	Principals []Principal
	// HTTP are further members of the settings' http object (lease_ms, heartbeat_ms, ...).
	HTTP map[string]any
	// Settings are further top-level settings.
	Settings map[string]any
	// Args are further arguments (--store sqlite:PATH, --lease-ms N, ...).
	Args []string
	// Env is the runtime's environment; nil means the test process's.
	Env []string
}

// Server is a running runtime.
type Server struct {
	opts     Options
	Endpoint string
	// Tokens are the tokens by principal name.
	Tokens map[string]string
	addr   string
	// goos is the system whose stop plan Stop follows (stopPlan): runtime.GOOS, another one
	// only in tests.
	goos string

	mu     sync.Mutex
	cmd    *exec.Cmd
	exited chan struct{}
	err    error
	stderr bytes.Buffer
	// input is the runtime's standard input when the stop plan closes it.
	input io.WriteCloser
}

// NewToken returns a random token of 56 hexadecimal characters with a fixed prefix that marks
// it as a test value.
func NewToken() string {
	random := make([]byte, 28)
	if _, err := rand.Read(random); err != nil {
		panic(err)
	}
	return "test-token-" + hex.EncodeToString(random)
}

// Start writes the settings and the token files and starts the runtime on a free loopback port.
func Start(opts Options) (*Server, error) {
	return start(opts, runtime.GOOS)
}

// start is Start with the stop plan of the system goos.
func start(opts Options, goos string) (*Server, error) {
	server := &Server{opts: opts, Tokens: map[string]string{}, goos: goos}
	principals := map[string]any{}
	for _, principal := range opts.Principals {
		token := NewToken()
		server.Tokens[principal.Name] = token
		file := filepath.Join(opts.Dir, principal.Name+".token")
		if err := os.WriteFile(file, []byte(token+"\n"), 0o600); err != nil {
			return nil, err
		}
		entry := map[string]any{"tokens": []any{map[string]any{"file": file}}}
		if principal.Host {
			entry["host"] = true
		}
		if len(principal.Workers) > 0 {
			entry["workers"] = principal.Workers
		}
		if principal.ActForOthers {
			entry["act_for_others"] = true
		}
		if principal.ProcessWorkers {
			entry["process_workers"] = true
		}
		if principal.Runs != "" {
			entry["runs"] = principal.Runs
		}
		principals[principal.Name] = entry
	}
	httpSettings := map[string]any{"principals": principals}
	for name, value := range opts.HTTP {
		httpSettings[name] = value
	}
	settings := map[string]any{"http": httpSettings}
	for name, value := range opts.Settings {
		settings[name] = value
	}
	encoded, err := json.MarshalIndent(settings, "", "  ")
	if err != nil {
		return nil, err
	}
	if err := os.WriteFile(filepath.Join(opts.Dir, "settings.json"), encoded, 0o600); err != nil {
		return nil, err
	}
	if err := server.launch("127.0.0.1:0"); err != nil {
		return nil, err
	}
	return server, nil
}

func (s *Server) addressFile() string { return filepath.Join(s.opts.Dir, "address") }

// launch starts the process and waits for its address file.
func (s *Server) launch(listen string) error {
	_ = os.Remove(s.addressFile())
	args := append([]string{
		"--settings", filepath.Join(s.opts.Dir, "settings.json"),
		"--http", listen, "--http-address-file", s.addressFile(),
	}, s.opts.Args...)
	var input io.WriteCloser
	if stopPlan(s.goos) == stopCloseInput {
		// The runtime also serves the pipe, and stops at the end of its input (stop.go).
		args = append(args, "--stdio")
	}
	cmd := exec.Command(s.opts.Runtime, args...)
	cmd.Env = s.opts.Env
	if stopPlan(s.goos) == stopCloseInput {
		var err error
		if input, err = cmd.StdinPipe(); err != nil {
			return err
		}
	}
	s.mu.Lock()
	s.stderr.Reset()
	cmd.Stderr = &lockedWriter{mu: &s.mu, buffer: &s.stderr}
	s.mu.Unlock()
	if err := cmd.Start(); err != nil {
		return err
	}
	exited := make(chan struct{})
	s.mu.Lock()
	s.cmd, s.exited, s.err, s.input = cmd, exited, nil, input
	s.mu.Unlock()
	go func() {
		err := cmd.Wait()
		s.mu.Lock()
		s.err = err
		s.mu.Unlock()
		close(exited)
	}()
	deadline := time.Now().Add(30 * time.Second)
	for {
		data, err := os.ReadFile(s.addressFile())
		if err == nil && strings.HasSuffix(string(data), "\n") {
			s.addr = strings.TrimSpace(string(data))
			s.Endpoint = "http://" + s.addr
			return nil
		}
		select {
		case <-exited:
			return fmt.Errorf("the runtime exited before it listened: %v\n%s", s.exitErr(), s.Stderr())
		case <-time.After(20 * time.Millisecond):
		}
		if time.Now().After(deadline) {
			_ = cmd.Process.Kill()
			<-exited
			return fmt.Errorf("the runtime did not write its address within 30s\n%s", s.Stderr())
		}
	}
}

type lockedWriter struct {
	mu     *sync.Mutex
	buffer *bytes.Buffer
}

func (w *lockedWriter) Write(data []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.buffer.Write(data)
}

func (s *Server) exitErr() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.err
}

// Stderr is what the runtime wrote to its standard error.
func (s *Server) Stderr() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.stderr.String()
}

// Kill kills the runtime (SIGKILL; TerminateProcess on Windows), as a crash would.
func (s *Server) Kill() {
	s.mu.Lock()
	cmd, exited := s.cmd, s.exited
	s.mu.Unlock()
	if cmd == nil {
		return
	}
	_ = cmd.Process.Kill()
	<-exited
}

// stopGrace is how long Stop waits for the runtime to exit after asking it to stop.
const stopGrace = 10 * time.Second

// Stop asks the runtime to stop (SIGTERM; on Windows the end of its input, see stopPlan) and
// returns an error unless it exited with status 0 within stopGrace (it is killed then). When the
// request cannot be made and the runtime is still running a second later, it is killed at once
// and Stop says why.
func (s *Server) Stop() error {
	s.mu.Lock()
	cmd, exited, input := s.cmd, s.exited, s.input
	s.mu.Unlock()
	if cmd == nil {
		return nil
	}
	select {
	case <-exited:
		return s.exitErr()
	default:
	}
	method := stopPlan(s.goos)
	actions := stopActions{
		sigterm:    func() error { return cmd.Process.Signal(syscall.SIGTERM) },
		closeInput: func() error { return input.Close() },
	}
	if err := actions.request(s.goos); err != nil {
		// The process may have exited just now, which is not an error.
		select {
		case <-exited:
		case <-time.After(time.Second):
			_ = cmd.Process.Kill()
			<-exited
			return fmt.Errorf("the runtime could not be asked to stop with %s (%v) and was killed", method, err)
		}
	}
	select {
	case <-exited:
	case <-time.After(stopGrace):
		_ = cmd.Process.Kill()
		<-exited
		return fmt.Errorf("the runtime did not exit within %s of %s", stopGrace, method)
	}
	if err := s.exitErr(); err != nil {
		return fmt.Errorf("the runtime exited with %v\n%s", err, s.Stderr())
	}
	return nil
}

// Restart starts the runtime again on the same address, settings and arguments, plus args.
func (s *Server) Restart(args ...string) error {
	s.Kill()
	saved := s.opts.Args
	s.opts.Args = append(append([]string(nil), saved...), args...)
	defer func() { s.opts.Args = saved }()
	var err error
	for attempt := 0; attempt < 50; attempt++ {
		if err = s.launch(s.addr); err == nil {
			return nil
		}
		time.Sleep(100 * time.Millisecond)
	}
	return err
}

// Close stops the runtime if it still runs.
func (s *Server) Close() {
	s.mu.Lock()
	cmd, exited := s.cmd, s.exited
	s.mu.Unlock()
	if cmd == nil {
		return
	}
	select {
	case <-exited:
		return
	default:
	}
	if s.Stop() != nil {
		s.Kill()
	}
}
