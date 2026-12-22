package reins_test

// Every call with a context that is cancelled, expired, or cancelled in flight: nothing is sent, or the
// wait ends, late replies are dropped and no goroutine is left. Close while calls and handlers run.

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// hostCall is one host operation of the client, run with a context.
type hostCall struct {
	name string
	op   string
	call func(ctx context.Context, client *reins.Client) error
}

// hostCalls are every host operation of a Client, and the helpers built on them.
var hostCalls = []hostCall{
	{"Start", "start", func(ctx context.Context, c *reins.Client) error {
		_, err := c.Start(ctx, reins.StartParams{Config: reins.RunConfig{Controller: reins.Builtin("one-pass", nil)}})
		return err
	}},
	{"Events", "events", func(ctx context.Context, c *reins.Client) error {
		_, _, err := c.Events(ctx, "run_1", 0, reins.Wait(time.Minute))
		return err
	}},
	{"EventsPage", "events", func(ctx context.Context, c *reins.Client) error {
		_, err := c.EventsPage(ctx, "run_1", 3, reins.Limit(5))
		return err
	}},
	{"Subscribe", "subscribe", func(ctx context.Context, c *reins.Client) error {
		_, err := c.Subscribe(ctx, "run_1", 0)
		return err
	}},
	{"Unsubscribe", "unsubscribe", func(ctx context.Context, c *reins.Client) error {
		return c.Unsubscribe(ctx, "sub_1")
	}},
	{"Signal", "signal", func(ctx context.Context, c *reins.Client) error {
		_, err := c.Signal(ctx, "run_1", map[string]any{"note": "x"})
		return err
	}},
	{"Resolve", "resolve", func(ctx context.Context, c *reins.Client) error {
		_, err := c.Resolve(ctx, "run_1", "req_1", reins.Allow())
		return err
	}},
	{"Cancel", "cancel", func(ctx context.Context, c *reins.Client) error {
		_, err := c.Cancel(ctx, "run_1", reins.Reason("stop"))
		return err
	}},
	{"Resume", "resume", func(ctx context.Context, c *reins.Client) error {
		_, err := c.Resume(ctx, "run_1")
		return err
	}},
	{"Result", "result", func(ctx context.Context, c *reins.Client) error {
		_, err := c.Result(ctx, "run_1", reins.Wait(time.Minute))
		return err
	}},
	{"Artifact", "artifact", func(ctx context.Context, c *reins.Client) error {
		_, err := c.Artifact(ctx, "run_1", "art_1", reins.Offset(1), reins.Limit(10))
		return err
	}},
	{"ReadArtifact", "artifact", func(ctx context.Context, c *reins.Client) error {
		_, _, err := c.ReadArtifact(ctx, "run_1", "art_1")
		return err
	}},
	{"Wait", "result", func(ctx context.Context, c *reins.Client) error {
		_, err := c.Wait(ctx, "run_1")
		return err
	}},
}

// TestEveryCallHonoursItsContext runs every host operation against a runtime that never
// answers: a context that is already done sends nothing; a deadline and a cancellation each end
// the wait promptly with the context's error; the connection stays usable; late replies to the
// abandoned requests are discarded (an abandoned subscribe is unsubscribed); and once the client
// is closed no goroutine of the binding is left.
func TestEveryCallHonoursItsContext(t *testing.T) {
	before := goroutineBaseline()
	client, fake := attachWire(t, reins.Options{})

	for _, hc := range hostCalls {
		// Done before the call: nothing is sent.
		sent := len(fake.all())
		done, cancel := context.WithCancel(context.Background())
		cancel()
		if err := hc.call(done, client); !errors.Is(err, context.Canceled) {
			t.Fatalf("%s with a cancelled context: %v", hc.name, err)
		}
		expired, cancel := context.WithDeadline(context.Background(), time.Now().Add(-time.Second))
		if err := hc.call(expired, client); !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("%s with an expired deadline: %v", hc.name, err)
		}
		cancel()
		time.Sleep(20 * time.Millisecond)
		if now := len(fake.all()); now != sent {
			t.Fatalf("%s with a done context sent %v", hc.name, fake.all()[sent:])
		}

		// A deadline while the request is in flight.
		short, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
		began := time.Now()
		err := hc.call(short, client)
		cancel()
		if !errors.Is(err, context.DeadlineExceeded) || time.Since(began) > 3*time.Second {
			t.Fatalf("%s with a deadline: %v after %v", hc.name, err, time.Since(began))
		}
		request, _ := fake.await(sent, 5*time.Second, op(hc.op))
		if params, _ := request["params"].(map[string]any); params != nil {
			// A wait is shortened to fit the deadline, so that a reply could still arrive.
			if wait, ok := params["wait_ms"].(float64); ok && wait > 150 {
				t.Fatalf("%s asked to wait %v ms with a deadline of 150 ms", hc.name, wait)
			}
		}

		// A cancellation while the request is in flight.
		sent = len(fake.all())
		cancelled, cancel := context.WithCancel(context.Background())
		errs := make(chan error, 1)
		go func() { errs <- hc.call(cancelled, client) }()
		fake.await(sent, 5*time.Second, op(hc.op))
		cancel()
		select {
		case err := <-errs:
			if !errors.Is(err, context.Canceled) {
				t.Fatalf("%s cancelled in flight: %v", hc.name, err)
			}
		case <-time.After(3 * time.Second):
			t.Fatalf("%s did not return after its context was cancelled", hc.name)
		}
	}
	if err := client.Err(); err != nil {
		t.Fatalf("the connection ended: %v", err)
	}

	// Late replies to every abandoned request are discarded without harm; the reply to an
	// abandoned subscribe is followed by an unsubscribe of that subscription.
	lines := fake.all()
	subscribed := 0
	for index, request := range lines {
		id, _ := request["id"].(string)
		switch request["op"] {
		case "subscribe":
			subscribed++
			fake.send(map[string]any{"v": 1, "id": id, "result": map[string]any{"sub": fmt.Sprintf("sub_late_%d", index)}})
		case "unsubscribe":
			fake.send(map[string]any{"v": 1, "id": id, "result": map[string]any{}})
		default:
			fake.send(map[string]any{"v": 1, "id": id, "error": map[string]any{"code": "not_found", "message": "late"}})
		}
	}
	for index := 0; index < len(lines); index++ {
		if lines[index]["op"] != "subscribe" {
			continue
		}
		want := fmt.Sprintf("sub_late_%d", index)
		fake.await(len(lines), 5*time.Second, func(message map[string]any) bool {
			params, _ := message["params"].(map[string]any)
			return message["op"] == "unsubscribe" && params["sub"] == want
		})
	}
	if subscribed != 2 {
		t.Fatalf("%d subscribe requests, want 2", subscribed)
	}
	// The connection still works.
	go func() {
		request, _ := fake.await(0, 5*time.Second, func(message map[string]any) bool {
			params, _ := message["params"].(map[string]any)
			return message["op"] == "resume" && params["run"] == "run_alive"
		})
		fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{"run": "run_alive", "status": "running", "seq": 4}})
	}()
	if snapshot, err := client.Resume(timeout(t), "run_alive"); err != nil || snapshot.Seq != 4 {
		t.Fatalf("a request after the abandoned ones: %+v %v", snapshot, err)
	}
	if err := client.Err(); err != nil {
		t.Fatalf("the late replies ended the connection: %v", err)
	}

	if err := client.Close(); err != nil {
		t.Fatalf("Close: %v", err)
	}
	if after := goroutinesSettle(before, 5*time.Second); after > before {
		t.Fatalf("%d goroutines before, %d after Close:\n%s", before, after, goroutineDump())
	}
}

// TestCloseDuringInFlightCalls closes a client while every host operation waits for a reply
// and served handlers run (one ignores its context): each call returns at once with an error
// that wraps ErrClosed, Close returns within its shutdown timeout, later calls fail at once, and
// no goroutine of the binding is left once the stuck handler returns.
func TestCloseDuringInFlightCalls(t *testing.T) {
	before := goroutineBaseline()
	stuck := make(chan struct{})
	cooperative := make(chan error, 1)
	tool := reins.NewTool(reins.ToolSpec{Name: "slow", Description: "Waits.", InputSchema: map[string]any{"type": "object"}},
		func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			<-ctx.Done()
			cooperative <- ctx.Err()
			return reins.ToolResult{}, ctx.Err()
		})
	ignores := reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
		<-stuck // never looks at ctx
		return reins.ChatOutput{Text: "too late"}, nil
	})
	client, fake := attachWire(t, reins.Options{
		Tools:           []reins.Tool{tool},
		Models:          map[string]reins.Model{"stubborn": ignores},
		ShutdownTimeout: 500 * time.Millisecond,
	})
	fake.send(map[string]any{"v": 1, "op": "invoke", "id": "run_1/call_1", "run": "run_1", "capability": "tool:slow",
		"effect": "run_1/1", "args": map[string]any{}, "deadline_ms": 600000})
	fake.send(map[string]any{"v": 1, "op": "invoke", "id": "run_1/call_2", "run": "run_1", "capability": "model:stubborn",
		"effect": "run_1/2", "args": map[string]any{"messages": []any{}}, "deadline_ms": 600000})

	errs := make(chan error, len(hostCalls))
	for _, hc := range hostCalls {
		hc := hc
		go func() { errs <- fmt.Errorf("%s: %w", hc.name, hc.call(context.Background(), client)) }()
	}
	fake.await(0, 5*time.Second, func(map[string]any) bool { return len(fake.all()) >= len(hostCalls) })

	closed := make(chan error, 3)
	began := time.Now()
	for i := 0; i < 3; i++ { // Close from several goroutines at once.
		go func() { closed <- client.Close() }()
	}
	for i := 0; i < len(hostCalls); i++ {
		select {
		case err := <-errs:
			if !errors.Is(err, reins.ErrClosed) {
				t.Errorf("a call in flight at Close: %v", err)
			}
		case <-time.After(5 * time.Second):
			t.Fatal("a call in flight did not return after Close")
		}
	}
	for i := 0; i < 3; i++ {
		select {
		case err := <-closed:
			if err != nil {
				t.Errorf("Close: %v", err)
			}
		case <-time.After(5 * time.Second):
			close(stuck)
			t.Fatalf("Close did not return with a handler that ignores its context (%v)", time.Since(began))
		}
	}
	if elapsed := time.Since(began); elapsed > 3*time.Second {
		t.Errorf("Close took %v with a shutdown timeout of 500ms", elapsed)
	}
	select {
	case err := <-cooperative:
		if !errors.Is(err, context.Canceled) {
			t.Errorf("the cooperative handler's context ended with %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Error("the cooperative handler's context was not cancelled by Close")
	}
	for _, hc := range hostCalls {
		began := time.Now()
		if err := hc.call(context.Background(), client); !errors.Is(err, reins.ErrClosed) || time.Since(began) > time.Second {
			t.Errorf("%s after Close: %v", hc.name, err)
		}
	}
	if !errors.Is(client.Err(), reins.ErrClosed) {
		t.Errorf("Err after Close: %v", client.Err())
	}
	select {
	case <-client.Done():
	default:
		t.Error("Done is open after Close")
	}
	// The stuck handler finishes; its reply is not sent and nothing is left running.
	close(stuck)
	if after := goroutinesSettle(before, 5*time.Second); after > before {
		t.Fatalf("%d goroutines before, %d after Close:\n%s", before, after, goroutineDump())
	}
}

// TestCallsRacingClose starts and closes many clients while goroutines issue calls on them:
// every call returns (a reply, ErrClosed or its context's error) and nothing is left running.
func TestCallsRacingClose(t *testing.T) {
	before := goroutineBaseline()
	for round := 0; round < 20; round++ {
		// The fake never closes its output: Close closes the pipes itself after the timeout.
		client, fake := attachWire(t, reins.Options{ShutdownTimeout: 100 * time.Millisecond})
		var wg sync.WaitGroup
		for i := 0; i < 16; i++ {
			wg.Add(1)
			go func(i int) {
				defer wg.Done()
				hc := hostCalls[i%len(hostCalls)]
				ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
				defer cancel()
				err := hc.call(ctx, client)
				if err == nil || !(errors.Is(err, reins.ErrClosed) || reins.IsCode(err, reins.CodeNotFound)) {
					t.Errorf("round %d: %s: %v", round, hc.name, err)
				}
			}(i)
		}
		// Answer some requests while others are still being sent.
		go func() {
			for _, request := range fake.all() {
				fake.send(map[string]any{"v": 1, "id": request["id"], "error": map[string]any{"code": "not_found", "message": "no"}})
			}
		}()
		time.Sleep(time.Duration(round%5) * time.Millisecond)
		if err := client.Close(); err != nil {
			t.Fatalf("round %d: Close: %v", round, err)
		}
		wg.Wait()
	}
	if after := goroutinesSettle(before, 5*time.Second); after > before {
		t.Fatalf("%d goroutines before, %d after:\n%s", before, after, goroutineDump())
	}
}
