package worker_test

// The programs of internal/testworkers under the real runtime: a tool, a script and a remote worker, which
// ends with status 0 when it is told to stop.

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/httpruntime"
)

// The tests in this file run the Go test workers (internal/testworkers) under a real runtime:
// REINS_RUNTIME, or the workspace's target/debug/reins-runtime. Without one they skip, saying
// why.

var (
	buildOnce   sync.Once
	gobin       string
	gobinFailed error
)

// TestMain removes the test workers built for the tests.
func TestMain(m *testing.M) {
	code := m.Run()
	if gobin != "" {
		_ = os.RemoveAll(gobin)
	}
	os.Exit(code)
}

// runtimeBinary is the reins-runtime the tests use.
func runtimeBinary(t *testing.T) string {
	t.Helper()
	if path := os.Getenv(reins.RuntimeEnv); path != "" {
		if _, err := os.Stat(path); err != nil {
			t.Fatalf("%s=%s: %v", reins.RuntimeEnv, path, err)
		}
		return path
	}
	name := "reins-runtime"
	if runtime.GOOS == "windows" {
		name += ".exe"
	}
	path, err := filepath.Abs(filepath.Join("..", "..", "..", "target", "debug", name))
	if err == nil {
		if _, err = os.Stat(path); err == nil {
			return path
		}
	}
	t.Skipf("no runtime: %s is not set and %s does not exist (cargo build -p reins-runtime)", reins.RuntimeEnv, path)
	return ""
}

// testWorker is the path of a Go test worker (controller, texttool or remote), built once.
func testWorker(t *testing.T, name string) string {
	t.Helper()
	buildOnce.Do(func() {
		goTool, err := exec.LookPath("go")
		if err != nil {
			gobinFailed = fmt.Errorf("no go on PATH to build the test workers: %w", err)
			return
		}
		dir, err := os.MkdirTemp("", "reins-go-workers-")
		if err != nil {
			gobinFailed = err
			return
		}
		gobin = dir
		build := exec.Command(goTool, "build", "-o", dir+string(filepath.Separator), "./internal/testworkers/...")
		if output, err := build.CombinedOutput(); err != nil {
			gobinFailed = fmt.Errorf("building the test workers: %v\n%s", err, output)
		}
	})
	if gobinFailed != nil {
		t.Fatal(gobinFailed)
	}
	if runtime.GOOS == "windows" {
		name += ".exe"
	}
	return filepath.Join(gobin, name)
}

func deadline(t *testing.T) context.Context {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
	t.Cleanup(cancel)
	return ctx
}

func connectPipes(t *testing.T, opts reins.Options) *reins.Client {
	t.Helper()
	opts.Runtime = runtimeBinary(t)
	opts.Logf = t.Logf
	client, err := reins.Connect(deadline(t), opts)
	if err != nil {
		t.Fatalf("Connect: %v", err)
	}
	t.Cleanup(func() { _ = client.Close() })
	return client
}

// countWords is a host controller that counts the words of a text with text.words and
// finishes with its value.
func countWords(text string) reins.Controller {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		counted, err := ctx.Tool("text.words", map[string]any{"text": text})
		if err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(counted.Value)
	})
}

func finishedWith(t *testing.T, client *reins.Client, run string, want map[string]any) reins.RunResult {
	t.Helper()
	result, err := client.Wait(deadline(t), run)
	if err != nil || result.Status != reins.StatusCompleted {
		t.Fatalf("the run: %+v, %v", result, err)
	}
	var output map[string]any
	if err := result.DecodeOutput(&output); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(output, want) {
		t.Fatalf("output %v, want %v", output, want)
	}
	return result
}

func hasWordsEvidence(result reins.RunResult, summary string) bool {
	for _, evidence := range result.Evidence {
		if evidence.Name == "words" && evidence.Passed && evidence.Summary == summary {
			return true
		}
	}
	return false
}

// TestGoToolWorkerServesARun: the runtime starts the Go tool worker texttool from
// config.workers, says hello, and the run's tool call reaches its text.words.
func TestGoToolWorkerServesARun(t *testing.T) {
	texttool := testWorker(t, "texttool")
	client := connectPipes(t, reins.Options{
		Controllers:  map[string]reins.Controller{"count": countWords("one two three")},
		Capabilities: reins.ScriptCapabilities,
	})
	snapshot, err := client.Start(deadline(t), reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Hosted("count"),
		Tools:      []string{"text.words"},
		Workers:    map[string]reins.Worker{"gotool": {Command: []string{texttool}}},
		Policy:     reins.StaticPolicy(reins.DecisionAllow),
	}})
	if err != nil {
		t.Fatal(err)
	}
	result := finishedWith(t, client, snapshot.Run, map[string]any{"words": 3.0, "served_by": "go"})
	if !hasWordsEvidence(result, "3 words") {
		t.Fatalf("the evidence %+v", result.Evidence)
	}
}

// TestGoControllerWorkerDrivesARun: the run's controller is go-words, a reins.Script served
// by the Go controller worker; its tools are the built-in workspace.read, text.upper served by
// the Go host and text.words served by the Go tool worker.
func TestGoControllerWorkerDrivesARun(t *testing.T) {
	controller, texttool := testWorker(t, "controller"), testWorker(t, "texttool")
	upper := reins.NewTool(reins.ToolSpec{Name: "text.upper", Description: "Upper-cases a text.", Idempotent: true},
		func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			var args struct {
				Text string `json:"text"`
			}
			if err := call.Decode(&args); err != nil {
				return reins.ToolResult{}, err
			}
			return reins.ToolResult{Value: map[string]any{"text": strings.ToUpper(args.Text), "served_by": "go-host"}}, nil
		})
	client := connectPipes(t, reins.Options{Tools: []reins.Tool{upper}})
	source := t.TempDir()
	if err := os.WriteFile(filepath.Join(source, "notes.txt"), []byte("remember the milk\nand the bread\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	ctx := deadline(t)
	snapshot, err := client.Start(ctx, reins.StartParams{
		Task: reins.Task{Input: json.RawMessage(`{"path":"notes.txt"}`), Workspace: reins.Disposable(source, reins.EffectFSRead)},
		Config: reins.RunConfig{
			Controller: reins.FromWorker("go-words", "goc"),
			Tools:      []string{"workspace.read", "text.upper", "text.words"},
			Workers: map[string]reins.Worker{
				"goc":    {Command: []string{controller}},
				"gotool": {Command: []string{texttool}},
			},
			Policy: reins.StaticPolicy(reins.DecisionAllow),
			Grants: []string{reins.EffectFSRead},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	result := finishedWith(t, client, snapshot.Run, map[string]any{
		"path": "notes.txt", "upper": "REMEMBER THE MILK\nAND THE BREAD\n", "words": 6.0,
		"served_by": []any{"go-host", "go"},
	})
	if !hasWordsEvidence(result, "6 words") {
		t.Fatalf("the evidence %+v", result.Evidence)
	}
	events, _, err := client.Events(ctx, snapshot.Run, 0, reins.Limit(1000))
	if err != nil {
		t.Fatal(err)
	}
	var custom []string
	for _, event := range events {
		if event.Type == "custom" {
			custom = append(custom, string(event.Raw))
		}
	}
	if len(custom) != 1 || !strings.Contains(custom[0], `"name":"x_go.counted"`) || !strings.Contains(custom[0], `"data":{"path":"notes.txt","words":6}`) {
		t.Fatalf("custom events %v", custom)
	}
}

// TestGoRemoteWorkerOverHTTP: the Go remote worker reads its endpoint, token file and name from
// the environment (the token file wins over a REINS_TOKEN that is also set), announces itself,
// prints ready, serves the run's tool call over leases, and exits with status 0 on SIGTERM.
func TestGoRemoteWorkerOverHTTP(t *testing.T) {
	remote := testWorker(t, "remote")
	dir := t.TempDir()
	server, err := httpruntime.Start(httpruntime.Options{
		Runtime: runtimeBinary(t),
		Dir:     dir,
		Principals: []httpruntime.Principal{
			{Name: "host", Host: true, Workers: []string{"go-text-host"}},
			{Name: "workers", Workers: []string{"go-text"}},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(server.Close)

	worker := exec.Command(remote)
	worker.Env = append(os.Environ(),
		"REINS_URL="+server.Endpoint,
		"REINS_TOKEN_FILE="+filepath.Join(dir, "workers.token"),
		"REINS_TOKEN="+httpruntime.NewToken(), // not the worker's: the file wins
		"REINS_WORKER=go-text",
	)
	stdout, err := worker.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	var stderr strings.Builder
	worker.Stderr = &stderr
	if err := worker.Start(); err != nil {
		t.Fatal(err)
	}
	done := make(chan struct{})
	var waited error
	ready := make(chan string, 1)
	go func() {
		lines := bufio.NewScanner(stdout)
		if lines.Scan() {
			ready <- lines.Text()
		}
		close(ready)
		for lines.Scan() {
		}
		waited = worker.Wait()
		close(done)
	}()
	t.Cleanup(func() {
		select {
		case <-done:
		default:
			_ = worker.Process.Kill()
			<-done
		}
	})
	select {
	case line := <-ready:
		if line != "ready" {
			t.Fatalf("the worker printed %q (stderr: %s)", line, stderr.String())
		}
	case <-time.After(30 * time.Second):
		t.Fatalf("the worker was not ready (stderr: %s)", stderr.String())
	}

	ctx := deadline(t)
	client, err := reins.ConnectHTTP(ctx, server.Endpoint, server.Tokens["host"], reins.HTTPOptions{
		Controllers: map[string]reins.Controller{"count": countWords("hello remote go world")},
		Worker:      "go-text-host",
		Logf:        t.Logf,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Hosted("count"),
		Tools:      []string{"text.words"},
		Workers:    map[string]reins.Worker{"go-text": reins.RemoteWorker()},
		Policy:     reins.StaticPolicy(reins.DecisionAllow),
	}})
	if err != nil {
		t.Fatal(err)
	}
	result := finishedWith(t, client, snapshot.Run, map[string]any{"words": 4.0, "served_by": "go"})
	if !hasWordsEvidence(result, "4 words") {
		t.Fatalf("the evidence %+v", result.Evidence)
	}
	if runtime.GOOS == "windows" {
		return
	}
	if err := worker.Process.Signal(syscall.SIGTERM); err != nil {
		t.Fatal(err)
	}
	select {
	case <-done:
		if waited != nil {
			t.Fatalf("the worker exited with %v after SIGTERM (stderr: %s)", waited, stderr.String())
		}
	case <-time.After(20 * time.Second):
		t.Fatalf("the worker did not exit after SIGTERM (stderr: %s)", stderr.String())
	}
}

// TestGoRemoteWorkerStopsOnInterrupt: the remote worker also stops cleanly, with status 0, on
// os.Interrupt. On Windows the Go runtime delivers the console's Ctrl-C and Ctrl-Break events as
// os.Interrupt, so this is the console branch of ServeHTTP's stop, run here with SIGINT; a real
// Ctrl-Break is sent by bindings/python/tests/test_stop_signals.py.
func TestGoRemoteWorkerStopsOnInterrupt(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("os.Process.Signal cannot send os.Interrupt on Windows")
	}
	remote := testWorker(t, "remote")
	dir := t.TempDir()
	server, err := httpruntime.Start(httpruntime.Options{
		Runtime:    runtimeBinary(t),
		Dir:        dir,
		Principals: []httpruntime.Principal{{Name: "workers", Workers: []string{"go-text"}}},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(server.Close)

	worker := exec.Command(remote)
	worker.Env = append(os.Environ(),
		"REINS_URL="+server.Endpoint,
		"REINS_TOKEN_FILE="+filepath.Join(dir, "workers.token"),
		"REINS_WORKER=go-text",
	)
	stdout, err := worker.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	var stderr strings.Builder
	worker.Stderr = &stderr
	if err := worker.Start(); err != nil {
		t.Fatal(err)
	}
	done := make(chan struct{})
	var waited error
	ready := make(chan string, 1)
	go func() {
		lines := bufio.NewScanner(stdout)
		if lines.Scan() {
			ready <- lines.Text()
		}
		close(ready)
		for lines.Scan() {
		}
		waited = worker.Wait()
		close(done)
	}()
	t.Cleanup(func() {
		select {
		case <-done:
		default:
			_ = worker.Process.Kill()
			<-done
		}
	})
	select {
	case line := <-ready:
		if line != "ready" {
			t.Fatalf("the worker printed %q (stderr: %s)", line, stderr.String())
		}
	case <-time.After(30 * time.Second):
		t.Fatalf("the worker was not ready (stderr: %s)", stderr.String())
	}
	if err := worker.Process.Signal(os.Interrupt); err != nil {
		t.Fatal(err)
	}
	select {
	case <-done:
		if waited != nil {
			t.Fatalf("the worker exited with %v after os.Interrupt (stderr: %s)", waited, stderr.String())
		}
	case <-time.After(20 * time.Second):
		t.Fatalf("the worker did not exit after os.Interrupt (stderr: %s)", stderr.String())
	}
}
