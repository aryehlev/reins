// Command bench measures the warm decision latency of a controller served by the Go binding: over
// pipes (the runtime started by reins.Connect) and over HTTP (reins.ConnectHTTP, the controller
// served as a remote worker through leases). Every decision is a checkpoint, so each step is one
// decide round trip and one store commit. It writes raw samples as JSON; bench/summarize.py
// computes the statistics. See docs/benchmarks.md.
//
//	go run . --runtime ../../target/release/reins-runtime --out go.json
package main

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// stamper is a controller that stamps every decide call and checkpoints until the task's step
// count is reached.
type stamper struct {
	mu     sync.Mutex
	stamps []time.Time
}

func (s *stamper) reset() {
	s.mu.Lock()
	s.stamps = s.stamps[:0]
	s.mu.Unlock()
}

func (s *stamper) intervals() []float64 {
	s.mu.Lock()
	defer s.mu.Unlock()
	samples := make([]float64, 0, len(s.stamps))
	for i := 1; i < len(s.stamps); i++ {
		samples = append(samples, float64(s.stamps[i].Sub(s.stamps[i-1]).Nanoseconds())/1000)
	}
	return samples
}

func (s *stamper) controller() reins.Controller {
	return reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		now := time.Now()
		s.mu.Lock()
		s.stamps = append(s.stamps, now)
		s.mu.Unlock()
		var state struct {
			N int `json:"n"`
		}
		var input struct {
			Steps int `json:"steps"`
		}
		if len(call.State) > 0 {
			if err := json.Unmarshal(call.State, &state); err != nil {
				return reins.Decision{}, err
			}
		}
		if err := json.Unmarshal(call.Input, &input); err != nil {
			return reins.Decision{}, err
		}
		if state.N < input.Steps {
			return reins.Decision{State: map[string]any{"n": state.N + 1}, Action: reins.Checkpoint("")}, nil
		}
		return reins.Decision{State: map[string]any{"n": state.N}, Action: reins.Finish(map[string]any{"steps": state.N})}, nil
	})
}

// measure plays one warm-up run and `runs` measured runs of `steps` checkpoints each.
func measure(ctx context.Context, client *reins.Client, s *stamper, prefix string, steps, runs int) ([][]float64, error) {
	var measured [][]float64
	for index := 0; index <= runs; index++ {
		s.reset()
		run := fmt.Sprintf("%s-%d", prefix, index)
		_, err := client.Start(ctx, reins.StartParams{
			Run:  run,
			Task: reins.Task{Input: map[string]any{"steps": steps}},
			Config: reins.RunConfig{
				Controller: reins.Hosted("bench"),
				Budget:     &reins.Budget{MaxSteps: int64(steps + 10)},
				Deadlines:  &reins.Deadlines{DecideMS: 600000},
			},
		})
		if err != nil {
			return nil, fmt.Errorf("start %s: %w", run, err)
		}
		result, err := client.Wait(ctx, run)
		if err != nil {
			return nil, fmt.Errorf("wait %s: %w", run, err)
		}
		if result.Status != reins.StatusCompleted || result.Usage.Steps != int64(steps+1) {
			return nil, fmt.Errorf("the run %s ended %s after %d steps", run, result.Status, result.Usage.Steps)
		}
		if index > 0 {
			measured = append(measured, s.intervals())
		}
	}
	return measured, nil
}

func series(transport string, runs [][]float64) map[string]any {
	span := "decide call to the next decide call of one run, in the served controller (checkpoint actions)"
	if transport == "http" {
		span += "; the controller is served as a remote worker through leases"
	}
	return map[string]any{
		"name":      "decide_latency/go/" + transport,
		"metric":    "decide_latency",
		"language":  "go",
		"transport": transport,
		"store":     "memory",
		"span":      span,
		"unit":      "us",
		"warmup":    1,
		"runs":      runs,
	}
}

func overPipes(ctx context.Context, runtime string, steps, runs int) (map[string]any, error) {
	s := &stamper{}
	client, err := reins.Connect(ctx, reins.Options{
		Runtime:     runtime,
		Args:        []string{"--store", "memory"},
		Stderr:      os.Stderr,
		Controllers: map[string]reins.Controller{"bench": s.controller()},
	})
	if err != nil {
		return nil, fmt.Errorf("connect: %w", err)
	}
	measured, err := measure(ctx, client, s, "pipes", steps, runs)
	if closeErr := client.Close(); err == nil && closeErr != nil {
		err = fmt.Errorf("close: %w", closeErr)
	}
	if err != nil {
		return nil, err
	}
	return series("pipes", measured), nil
}

// httpRuntime is a runtime serving its HTTP endpoint on a free loopback port, with one principal
// whose token is random and written to a file only (never to an argument or the output).
type httpRuntime struct {
	cmd      *exec.Cmd
	endpoint string
	token    string
}

func startHTTPRuntime(runtime, dir string) (*httpRuntime, error) {
	random := make([]byte, 28)
	if _, err := rand.Read(random); err != nil {
		return nil, err
	}
	token := "bench-token-" + hex.EncodeToString(random)
	tokenFile := filepath.Join(dir, "bench.token")
	if err := os.WriteFile(tokenFile, []byte(token+"\n"), 0o600); err != nil {
		return nil, err
	}
	settings, err := json.Marshal(map[string]any{
		"store": "memory",
		"http": map[string]any{
			"principals": map[string]any{
				"bench": map[string]any{
					"tokens":  []any{map[string]any{"file": tokenFile}},
					"host":    true,
					"workers": []string{"bench"},
				},
			},
		},
	})
	if err != nil {
		return nil, err
	}
	settingsFile := filepath.Join(dir, "settings.json")
	if err := os.WriteFile(settingsFile, settings, 0o600); err != nil {
		return nil, err
	}
	addressFile := filepath.Join(dir, "address")
	cmd := exec.Command(runtime, "--settings", settingsFile, "--http", "127.0.0.1:0", "--http-address-file", addressFile)
	cmd.Stderr = os.Stderr
	// The runtime does not read standard input, so nothing else ends it with this process.
	dieWithParent(cmd)
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	deadline := time.Now().Add(20 * time.Second)
	for {
		address, err := os.ReadFile(addressFile)
		if err == nil && strings.HasSuffix(string(address), "\n") {
			return &httpRuntime{cmd: cmd, endpoint: "http://" + strings.TrimSpace(string(address)), token: token}, nil
		}
		if time.Now().After(deadline) {
			_ = cmd.Process.Kill()
			_ = cmd.Wait()
			return nil, errors.New("the HTTP runtime did not write its address within 20 s")
		}
		time.Sleep(10 * time.Millisecond)
	}
}

// stop sends SIGTERM and waits for the runtime to exit (status 0), killing it after 15 s.
func (r *httpRuntime) stop() error {
	if err := r.cmd.Process.Signal(syscall.SIGTERM); err != nil {
		return err
	}
	done := make(chan error, 1)
	go func() { done <- r.cmd.Wait() }()
	select {
	case err := <-done:
		return err
	case <-time.After(15 * time.Second):
		_ = r.cmd.Process.Kill()
		<-done
		return errors.New("the HTTP runtime did not exit within 15 s of SIGTERM and was killed")
	}
}

func overHTTP(ctx context.Context, runtime string, steps, runs int) (map[string]any, error) {
	dir, err := os.MkdirTemp("", "reins-bench-go-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(dir)
	server, err := startHTTPRuntime(runtime, dir)
	if err != nil {
		return nil, err
	}
	s := &stamper{}
	client, err := reins.ConnectHTTP(ctx, server.endpoint, server.token, reins.HTTPOptions{
		Controllers: map[string]reins.Controller{"bench": s.controller()},
		Worker:      "bench",
	})
	if err != nil {
		_ = server.stop()
		return nil, fmt.Errorf("connect over HTTP: %w", err)
	}
	measured, err := measure(ctx, client, s, "http", steps, runs)
	if closeErr := client.Close(); err == nil && closeErr != nil {
		err = fmt.Errorf("close: %w", closeErr)
	}
	if stopErr := server.stop(); err == nil && stopErr != nil {
		err = fmt.Errorf("stop the HTTP runtime: %w", stopErr)
	}
	if err != nil {
		return nil, err
	}
	return series("http", measured), nil
}

func main() {
	runtime := flag.String("runtime", "", "the reins-runtime binary")
	out := flag.String("out", "", "where the JSON goes (default: standard output)")
	steps := flag.Int("steps", 200, "decisions per run")
	runs := flag.Int("runs", 5, "measured runs, after one warm-up run")
	flag.Parse()
	if *runtime == "" {
		fmt.Fprintln(os.Stderr, "bench/go: --runtime is required")
		os.Exit(2)
	}
	// SIGTERM, SIGINT or SIGHUP cancel the measurement: the clients close and the HTTP runtime this
	// process started is stopped before it exits (see also dieWithParent).
	signalled, stopSignals := signal.NotifyContext(context.Background(), syscall.SIGTERM, syscall.SIGINT, syscall.SIGHUP)
	defer stopSignals()
	ctx, cancel := context.WithTimeout(signalled, 5*time.Minute)
	defer cancel()
	started := time.Now()
	var all []map[string]any
	for _, measureOne := range []func(context.Context, string, int, int) (map[string]any, error){overPipes, overHTTP} {
		one, err := measureOne(ctx, *runtime, *steps, *runs)
		if err != nil {
			fmt.Fprintln(os.Stderr, "bench/go:", err)
			os.Exit(1)
		}
		all = append(all, one)
	}
	result := map[string]any{
		"bench":    "bench/go",
		"format":   1,
		"language": "go",
		"counts":   map[string]any{"decide_steps": *steps, "decide_runs": *runs},
		"series":   all,
		"wall_ms":  time.Since(started).Milliseconds(),
	}
	text, err := json.MarshalIndent(result, "", "  ")
	if err != nil {
		fmt.Fprintln(os.Stderr, "bench/go:", err)
		os.Exit(1)
	}
	text = append(text, '\n')
	if *out == "" {
		os.Stdout.Write(text)
		return
	}
	if err := os.WriteFile(*out, text, 0o644); err != nil {
		fmt.Fprintln(os.Stderr, "bench/go:", err)
		os.Exit(1)
	}
}
