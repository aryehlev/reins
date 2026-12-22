package reins_test

// A fake runtime, connected with Attach, that sends what a correct one never does: other versions, unknown
// operations and events, broken messages, and replies to nothing.

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// fakeRuntime plays the runtime's side of a connection, line by line, so that tests can send
// what a correct runtime never sends.
type fakeRuntime struct {
	t      *testing.T
	lines  chan map[string]any
	writer *io.PipeWriter
	mu     sync.Mutex
	logs   []string
}

// attachFake connects a client to a fake runtime that answers hello with every capability
// but children.
func attachFake(t *testing.T, opts reins.Options) (*reins.Client, *fakeRuntime) {
	t.Helper()
	hostReader, hostWriter := io.Pipe()
	runtimeReader, runtimeWriter := io.Pipe()
	fake := &fakeRuntime{t: t, lines: make(chan map[string]any, 64), writer: runtimeWriter}
	go func() {
		defer close(fake.lines)
		scanner := bufio.NewScanner(hostReader)
		scanner.Buffer(make([]byte, 1<<20), 1<<24)
		for scanner.Scan() {
			var message map[string]any
			if err := json.Unmarshal(scanner.Bytes(), &message); err != nil {
				t.Errorf("the host sent a line that is not JSON: %q", scanner.Text())
				continue
			}
			fake.lines <- message
		}
	}()
	go func() {
		hello := <-fake.lines
		fake.send(map[string]any{"v": 1, "id": hello["id"], "result": map[string]any{
			"protocol":     1,
			"runtime":      map[string]any{"name": "fake", "version": "0"},
			"capabilities": []string{"model", "tool", "finish", "fail", "input", "checkpoint", "signal", "emit", "verify", "workspaces", "budget"},
		}})
	}()
	opts.Logf = func(format string, args ...any) {
		fake.mu.Lock()
		defer fake.mu.Unlock()
		fake.logs = append(fake.logs, strings.SplitN(sprintf(format, args...), "\n", 2)[0])
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	client, err := reins.Attach(ctx, runtimeReader, hostWriter, opts)
	if err != nil {
		t.Fatalf("Attach: %v", err)
	}
	t.Cleanup(func() {
		runtimeWriter.Close()
		client.Close()
	})
	return client, fake
}

func (f *fakeRuntime) send(message any) {
	data, err := json.Marshal(message)
	if err != nil {
		f.t.Fatal(err)
	}
	f.sendLine(string(data))
}

func (f *fakeRuntime) sendLine(line string) {
	if _, err := io.WriteString(f.writer, line+"\n"); err != nil {
		f.t.Errorf("writing to the host: %v", err)
	}
}

// next is the next line the host sent.
func (f *fakeRuntime) next() map[string]any {
	f.t.Helper()
	select {
	case message, open := <-f.lines:
		if !open {
			f.t.Fatal("the host closed the connection")
		}
		return message
	case <-time.After(10 * time.Second):
		f.t.Fatal("the host sent nothing")
	}
	return nil
}

func (f *fakeRuntime) logged() []string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]string(nil), f.logs...)
}

func sprintf(format string, args ...any) string {
	return strings.TrimSpace(fmt.Sprintf(format, args...))
}

func errorCode(message map[string]any) string {
	failure, _ := message["error"].(map[string]any)
	code, _ := failure["code"].(string)
	return code
}

func TestHostSideValidationOfRuntimeRequests(t *testing.T) {
	var decided sync.WaitGroup
	decided.Add(1)
	controller := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		defer decided.Done()
		return reins.Decision{State: map[string]any{"seen": call.Event.Type}, Action: reins.Finish(nil)}, nil
	})
	client, fake := attachFake(t, reins.Options{Controllers: map[string]reins.Controller{"only": controller}})
	if client.Hello().Runtime.Name != "fake" || client.HasCapability(reins.CapChildren) {
		t.Fatalf("hello %+v", client.Hello())
	}

	// A request of another protocol version.
	fake.send(map[string]any{"v": 2, "id": "r1", "op": "decide", "run": "run_1", "event": map[string]any{"type": "start"}, "state": map[string]any{}})
	if reply := fake.next(); reply["id"] != "r1" || errorCode(reply) != "unsupported_version" {
		t.Fatalf("v 2: %v", reply)
	}
	// An op a host does not answer.
	fake.send(map[string]any{"v": 1, "id": "r2", "op": "start"})
	if reply := fake.next(); errorCode(reply) != "unsupported_op" || reply["error"].(map[string]any)["data"].(map[string]any)["op"] != "start" {
		t.Fatalf("an unknown op: %v", reply)
	}
	// A decide request that does not match the schema: invalid_message with the path.
	fake.send(map[string]any{"v": 1, "id": "r3", "op": "decide", "run": "run_1", "event": map[string]any{"type": "nonsense"}, "state": map[string]any{}})
	reply := fake.next()
	if errorCode(reply) != "invalid_message" || reply["error"].(map[string]any)["data"].(map[string]any)["path"] == "" {
		t.Fatalf("an invalid decide: %v", reply)
	}
	// An invoke of a capability this host does not serve.
	fake.send(map[string]any{"v": 1, "id": "run_1/call_1", "op": "invoke", "run": "run_1", "capability": "tool:nothing",
		"effect": "run_1/0", "args": map[string]any{}, "deadline_ms": 1000})
	if reply := fake.next(); errorCode(reply) != "unsupported_capability" {
		t.Fatalf("an unknown capability: %v", reply)
	}
	// A cancel of an unknown request and a reply nobody asked for are ignored.
	fake.send(map[string]any{"v": 1, "op": "cancel", "id": "nothing"})
	fake.send(map[string]any{"v": 1, "id": "h999", "result": map[string]any{}})
	// A decide request in the form without op, which the host answers.
	fake.send(map[string]any{"v": 1, "id": "run_1/0", "run": "run_1", "event": map[string]any{"type": "start"}, "state": map[string]any{}, "input": nil})
	decided.Wait()
	reply = fake.next()
	if reply["id"] != "run_1/0" || reply["action"].(map[string]any)["type"] != "finish" ||
		reply["state"].(map[string]any)["seen"] != "start" {
		t.Fatalf("the decide reply: %v", reply)
	}
	if logs := fake.logged(); len(logs) == 0 || !strings.Contains(strings.Join(logs, "\n"), "h999") {
		t.Fatalf("the unknown reply was not logged: %v", logs)
	}
	if client.Err() != nil {
		t.Fatalf("the connection failed: %v", client.Err())
	}

	// A line that is not JSON is a connection fault: requests fail with ErrClosed.
	fake.sendLine("{not json")
	select {
	case <-client.Done():
	case <-time.After(10 * time.Second):
		t.Fatal("the connection survived a malformed line")
	}
	if !errors.Is(client.Err(), reins.ErrClosed) || !reins.IsCode(client.Err(), reins.CodeInvalidMessage) {
		t.Fatalf("Err: %v", client.Err())
	}
	if _, err := client.Start(context.Background(), reins.StartParams{}); !errors.Is(err, reins.ErrClosed) {
		t.Fatalf("a request after the fault: %v", err)
	}
}

func TestUnknownEventTypesAreKept(t *testing.T) {
	client, fake := attachFake(t, reins.Options{})
	ctx := timeout(t)
	go func() {
		request := fake.next()
		if request["op"] != "subscribe" {
			t.Errorf("expected subscribe, got %v", request)
			return
		}
		fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{"sub": "sub_1"}})
		fake.send(map[string]any{"v": 1, "op": "event", "sub": "sub_1", "event": map[string]any{
			"type": "x_vendor.thing", "run": "run_1", "seq": 1, "ts": "2026-01-01T00:00:00Z", "x_detail": map[string]any{"n": 1},
		}})
		fake.send(map[string]any{"v": 1, "op": "event", "sub": "sub_1", "event": map[string]any{
			"type": "run.started", "run": "run_1", "seq": 2, "ts": "2026-01-01T00:00:00Z", "controller": "c",
		}})
		fake.send(map[string]any{"v": 1, "op": "end", "sub": "sub_1"})
	}()
	sub, err := client.Subscribe(ctx, "run_1", 0)
	if err != nil {
		t.Fatal(err)
	}
	var events []reins.Event
	for event := range sub.Events() {
		events = append(events, event)
	}
	if len(events) != 2 || !sub.Ended() {
		t.Fatalf("events %v, ended %v", types(events), sub.Ended())
	}
	if events[0].Known() || events[0].Type != "x_vendor.thing" || events[0].Seq != 1 {
		t.Fatalf("the unknown event: %+v", events[0])
	}
	typed, err := events[0].Decode()
	if err != nil {
		t.Fatal(err)
	}
	unknown, ok := typed.(*reins.UnknownEvent)
	if !ok || string(unknown.Members["x_detail"]) != `{"n":1}` || unknown.Run != "run_1" {
		t.Fatalf("decoded %#v", typed)
	}
	// The raw event is kept and written back unchanged.
	data, err := json.Marshal(events[0])
	if err != nil || !strings.Contains(string(data), `"x_detail":{"n":1}`) {
		t.Fatalf("re-encoded %s %v", data, err)
	}
	if started, err := events[1].Decode(); err != nil || started.(*reins.RunStarted).Controller != "c" {
		t.Fatalf("run.started %#v %v", started, err)
	}
}

func TestDeltasStopWhenTheRequestIsCancelled(t *testing.T) {
	release := make(chan struct{})
	model := reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
		delta(map[string]any{"text": "a"})
		<-ctx.Done()
		delta(map[string]any{"text": "after cancel"})
		close(release)
		return reins.ChatOutput{Text: "late"}, nil
	})
	client, fake := attachFake(t, reins.Options{Models: map[string]reins.Model{"m": model}})
	_ = client
	fake.send(map[string]any{"v": 1, "id": "run_1/call_1", "op": "invoke", "run": "run_1", "capability": "model:m",
		"effect": "run_1/0", "args": map[string]any{"messages": []any{}}, "deadline_ms": 60000, "options": map[string]any{"role": "coder"}})
	if delta := fake.next(); delta["id"] != "run_1/call_1" || delta["delta"].(map[string]any)["text"] != "a" {
		t.Fatalf("the first delta: %v", delta)
	}
	fake.send(map[string]any{"v": 1, "op": "cancel", "id": "run_1/call_1"})
	<-release
	// Nothing more is written for the cancelled request: the next line is the answer to a new
	// request.
	fake.send(map[string]any{"v": 1, "id": "r9", "op": "bogus"})
	if next := fake.next(); next["id"] != "r9" {
		t.Fatalf("a line after cancel: %v", next)
	}
}

// A hello reply that chooses a protocol version outside the offered range fails Attach with
// unsupported_version, and the failed handshake returns at once instead of waiting the shutdown
// timeout for a peer that does not end its output.
func TestAHelloReplyOutsideTheOfferedVersionsIsRefused(t *testing.T) {
	hostReader, hostWriter := io.Pipe()
	runtimeReader, runtimeWriter := io.Pipe()
	t.Cleanup(func() {
		runtimeWriter.Close()
		hostReader.Close()
	})
	go func() {
		scanner := bufio.NewScanner(hostReader)
		if !scanner.Scan() {
			return
		}
		var hello map[string]any
		if err := json.Unmarshal(scanner.Bytes(), &hello); err != nil {
			t.Errorf("hello: %v", err)
			return
		}
		reply, _ := json.Marshal(map[string]any{"v": 1, "id": hello["id"], "result": map[string]any{
			"protocol":     2,
			"runtime":      map[string]any{"name": "fake", "version": "0"},
			"capabilities": []string{"model", "tool", "finish", "fail"},
		}})
		_, _ = runtimeWriter.Write(append(reply, '\n'))
		// Keep reading and never end the output, as a peer that does not notice the refusal.
		for scanner.Scan() {
		}
	}()
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	started := time.Now()
	client, err := reins.Attach(ctx, runtimeReader, hostWriter, reins.Options{ShutdownTimeout: 20 * time.Second, Logf: t.Logf})
	elapsed := time.Since(started)
	if err == nil {
		client.Close()
		t.Fatal("Attach accepted protocol version 2")
	}
	var refused *reins.Error
	if !errors.As(err, &refused) || refused.Code != reins.CodeUnsupportedVersion {
		t.Fatalf("Attach: %v, want unsupported_version", err)
	}
	if got := fmt.Sprint(refused.Data["received"], refused.Data["supported"]); got != "2 map[max:1 min:1]" {
		t.Fatalf("error data %v", refused.Data)
	}
	if elapsed > 5*time.Second {
		t.Fatalf("the failed handshake took %v; it must not wait the shutdown timeout", elapsed)
	}
}

// nastyError is an error whose Error method panics.
type nastyError struct{}

func (*nastyError) Error() string { panic("no string") }

// derefError is an error whose Error method dereferences its receiver: a typed nil pointer of it
// panics.
type derefError struct{ text string }

func (e *derefError) Error() string { return e.text }

// asPanics is an error whose As method panics.
type asPanics struct{}

func (asPanics) Error() string   { return "as panics" }
func (asPanics) As(any) bool     { panic("as") }
func (asPanics) Unwrap() []error { return nil }

// marshalPanics is a value whose MarshalJSON panics.
type marshalPanics struct{}

func (marshalPanics) MarshalJSON() ([]byte, error) { panic("marshal") }

// A handler error whose Error, As or MarshalJSON method panics is answered with one error reply,
// described by its type, and the connection carries on: the process does not crash (the
// Python and TypeScript bindings do the same for a thrown value without a string form).
func TestAnErrorWhoseErrorMethodPanicsIsAnswered(t *testing.T) {
	failing := func(name string, err error) reins.Tool {
		return reins.NewTool(reins.ToolSpec{Name: name}, func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{}, err
		})
	}
	var typedNil *derefError
	tools := []reins.Tool{
		failing("nasty", &nastyError{}),
		failing("typed-nil", typedNil),
		failing("as-panics", asPanics{}),
		failing("wrapped", fmt.Errorf("wrapped: %w", &nastyError{})),
		reins.NewTool(reins.ToolSpec{Name: "fine"}, func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{Value: "ok"}, nil
		}),
	}
	emits := reins.ControllerFunc(func(context.Context, reins.DecideCall) (reins.Decision, error) {
		return reins.Decision{Action: reins.Finish(nil), Emit: []reins.EmitItem{{Name: "x", Data: marshalPanics{}}}}, nil
	})
	client, fake := attachFake(t, reins.Options{Tools: tools, Controllers: map[string]reins.Controller{"emits": emits}})
	expect := map[string][2]string{
		"nasty":     {"tool_failed", "an error of type *reins_test.nastyError whose Error method panicked"},
		"typed-nil": {"tool_failed", "an error of type *reins_test.derefError whose Error method panicked"},
		"as-panics": {"tool_failed", "as panics"},
		// fmt.Errorf formats its text at once, and fmt recovers the panic itself.
		"wrapped": {"tool_failed", "wrapped: %!v(PANIC=Error method: no string)"},
	}
	for name := range expect {
		fake.send(map[string]any{"v": 1, "id": name, "op": "invoke", "run": "run_1", "capability": "tool:" + name,
			"effect": "run_1/0", "args": map[string]any{}, "deadline_ms": 10000})
	}
	fake.send(map[string]any{"v": 1, "id": "decide", "op": "decide", "run": "run_1", "controller": "emits",
		"event": map[string]any{"type": "start"}, "state": map[string]any{}, "input": nil})
	seen := map[string]map[string]any{}
	for len(seen) < len(expect)+1 {
		reply := fake.next()
		id, _ := reply["id"].(string)
		if _, again := seen[id]; again {
			t.Fatalf("a second reply to %s: %v", id, reply)
		}
		seen[id] = reply
	}
	for name, want := range expect {
		failure, _ := seen[name]["error"].(map[string]any)
		if failure["code"] != want[0] || !strings.Contains(fmt.Sprint(failure["message"]), want[1]) {
			t.Errorf("%s: %v, want %s %q", name, seen[name], want[0], want[1])
		}
	}
	if code := errorCode(seen["decide"]); code != "internal" {
		t.Errorf("a decision whose custom event cannot be encoded: %v", seen["decide"])
	}
	// The connection carries on.
	fake.send(map[string]any{"v": 1, "id": "after", "op": "invoke", "run": "run_1", "capability": "tool:fine",
		"effect": "run_1/1", "args": map[string]any{}, "deadline_ms": 10000})
	if reply := fake.next(); reply["id"] != "after" || reply["value"] != "ok" {
		t.Fatalf("after the panics: %v", reply)
	}
	if client.Err() != nil {
		t.Fatalf("the connection failed: %v", client.Err())
	}
}

// A deadline_ms beyond what a time.Duration holds (the protocol allows up to 2^53-1) is not an
// overflow into the past: the handler runs.
func TestDeadlinesBeyondADurationAreKept(t *testing.T) {
	waits := reins.NewTool(reins.ToolSpec{Name: "waits"}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
		select {
		case <-ctx.Done():
			return reins.ToolResult{}, ctx.Err()
		case <-time.After(100 * time.Millisecond):
		}
		if time.Until(call.Deadline) < 24*time.Hour {
			return reins.ToolResult{}, fmt.Errorf("the deadline is %v", call.Deadline)
		}
		return reins.ToolResult{Value: "ok"}, nil
	})
	_, fake := attachFake(t, reins.Options{Tools: []reins.Tool{waits}})
	deadlines := map[string]int64{"d31": 1 << 31, "d44": 1 << 44, "max": 1<<53 - 1}
	for id, ms := range deadlines {
		fake.send(map[string]any{"v": 1, "id": id, "op": "invoke", "run": "run_1", "capability": "tool:waits",
			"effect": "run_1/" + id, "args": map[string]any{}, "deadline_ms": ms})
	}
	for range deadlines {
		if reply := fake.next(); reply["value"] != "ok" {
			t.Errorf("a far deadline: %v", reply)
		}
	}
}
