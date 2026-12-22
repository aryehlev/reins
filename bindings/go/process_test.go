//go:build unix

package reins_test

// The runtime is killed in the middle of calls: every call, handler and subscription ends at once and says
// how it exited. Many runs at a time on one runtime.

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// pidWrapper is a runtime executable that records its process ID and then becomes the real
// runtime, so that a test can signal the process Connect started.
func pidWrapper(t *testing.T) (path, pidFile string) {
	t.Helper()
	dir := t.TempDir()
	path = filepath.Join(dir, "runtime.sh")
	pidFile = filepath.Join(dir, "pid")
	script := fmt.Sprintf("#!/bin/sh\necho $$ > %q\nexec %q \"$@\"\n", pidFile, runtimePath)
	if err := os.WriteFile(path, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return path, pidFile
}

func readPID(t *testing.T, pidFile string) int {
	t.Helper()
	data, err := os.ReadFile(pidFile)
	if err != nil {
		t.Fatal(err)
	}
	pid, err := strconv.Atoi(strings.TrimSpace(string(data)))
	if err != nil {
		t.Fatal(err)
	}
	return pid
}

// TestTheRuntimeDyingMidCall kills the runtime (SIGKILL), or stops it (SIGTERM), while host
// operations wait for replies, a subscription streams and a served controller is deciding:
// every waiting call returns promptly with an error, the controller's context is cancelled, the
// subscription ends with the cause, Close returns, and no goroutine is left behind.
func TestTheRuntimeDyingMidCall(t *testing.T) {
	needRuntime(t)
	for _, signal := range []syscall.Signal{syscall.SIGKILL, syscall.SIGTERM} {
		t.Run(signal.String(), func(t *testing.T) {
			before := goroutineBaseline()
			wrapper, pidFile := pidWrapper(t)
			deciding := make(chan struct{}, 1)
			decideEnded := make(chan error, 1)
			stall := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
				deciding <- struct{}{}
				<-ctx.Done()
				decideEnded <- ctx.Err()
				return reins.Decision{}, ctx.Err()
			})
			tr := newTracer(t)
			ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			client, err := reins.Connect(ctx, reins.Options{
				Runtime:     wrapper,
				Controllers: map[string]reins.Controller{"stall": stall},
				Trace:       tr.trace,
				Logf:        t.Logf,
				Stderr:      testWriter{t},
			})
			if err != nil {
				t.Fatal(err)
			}
			pid := readPID(t, pidFile)
			snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{Controller: reins.Hosted("stall")}})
			if err != nil {
				t.Fatal(err)
			}
			<-deciding
			sub, err := client.Subscribe(ctx, snapshot.Run, 0)
			if err != nil {
				t.Fatal(err)
			}
			type outcome struct {
				name string
				err  error
			}
			results := make(chan outcome, 8)
			calls := map[string]func() error{
				"Result": func() error { _, err := client.Result(ctx, snapshot.Run, reins.Wait(time.Minute)); return err },
				"Wait":   func() error { _, err := client.Wait(ctx, snapshot.Run); return err },
				"Events": func() error {
					_, _, err := client.Events(ctx, snapshot.Run, snapshot.Seq+100, reins.Wait(time.Minute))
					return err
				},
			}
			for name, call := range calls {
				name, call := name, call
				go func() { results <- outcome{name, call()} }()
			}
			var streamed []reins.Event
			streamDone := make(chan struct{})
			go func() {
				defer close(streamDone)
				for event := range sub.Events() {
					streamed = append(streamed, event)
				}
			}()
			// Let the requests reach the runtime, then end it.
			time.Sleep(300 * time.Millisecond)
			if err := syscall.Kill(pid, signal); err != nil {
				t.Fatal(err)
			}
			began := time.Now()
			for range calls {
				select {
				case got := <-results:
					var failure *reins.Error
					if got.err == nil || !(errors.Is(got.err, reins.ErrClosed) || errors.As(got.err, &failure)) {
						t.Errorf("%s when the runtime died: %v", got.name, got.err)
					}
				case <-time.After(10 * time.Second):
					t.Fatal("a call did not return after the runtime died")
				}
			}
			if elapsed := time.Since(began); elapsed > 5*time.Second {
				t.Errorf("the calls took %v to fail", elapsed)
			}
			select {
			case err := <-decideEnded:
				if !errors.Is(err, context.Canceled) {
					t.Errorf("the controller's context ended with %v", err)
				}
			case <-time.After(10 * time.Second):
				t.Fatal("the controller's context was not cancelled")
			}
			select {
			case <-streamDone:
			case <-time.After(10 * time.Second):
				t.Fatal("the subscription did not end")
			}
			if len(streamed) == 0 || streamed[0].Type != reins.EventRunStarted {
				t.Errorf("streamed %v", types(streamed))
			}
			select {
			case <-client.Done():
			case <-time.After(10 * time.Second):
				t.Fatal("the connection did not end")
			}
			if !errors.Is(client.Err(), reins.ErrClosed) {
				t.Errorf("Err: %v", client.Err())
			}
			if signal == syscall.SIGKILL {
				if !strings.Contains(client.Err().Error(), "killed") {
					t.Errorf("Err does not say how the runtime ended: %v", client.Err())
				}
				if !errors.Is(sub.Err(), reins.ErrClosed) || sub.Ended() {
					t.Errorf("the subscription ended with %v (ended %v)", sub.Err(), sub.Ended())
				}
			}
			if _, err := client.Start(ctx, reins.StartParams{}); !errors.Is(err, reins.ErrClosed) {
				t.Errorf("Start after the runtime died: %v", err)
			}
			closed := make(chan error, 1)
			go func() { closed <- client.Close() }()
			select {
			case err := <-closed:
				t.Logf("Close after the runtime ended: %v", err)
			case <-time.After(15 * time.Second):
				t.Fatal("Close did not return")
			}
			if err := sub.Close(); err != nil {
				t.Errorf("closing the ended subscription: %v", err)
			}
			tr.check()
			if after := goroutinesSettle(before, 5*time.Second); after > before {
				t.Fatalf("%d goroutines before, %d after:\n%s", before, after, goroutineDump())
			}
		})
	}
}

// TestARuntimeThatDiesAfterHello is a runtime that answers hello and exits with a diagnostic
// at its first request: the request fails at once with ErrClosed, and the error says how the
// process ended and what it wrote on standard error.
func TestARuntimeThatDiesAfterHello(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "dies.sh")
	script := `#!/bin/sh
read hello
printf '{"v":1,"id":"h1","result":{"protocol":1,"runtime":{"name":"dies","version":"0"},"capabilities":["model","tool","finish","fail"]}}\n'
read request
echo "the store is gone" >&2
exit 3
`
	if err := os.WriteFile(path, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	before := goroutineBaseline()
	client, err := reins.Connect(timeout(t), reins.Options{Runtime: path})
	if err != nil {
		t.Fatal(err)
	}
	began := time.Now()
	_, err = client.Result(timeout(t), "run_1", reins.Wait(time.Minute))
	if !errors.Is(err, reins.ErrClosed) || !strings.Contains(err.Error(), "exit status 3") ||
		!strings.Contains(err.Error(), "the store is gone") || time.Since(began) > 5*time.Second {
		t.Fatalf("a call to a runtime that died: %v after %v", err, time.Since(began))
	}
	if err := client.Close(); err == nil || !strings.Contains(err.Error(), "exit status 3") {
		t.Fatalf("Close: %v", err)
	}
	if after := goroutinesSettle(before, 5*time.Second); after > before {
		t.Fatalf("%d goroutines before, %d after:\n%s", before, after, goroutineDump())
	}
}

// TestAFailedWriteSaysHowTheRuntimeEnded is a runtime that closes its input before it exits, so
// that a write fails while its output is still open: the request that failed, and one made
// before the process has ended, both say how it ended and what it wrote on standard error. The
// failed write and the end of the output wait for the process together, so either may be named as
// the cause.
func TestAFailedWriteSaysHowTheRuntimeEnded(t *testing.T) {
	path := filepath.Join(t.TempDir(), "deaf.sh")
	script := `#!/bin/sh
read hello
exec 0<&-
printf '{"v":1,"id":"h1","result":{"protocol":1,"runtime":{"name":"deaf","version":"0"},"capabilities":["model","tool","finish","fail"]}}\n'
sleep 0.5
echo "the store is gone" >&2
exit 3
`
	if err := os.WriteFile(path, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	client, err := reins.Connect(timeout(t), reins.Options{Runtime: path})
	if err != nil {
		t.Fatal(err)
	}
	results := make(chan error, 2)
	call := func() {
		_, err := client.Result(timeout(t), "run_1", reins.Wait(time.Minute))
		results <- err
	}
	go call()
	time.Sleep(100 * time.Millisecond)
	go call()
	for range 2 {
		if err := <-results; !errors.Is(err, reins.ErrClosed) || !strings.Contains(err.Error(), "exit status 3") ||
			!strings.Contains(err.Error(), "the store is gone") {
			t.Errorf("a call to a runtime that closed its input: %v", err)
		}
	}
	if err := client.Close(); err == nil || !strings.Contains(err.Error(), "exit status 3") {
		t.Fatalf("Close: %v", err)
	}
}

// TestManyGoroutinesShareOneRuntime drives one connection from many goroutines at once: runs
// that call a served tool, subscriptions closed by the host while events flow, subscriptions
// the runtime ends, bounded reads and results, and finally Close while goroutines still wait on
// runs that wait for input. Run it with -race.
func TestManyGoroutinesShareOneRuntime(t *testing.T) {
	needRuntime(t)
	before := goroutineBaseline()
	echo := reins.NewTool(reins.ToolSpec{Name: "echo", Description: "Echoes.", InputSchema: map[string]any{"type": "object"}},
		func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			for i := 0; i < 3; i++ {
				progress(map[string]any{"step": i})
			}
			var args map[string]any
			if err := call.Decode(&args); err != nil {
				return reins.ToolResult{}, err
			}
			return reins.ToolResult{Value: args}, nil
		})
	controller := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		var input struct {
			N   int  `json:"n"`
			Ask bool `json:"ask"`
		}
		if err := call.DecodeInput(&input); err != nil {
			return reins.Decision{}, err
		}
		switch call.Event.Type {
		case reins.EventTypeStart:
			if input.Ask {
				return reins.Decision{Action: reins.AskInput("go on?", nil)}, nil
			}
			return reins.Decision{Action: reins.CallTool("echo", map[string]any{"n": input.N})}, nil
		default:
			return reins.Decision{Action: reins.Finish(call.Event.Value)}, nil
		}
	})
	tr := newTracer(t)
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	client, err := reins.Connect(ctx, reins.Options{
		Runtime:     runtimePath,
		Controllers: map[string]reins.Controller{"c": controller},
		Tools:       []reins.Tool{echo},
		Trace:       tr.trace,
		Logf:        t.Logf,
		Stderr:      testWriter{t},
	})
	if err != nil {
		t.Fatal(err)
	}
	config := reins.RunConfig{Controller: reins.Hosted("c"), Tools: []string{"echo"}, Policy: reins.StaticPolicy(reins.DecisionAllow)}

	var wg sync.WaitGroup
	errs := make(chan error, 256)
	for i := 0; i < 32; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			snapshot, err := client.Start(ctx, reins.StartParams{Task: reins.Task{Input: map[string]any{"n": i}}, Config: config})
			if err != nil {
				errs <- err
				return
			}
			sub, err := client.Subscribe(ctx, snapshot.Run, 0)
			if err != nil {
				errs <- err
				return
			}
			if i%2 == 0 {
				// The host ends the subscription early, from another goroutine, while events flow.
				go func() {
					<-sub.Events()
					if err := sub.Close(); err != nil {
						errs <- fmt.Errorf("closing a subscription: %w", err)
					}
				}()
				<-sub.Done()
			} else {
				var last reins.Event
				for event := range sub.Events() {
					last = event
				}
				if !sub.Ended() || sub.Err() != nil || last.Type != reins.EventRunCompleted {
					errs <- fmt.Errorf("run %s: the subscription ended with %v, last %s", snapshot.Run, sub.Err(), last.Type)
				}
			}
			result, err := client.Wait(ctx, snapshot.Run)
			if err != nil || result.Status != reins.StatusCompleted || string(result.Output) != fmt.Sprintf(`{"n":%d}`, i) {
				errs <- fmt.Errorf("run %s: %+v %v", snapshot.Run, result, err)
				return
			}
			events, _, err := client.Events(ctx, snapshot.Run, 0, reins.Limit(1000))
			if err != nil || len(events) == 0 || events[len(events)-1].Type != reins.EventRunCompleted {
				errs <- fmt.Errorf("run %s: events %v %v", snapshot.Run, types(events), err)
			}
		}(i)
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Error(err)
	}

	// Close while goroutines wait on runs that wait for input, and others keep calling.
	waiting := make(chan error, 16)
	for i := 0; i < 8; i++ {
		snapshot, err := client.Start(ctx, reins.StartParams{Task: reins.Task{Input: map[string]any{"ask": true}}, Config: config})
		if err != nil {
			t.Fatal(err)
		}
		go func() {
			_, _, err := client.Events(ctx, snapshot.Run, snapshot.Seq+50, reins.Wait(time.Minute))
			waiting <- err
		}()
		go func() {
			for {
				if _, err := client.Result(ctx, snapshot.Run); err != nil {
					waiting <- err
					return
				}
			}
		}()
	}
	time.Sleep(200 * time.Millisecond)
	if err := client.Close(); err != nil {
		t.Fatalf("Close: %v", err)
	}
	for i := 0; i < 16; i++ {
		select {
		case err := <-waiting:
			if !errors.Is(err, reins.ErrClosed) {
				t.Errorf("a call at Close: %v", err)
			}
		case <-time.After(10 * time.Second):
			t.Fatal("a call did not return after Close")
		}
	}
	tr.check()
	if after := goroutinesSettle(before, 5*time.Second); after > before {
		t.Fatalf("%d goroutines before, %d after:\n%s", before, after, goroutineDump())
	}
}
