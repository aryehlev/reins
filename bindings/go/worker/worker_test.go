package worker_test

// worker.Serve on pipes: the handshake and what depends on it, requests, cancelling, deadlines, broken
// input, and how it stops.

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/worker"
)

// pipeWorker is a worker served on pipes, seen from the runtime's side.
type pipeWorker struct {
	t     *testing.T
	in    *io.PipeWriter
	lines chan map[string]any
	done  chan error
	logs  *logBuffer
}

// logBuffer collects a worker's diagnostics.
type logBuffer struct {
	mu    sync.Mutex
	lines []string
}

func (l *logBuffer) logf(format string, args ...any) {
	l.mu.Lock()
	defer l.mu.Unlock()
	l.lines = append(l.lines, fmt.Sprintf(format, args...))
}

func (l *logBuffer) text() string {
	l.mu.Lock()
	defer l.mu.Unlock()
	return strings.Join(l.lines, "\n")
}

// serve starts worker.Serve with opts on pipes; the test ends it by closing its input.
func serve(t *testing.T, ctx context.Context, opts worker.Options) *pipeWorker {
	t.Helper()
	inReader, inWriter := io.Pipe()
	outReader, outWriter := io.Pipe()
	logs := &logBuffer{}
	opts.Input, opts.Output, opts.Logf = inReader, outWriter, logs.logf
	w := &pipeWorker{t: t, in: inWriter, lines: make(chan map[string]any, 64), done: make(chan error, 1), logs: logs}
	go func() {
		w.done <- worker.Serve(ctx, opts)
		_ = outWriter.Close()
	}()
	go func() {
		defer close(w.lines)
		scanner := bufio.NewScanner(outReader)
		scanner.Buffer(make([]byte, 64<<10), 32<<20)
		for scanner.Scan() {
			decoder := json.NewDecoder(bytes.NewReader(scanner.Bytes()))
			decoder.UseNumber()
			var message map[string]any
			if err := decoder.Decode(&message); err != nil {
				message = map[string]any{"unreadable": scanner.Text()}
			}
			w.lines <- message
		}
		_, _ = io.Copy(io.Discard, outReader)
	}()
	t.Cleanup(func() {
		_ = inWriter.Close()
		select {
		case <-w.done:
		case <-time.After(10 * time.Second):
		}
	})
	return w
}

func (w *pipeWorker) send(message map[string]any) {
	w.t.Helper()
	line, err := json.Marshal(message)
	if err != nil {
		w.t.Fatal(err)
	}
	w.sendLine(string(line))
}

func (w *pipeWorker) sendLine(line string) {
	w.t.Helper()
	if _, err := io.WriteString(w.in, line+"\n"); err != nil {
		w.t.Fatalf("writing to the worker: %v", err)
	}
}

// next is the worker's next line.
func (w *pipeWorker) next() map[string]any {
	w.t.Helper()
	select {
	case message, ok := <-w.lines:
		if !ok {
			w.t.Fatalf("the worker ended its output (logs: %s)", w.logs.text())
		}
		return message
	case <-time.After(10 * time.Second):
		w.t.Fatalf("the worker did not answer (logs: %s)", w.logs.text())
		return nil
	}
}

// end closes the worker's input and returns what Serve returned and how long that took.
func (w *pipeWorker) end() (error, time.Duration) {
	w.t.Helper()
	began := time.Now()
	_ = w.in.Close()
	select {
	case err := <-w.done:
		w.done <- err
		return err, time.Since(began)
	case <-time.After(10 * time.Second):
		w.t.Fatal("Serve did not return after the end of its input")
		return nil, 0
	}
}

func hello(id string, low, high int) map[string]any {
	return map[string]any{"v": 1, "op": "hello", "id": id, "protocol": map[string]any{"min": low, "max": high},
		"runtime": map[string]any{"name": "reins-runtime", "version": "0.0.0"}, "capabilities": []any{}}
}

func object(t *testing.T, value any, what string) map[string]any {
	t.Helper()
	got, ok := value.(map[string]any)
	if !ok {
		t.Fatalf("%s is not an object: %v", what, value)
	}
	return got
}

func errorOf(t *testing.T, reply map[string]any) map[string]any {
	t.Helper()
	return object(t, reply["error"], fmt.Sprintf("the error of %v", reply))
}

func strings_(values []any) []string {
	out := make([]string, 0, len(values))
	for _, value := range values {
		text, _ := value.(string)
		out = append(out, text)
	}
	return out
}

// wordsTool counts the words of its text.
func wordsTool() reins.Tool {
	return reins.NewTool(reins.ToolSpec{
		Name: "text.words", Description: "Count the words of a text.", Idempotent: true,
		InputSchema: map[string]any{"type": "object", "properties": map[string]any{"text": map[string]any{"type": "string"}},
			"required": []any{"text"}, "additionalProperties": false},
	}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		var args struct {
			Text string `json:"text"`
		}
		if err := call.Decode(&args); err != nil {
			return reins.ToolResult{}, err
		}
		return reins.ToolResult{Value: map[string]any{"words": len(strings.Fields(args.Text))}}, nil
	})
}

func finishes() reins.Controller {
	return reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		return reins.Decision{Action: reins.Finish(map[string]any{"done": true})}, nil
	})
}

// TestHelloAnswersWithProvides: the worker answers hello with protocol 1, its name and version,
// its capabilities and what it provides (section 7.1); a second hello gets the same answer.
func TestHelloAnswersWithProvides(t *testing.T) {
	model := reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
		return reins.ChatOutput{Text: "hi", ToolCalls: []reins.ProposedCall{}, Stop: "end"}, nil
	})
	w := serve(t, context.Background(), worker.Options{
		Name: "test-worker", Version: "1.2.3",
		Controllers: map[string]reins.Controller{"finishes": finishes()},
		Tools:       []reins.Tool{wordsTool()},
		Models:      map[string]reins.Model{"m": model},
	})
	for _, id := range []string{"hello-1", "hello-2"} {
		w.send(hello(id, 1, 1))
		reply := w.next()
		if reply["id"] != id || reply["v"] != json.Number("1") {
			t.Fatalf("the answer to %s: %v", id, reply)
		}
		result := object(t, reply["result"], "the hello result")
		if result["protocol"] != json.Number("1") {
			t.Fatalf("protocol %v", result["protocol"])
		}
		info := object(t, result["worker"], "worker")
		if info["name"] != "test-worker" || info["version"] != "1.2.3" {
			t.Fatalf("worker %v", info)
		}
		capabilities, _ := result["capabilities"].([]any)
		if !slices.Equal(strings_(capabilities), reins.AllCapabilities) {
			t.Fatalf("capabilities %v, want %v", capabilities, reins.AllCapabilities)
		}
		provides := object(t, result["provides"], "provides")
		if len(provides) != 3 {
			t.Fatalf("provides %v", provides)
		}
		controllers, _ := provides["controllers"].([]any)
		models, _ := provides["models"].([]any)
		tools, _ := provides["tools"].([]any)
		if len(controllers) != 1 || object(t, controllers[0], "controller")["name"] != "finishes" ||
			len(models) != 1 || object(t, models[0], "model")["name"] != "m" || len(tools) != 1 {
			t.Fatalf("provides %v", provides)
		}
		spec := object(t, tools[0], "tool")
		if spec["name"] != "text.words" || spec["idempotent"] != true || len(spec["effects"].([]any)) != 0 {
			t.Fatalf("tool %v", spec)
		}
	}
	if err, _ := w.end(); err != nil {
		t.Fatalf("Serve after the end of its input: %v", err)
	}
}

// TestHelloDefaults: without a name, version or capabilities the worker is DefaultName at the
// binding's version, and a script controller narrows the capabilities to the script's.
func TestHelloDefaults(t *testing.T) {
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) { return ctx.Success(nil) })
	w := serve(t, context.Background(), worker.Options{Controllers: map[string]reins.Controller{"script": script}})
	w.send(hello("h", 1, 1))
	result := object(t, w.next()["result"], "the hello result")
	info := object(t, result["worker"], "worker")
	if info["name"] != worker.DefaultName || info["version"] != reins.Version {
		t.Fatalf("worker %v", info)
	}
	capabilities, _ := result["capabilities"].([]any)
	want := []string{}
	for _, name := range reins.AllCapabilities {
		if slices.Contains(script.Capabilities(), name) {
			want = append(want, name)
		}
	}
	if !slices.Equal(strings_(capabilities), want) {
		t.Fatalf("capabilities %v, want %v", capabilities, want)
	}
	provides := object(t, result["provides"], "provides")
	if _, has := provides["tools"]; has || len(provides) != 1 {
		t.Fatalf("provides %v", provides)
	}
}

// TestHelloOutOfRange: a hello whose range does not hold version 1 gets unsupported_version
// with what was received and what is supported.
func TestHelloOutOfRange(t *testing.T) {
	w := serve(t, context.Background(), worker.Options{Tools: []reins.Tool{wordsTool()}})
	w.send(hello("h", 2, 3))
	failure := errorOf(t, w.next())
	data := object(t, failure["data"], "data")
	received := object(t, data["received"], "received")
	supported := object(t, data["supported"], "supported")
	if failure["code"] != "unsupported_version" || received["min"] != json.Number("2") || received["max"] != json.Number("3") ||
		supported["min"] != json.Number("1") || supported["max"] != json.Number("1") {
		t.Fatalf("the answer to an unsupported range: %v", failure)
	}
	// The worker keeps answering: a later hello in range succeeds.
	w.send(hello("h2", 1, 2))
	if result := object(t, w.next()["result"], "the hello result"); result["protocol"] != json.Number("1") {
		t.Fatalf("the hello after an unsupported range: %v", result)
	}
}

// TestHellosThatAreNotHellos: a hello with a member the protocol does not know gets
// invalid_message naming it; a request without a string id cannot be answered and is logged,
// and the worker serves what follows.
func TestHellosThatAreNotHellos(t *testing.T) {
	w := serve(t, context.Background(), worker.Options{Tools: []reins.Tool{wordsTool()}})
	extra := hello("h", 1, 1)
	extra["extra"] = 1
	w.send(extra)
	failure := errorOf(t, w.next())
	if failure["code"] != "invalid_message" || object(t, failure["data"], "data")["path"] == nil {
		t.Fatalf("a hello with an unknown member: %v", failure)
	}
	missing := hello("h", 1, 1)
	delete(missing, "runtime")
	w.send(missing)
	if failure := errorOf(t, w.next()); failure["code"] != "invalid_message" {
		t.Fatalf("a hello without runtime: %v", failure)
	}
	withoutID := hello("", 1, 1)
	delete(withoutID, "id")
	w.send(withoutID)
	numeric := hello("", 1, 1)
	numeric["id"] = 7
	w.send(numeric)
	w.send(hello("after", 1, 1))
	if reply := w.next(); reply["id"] != "after" || reply["result"] == nil {
		t.Fatalf("the first line after hellos without a string id: %v", reply)
	}
	if logs := w.logs.text(); strings.Count(logs, "without a string id") != 2 {
		t.Fatalf("the hellos without a string id were not logged: %q", logs)
	}
}

// TestDecideAndInvoke: after hello the worker answers decide with the controller's decision and
// invoke with the tool's value; a decide before hello is served the same way.
func TestDecideAndInvoke(t *testing.T) {
	w := serve(t, context.Background(), worker.Options{
		Controllers: map[string]reins.Controller{"finishes": finishes()},
		Tools:       []reins.Tool{wordsTool()},
	})
	decide := func(id string) {
		w.send(map[string]any{"v": 1, "op": "decide", "id": id, "run": "run_1", "controller": "finishes",
			"input": map[string]any{}, "state": map[string]any{}, "event": map[string]any{"type": "start"}})
		reply := w.next()
		action := object(t, reply["action"], "the action")
		if reply["id"] != id || action["type"] != "finish" || object(t, action["output"], "output")["done"] != true {
			t.Fatalf("the decision for %s: %v", id, reply)
		}
	}
	decide("run_1/0")
	w.send(hello("h", 1, 1))
	if reply := w.next(); reply["id"] != "h" {
		t.Fatalf("hello: %v", reply)
	}
	decide("run_1/1")
	w.send(map[string]any{"v": 1, "op": "invoke", "id": "run_1/call_1", "run": "run_1", "capability": "tool:text.words",
		"effect": "run_1/1", "args": map[string]any{"text": "one two three"}, "deadline_ms": 60000})
	reply := w.next()
	value := object(t, reply["value"], "the value")
	if reply["id"] != "run_1/call_1" || value["words"] != json.Number("3") {
		t.Fatalf("the invoke of text.words: %v", reply)
	}
	w.send(map[string]any{"v": 1, "op": "invoke", "id": "run_1/call_2", "run": "run_1", "capability": "tool:text.nothing",
		"effect": "run_1/2", "args": map[string]any{}, "deadline_ms": 60000})
	if failure := errorOf(t, w.next()); failure["code"] == nil {
		t.Fatalf("an unknown tool: %v", failure)
	}
}

// TestCancelNotification: cancel ends the context of the handler of the request it names and
// nothing is written for that request.
func TestCancelNotification(t *testing.T) {
	ended := make(chan error, 1)
	waits := reins.NewTool(reins.ToolSpec{Name: "waits", Description: "Waits for its context."},
		func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			<-ctx.Done()
			ended <- ctx.Err()
			return reins.ToolResult{Value: "late"}, nil
		})
	w := serve(t, context.Background(), worker.Options{Tools: []reins.Tool{waits, wordsTool()}})
	w.send(hello("h", 1, 1))
	w.next()
	w.send(map[string]any{"v": 1, "op": "invoke", "id": "run_1/call_1", "run": "run_1", "capability": "tool:waits",
		"effect": "run_1/1", "args": map[string]any{}, "deadline_ms": 600000})
	w.send(map[string]any{"v": 1, "op": "cancel", "id": "run_1/call_1"})
	select {
	case err := <-ended:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("the handler's context ended with %v", err)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("cancel did not end the handler's context")
	}
	w.send(map[string]any{"v": 1, "op": "invoke", "id": "run_1/call_2", "run": "run_1", "capability": "tool:text.words",
		"effect": "run_1/2", "args": map[string]any{"text": "a"}, "deadline_ms": 60000})
	if reply := w.next(); reply["id"] != "run_1/call_2" {
		t.Fatalf("the line after a cancelled request: %v", reply)
	}
}

// TestEndOfInputGrace: at the end of the input the handlers' contexts are cancelled; Serve
// returns nil once they returned, and ErrHandlersRunning after Grace when one ignores its
// context.
func TestEndOfInputGrace(t *testing.T) {
	invoke := func(w *pipeWorker, tool string) {
		w.send(map[string]any{"v": 1, "op": "invoke", "id": "run_1/" + tool, "run": "run_1", "capability": "tool:" + tool,
			"effect": "run_1/1", "args": map[string]any{}, "deadline_ms": 600000})
	}
	t.Run("cooperative", func(t *testing.T) {
		started, ended := make(chan struct{}), make(chan error, 1)
		tool := reins.NewTool(reins.ToolSpec{Name: "waits", Description: "Waits for its context."},
			func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
				close(started)
				<-ctx.Done()
				ended <- ctx.Err()
				return reins.ToolResult{}, ctx.Err()
			})
		w := serve(t, context.Background(), worker.Options{Tools: []reins.Tool{tool}, Grace: 5 * time.Second})
		invoke(w, "waits")
		<-started
		err, took := w.end()
		if err != nil || took > 3*time.Second {
			t.Fatalf("Serve returned %v after %v", err, took)
		}
		if cause := <-ended; !errors.Is(cause, context.Canceled) {
			t.Fatalf("the handler's context ended with %v", cause)
		}
	})
	t.Run("ignores its context", func(t *testing.T) {
		started, release := make(chan struct{}), make(chan struct{})
		t.Cleanup(func() { close(release) })
		tool := reins.NewTool(reins.ToolSpec{Name: "stuck", Description: "Ignores its context."},
			func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
				close(started)
				<-release
				return reins.ToolResult{}, nil
			})
		w := serve(t, context.Background(), worker.Options{Tools: []reins.Tool{tool}, Grace: 300 * time.Millisecond})
		invoke(w, "stuck")
		<-started
		err, took := w.end()
		if !errors.Is(err, worker.ErrHandlersRunning) || took < 250*time.Millisecond || took > 5*time.Second {
			t.Fatalf("Serve returned %v after %v, want ErrHandlersRunning after about 300ms", err, took)
		}
	})
}

// TestServeStopsOnContext: the end of Serve's context ends the worker as the end of its input
// does, and Serve returns nil.
func TestServeStopsOnContext(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	w := serve(t, ctx, worker.Options{Tools: []reins.Tool{wordsTool()}})
	w.send(hello("h", 1, 1))
	w.next()
	cancel()
	select {
	case err := <-w.done:
		w.done <- err
		if err != nil {
			t.Fatalf("Serve after its context ended: %v", err)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("Serve did not return after its context ended")
	}
}

// TestALineTooLongIsAFault: a line longer than 16 MiB cannot be answered (its id is unknown):
// the connection ends with invalid_message, which Serve returns even though the input ended
// while a handler was still returning.
func TestALineTooLongIsAFault(t *testing.T) {
	started := make(chan struct{})
	slow := reins.NewTool(reins.ToolSpec{Name: "slow", Description: "Returns a while after its context ends."},
		func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			close(started)
			<-ctx.Done()
			time.Sleep(300 * time.Millisecond)
			return reins.ToolResult{}, ctx.Err()
		})
	w := serve(t, context.Background(), worker.Options{Tools: []reins.Tool{slow}})
	w.send(map[string]any{"v": 1, "op": "invoke", "id": "run_1/call_1", "run": "run_1", "capability": "tool:slow",
		"effect": "run_1/1", "args": map[string]any{}, "deadline_ms": 600000})
	<-started
	long := `{"v":1,"op":"invoke","id":"x","args":"` + strings.Repeat("a", 16<<20) + `"}`
	go func() {
		_, _ = io.WriteString(w.in, long+"\n")
		_ = w.in.Close()
	}()
	select {
	case err := <-w.done:
		w.done <- err
		var failure *reins.Error
		if !errors.As(err, &failure) || failure.Code != reins.CodeInvalidMessage {
			t.Fatalf("Serve after a line too long: %v", err)
		}
	case <-time.After(20 * time.Second):
		t.Fatal("Serve did not end after a line too long")
	}
}

// TestOptionsAreRefused: a worker with an out-of-range grace period or a capability that is
// not a capability name does not start.
func TestOptionsAreRefused(t *testing.T) {
	cases := map[string]worker.Options{
		"negative grace": {Grace: -time.Second},
		"long grace":     {Grace: worker.MaxGrace + time.Second},
		"capability":     {Capabilities: []string{"Not A Name"}},
	}
	for name, opts := range cases {
		t.Run(name, func(t *testing.T) {
			opts.Input, opts.Output = strings.NewReader(""), io.Discard
			if err := worker.Serve(context.Background(), opts); err == nil {
				t.Fatal("Serve started")
			}
		})
	}
	if err := worker.Serve(context.Background(), worker.Options{Grace: worker.MaxGrace, Input: strings.NewReader(""), Output: io.Discard}); err != nil {
		t.Fatalf("Serve with the longest grace period: %v", err)
	}
}

// policyQuery is an invoke of policy:<name> as the runtime sends it (section 7.8).
func policyQuery(id, name string, deadlineMS int) map[string]any {
	return map[string]any{"v": 1, "op": "invoke", "id": id, "capability": "policy:" + name, "run": "run_1",
		"args": map[string]any{"effect": "run_1/3", "tool": "fs.write", "args": map[string]any{"path": "a.txt"},
			"args_hash": "sha256:" + strings.Repeat("0", 64), "effects": []any{"fs.write"}, "paths": []any{"a.txt"}},
		"deadline_ms": deadlineMS}
}

// reviewPolicy allows reads and asks for the rest, saying which tool and run it saw.
func reviewPolicy() reins.Policy {
	return reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
		return reins.PolicyDecision{Decision: reins.DecisionDefer, Reason: query.Run + " " + query.Tool, DeadlineMS: 5000}, nil
	})
}

// TestPoliciesAreListedOnlyWhenOffered: a worker that serves policies lists the worker
// capability policies and provides.policies only when the runtime's hello offered the
// capability (sections 7.2 and 13, revision 1.4), and answers a policy query only then; a
// worker without policies never lists the capability, and one given the capability in
// Options.Capabilities lists it only as the rule says.
func TestPoliciesAreListedOnlyWhenOffered(t *testing.T) {
	offering := func(id string) map[string]any {
		message := hello(id, 1, 1)
		message["capabilities"] = []any{"model", "tool", "finish", "fail", "policies"}
		return message
	}
	t.Run("not offered", func(t *testing.T) {
		w := serve(t, context.Background(), worker.Options{Tools: []reins.Tool{wordsTool()},
			Policies: map[string]reins.Policy{"review": reviewPolicy()}, Capabilities: []string{"model", "tool", "policies"}})
		w.send(hello("h", 1, 1))
		result := object(t, w.next()["result"], "the hello result")
		capabilities, _ := result["capabilities"].([]any)
		provides := object(t, result["provides"], "provides")
		if slices.Contains(strings_(capabilities), reins.CapPolicies) || provides["policies"] != nil || provides["tools"] == nil {
			t.Fatalf("a hello that did not offer policies: capabilities %v, provides %v", capabilities, provides)
		}
		w.send(policyQuery("run_1/3/policy", "review", 10000))
		failure := errorOf(t, w.next())
		if failure["code"] != string(reins.CodeUnsupportedCapability) {
			t.Fatalf("a policy query to a worker that did not list its policies: %v", failure)
		}
	})
	t.Run("offered", func(t *testing.T) {
		w := serve(t, context.Background(), worker.Options{Policies: map[string]reins.Policy{"review": reviewPolicy()}})
		w.send(offering("h"))
		result := object(t, w.next()["result"], "the hello result")
		capabilities, _ := result["capabilities"].([]any)
		provides := object(t, result["provides"], "provides")
		policies, _ := provides["policies"].([]any)
		if !slices.Contains(strings_(capabilities), reins.CapPolicies) || len(policies) != 1 || object(t, policies[0], "policy")["name"] != "review" {
			t.Fatalf("a hello that offered policies: capabilities %v, provides %v", capabilities, provides)
		}
		w.send(policyQuery("run_1/3/policy", "review", 10000))
		reply := w.next()
		value := object(t, reply["value"], "the decision")
		if reply["id"] != "run_1/3/policy" || value["decision"] != "defer" || value["reason"] != "run_1 fs.write" || value["deadline_ms"] != json.Number("5000") {
			t.Fatalf("the policy query: %v", reply)
		}
		w.send(policyQuery("run_1/4/policy", "other", 10000))
		if failure := errorOf(t, w.next()); failure["code"] != string(reins.CodeUnsupportedCapability) {
			t.Fatalf("a query of a policy the worker does not serve: %v", failure)
		}
		// A later hello that does not offer the capability withdraws the policies.
		w.send(hello("h2", 1, 1))
		result = object(t, w.next()["result"], "the second hello result")
		if object(t, result["provides"], "provides")["policies"] != nil {
			t.Fatalf("a second hello without policies: %v", result)
		}
		w.send(policyQuery("run_1/5/policy", "review", 10000))
		if failure := errorOf(t, w.next()); failure["code"] != string(reins.CodeUnsupportedCapability) {
			t.Fatalf("a policy query after a hello without policies: %v", failure)
		}
	})
	t.Run("no policies", func(t *testing.T) {
		w := serve(t, context.Background(), worker.Options{Tools: []reins.Tool{wordsTool()}})
		w.send(offering("h"))
		result := object(t, w.next()["result"], "the hello result")
		capabilities, _ := result["capabilities"].([]any)
		if slices.Contains(strings_(capabilities), reins.CapPolicies) || object(t, result["provides"], "provides")["policies"] != nil {
			t.Fatalf("a worker without policies: %v", result)
		}
	})
}

// TestPolicyQueriesEndAtTheirDeadlineAndOnCancel: the context of a policy handler ends at the
// query's deadline_ms, and a cancel ends it sooner (section 7.8, revision 1.4); nothing is
// written for a cancelled query, and the worker goes on answering.
func TestPolicyQueriesEndAtTheirDeadlineAndOnCancel(t *testing.T) {
	type ending struct {
		err      error
		deadline time.Time
	}
	ended := make(chan ending, 2)
	waits := reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
		deadline, _ := ctx.Deadline()
		<-ctx.Done()
		ended <- ending{ctx.Err(), deadline}
		return reins.PolicyDecision{Decision: reins.DecisionAllow}, nil
	})
	w := serve(t, context.Background(), worker.Options{Policies: map[string]reins.Policy{"waits": waits, "review": reviewPolicy()}})
	message := hello("h", 1, 1)
	message["capabilities"] = []any{"policies"}
	w.send(message)
	w.next()

	sent := time.Now()
	w.send(policyQuery("run_1/3/policy", "waits", 300))
	select {
	case got := <-ended:
		if !errors.Is(got.err, context.DeadlineExceeded) || got.deadline.Sub(sent) > 2*time.Second || got.deadline.Sub(sent) < 0 {
			t.Fatalf("the handler's context ended with %v at a deadline %v after the query", got.err, got.deadline.Sub(sent))
		}
	case <-time.After(10 * time.Second):
		t.Fatal("the deadline did not end the handler's context")
	}
	// The handler's answer after the deadline still goes out; the runtime has stopped waiting
	// and counts the query as deny.
	if reply := w.next(); reply["id"] != "run_1/3/policy" {
		t.Fatalf("the reply after the deadline: %v", reply)
	}

	w.send(policyQuery("run_1/4/policy", "waits", 600000))
	w.send(map[string]any{"v": 1, "op": "cancel", "id": "run_1/4/policy"})
	select {
	case got := <-ended:
		if !errors.Is(got.err, context.Canceled) {
			t.Fatalf("the handler's context ended with %v", got.err)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("cancel did not end the handler's context")
	}
	w.send(policyQuery("run_1/5/policy", "review", 10000))
	if reply := w.next(); reply["id"] != "run_1/5/policy" {
		t.Fatalf("the line after a cancelled query: %v", reply)
	}
}

// TestProvideAndArtifactsAreListedOnlyWhenOffered: the worker capabilities provide and artifacts
// are listed in the hello answer only when the runtime's hello offered them (revision 1.4); the
// context builders and observers are listed and served only with provide, and a tool creates
// artifacts only with artifacts (sections 7.9 and 7.10).
func TestProvideAndArtifactsAreListedOnlyWhenOffered(t *testing.T) {
	builder := reins.ContextBuilderFunc(func(ctx context.Context, request reins.ContextRequest) (reins.ContextValue, error) {
		return reins.ContextValue{Args: map[string]any{"built": request.Builder}, Items: []reins.ContextItem{}}, nil
	})
	observed := make(chan int, 4)
	observer := reins.ObserverFunc(func(ctx context.Context, batch reins.ObserverBatch) error {
		observed <- len(batch.Events)
		return nil
	})
	report := reins.NewTool(reins.ToolSpec{Name: "report", Description: "Report."}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
		ref, err := reins.ArtifactsFrom(ctx).Put(ctx, reins.ArtifactText, "", []byte("notes"))
		var failure *reins.Error
		if errors.As(err, &failure) {
			return reins.ToolResult{Value: map[string]any{"code": string(failure.Code), "capability": failure.DataString("capability")}}, nil
		}
		if err != nil {
			return reins.ToolResult{}, err
		}
		return reins.ToolResult{Value: map[string]any{"ref": ref.Ref}}, nil
	})
	opts := func() worker.Options {
		return worker.Options{
			Tools:           []reins.Tool{report},
			ContextBuilders: map[string]reins.ContextBuilder{"notes": builder},
			Observers:       map[string]reins.Observer{"audit": observer},
		}
	}
	contextInvoke := func(id string) map[string]any {
		return map[string]any{"v": 1, "op": "invoke", "id": id, "capability": "context:notes", "run": "run_1", "effect": "run_1/3",
			"args": map[string]any{"role": "coder", "args": map[string]any{"messages": []any{}}, "max_tokens": 1000}, "deadline_ms": 10000}
	}
	observerInvoke := func(id string) map[string]any {
		return map[string]any{"v": 1, "op": "invoke", "id": id, "capability": "observer:audit", "run": "run_1",
			"args":        map[string]any{"events": []any{map[string]any{"type": "custom", "run": "run_1", "seq": 4, "name": "noted", "data": map[string]any{}}}},
			"deadline_ms": 10000}
	}
	toolInvoke := func(id string) map[string]any {
		return map[string]any{"v": 1, "op": "invoke", "id": id, "capability": "tool:report", "run": "run_1", "effect": "run_1/4",
			"args": map[string]any{}, "deadline_ms": 10000}
	}
	t.Run("not offered", func(t *testing.T) {
		w := serve(t, context.Background(), opts())
		w.send(hello("h", 1, 1))
		result := object(t, w.next()["result"], "the hello result")
		capabilities, _ := result["capabilities"].([]any)
		provides := object(t, result["provides"], "provides")
		if slices.Contains(strings_(capabilities), reins.CapProvide) || slices.Contains(strings_(capabilities), reins.CapArtifacts) ||
			provides["context_builders"] != nil || provides["observers"] != nil || provides["tools"] == nil {
			t.Fatalf("a hello that offered neither: capabilities %v, provides %v", capabilities, provides)
		}
		w.send(contextInvoke("run_1/c1"))
		if failure := errorOf(t, w.next()); failure["code"] != string(reins.CodeUnsupportedCapability) {
			t.Fatalf("a context request to a worker that did not list provide: %v", failure)
		}
		w.send(observerInvoke("obs_1"))
		if failure := errorOf(t, w.next()); failure["code"] != string(reins.CodeUnsupportedCapability) {
			t.Fatalf("an observer batch to a worker that did not list provide: %v", failure)
		}
		w.send(toolInvoke("run_1/call_1"))
		reply := w.next()
		value := object(t, reply["value"], "the value of report")
		if value["code"] != string(reins.CodeUnsupportedCapability) || value["capability"] != reins.CapArtifacts {
			t.Fatalf("a put without the worker capability artifacts: %v", reply)
		}
	})
	t.Run("offered", func(t *testing.T) {
		w := serve(t, context.Background(), opts())
		message := hello("h", 1, 1)
		message["capabilities"] = []any{"tool", "provide", "artifacts"}
		w.send(message)
		result := object(t, w.next()["result"], "the hello result")
		capabilities, _ := result["capabilities"].([]any)
		provides := object(t, result["provides"], "provides")
		builders, _ := provides["context_builders"].([]any)
		observers, _ := provides["observers"].([]any)
		if !slices.Contains(strings_(capabilities), reins.CapProvide) || !slices.Contains(strings_(capabilities), reins.CapArtifacts) ||
			len(builders) != 1 || object(t, builders[0], "builder")["name"] != "notes" ||
			len(observers) != 1 || object(t, observers[0], "observer")["name"] != "audit" {
			t.Fatalf("a hello that offered both: capabilities %v, provides %v", capabilities, provides)
		}
		w.send(contextInvoke("run_1/c1"))
		reply := w.next()
		if reply["id"] != "run_1/c1" || object(t, object(t, reply["value"], "the context")["args"], "args")["built"] != "notes" {
			t.Fatalf("the context request: %v", reply)
		}
		w.send(observerInvoke("obs_1"))
		if reply := w.next(); reply["id"] != "obs_1" || reply["value"] == nil {
			t.Fatalf("the observer batch: %v", reply)
		}
		if got := <-observed; got != 1 {
			t.Fatalf("the observer saw %d events", got)
		}
		w.send(toolInvoke("run_1/call_1"))
		put := w.next()
		params := object(t, put["params"], "the params of put_artifact")
		if put["op"] != "put_artifact" || params["invoke"] != "run_1/call_1" || params["kind"] != "text" || params["content"] != "notes" {
			t.Fatalf("the put: %v", put)
		}
		w.send(map[string]any{"v": 1, "id": put["id"], "result": map[string]any{"ref": "text_0a1b2c3d4e5f6071", "kind": "text", "bytes": 5}})
		reply = w.next()
		if reply["id"] != "run_1/call_1" || object(t, reply["value"], "the value of report")["ref"] != "text_0a1b2c3d4e5f6071" {
			t.Fatalf("the invoke of report: %v", reply)
		}
		// A later hello that offers neither withdraws them.
		w.send(hello("h2", 1, 1))
		result = object(t, w.next()["result"], "the second hello result")
		if provides := object(t, result["provides"], "provides"); provides["context_builders"] != nil || provides["observers"] != nil {
			t.Fatalf("a second hello without provide: %v", result)
		}
		w.send(contextInvoke("run_1/c2"))
		if failure := errorOf(t, w.next()); failure["code"] != string(reins.CodeUnsupportedCapability) {
			t.Fatalf("a context request after a hello without provide: %v", failure)
		}
	})
}
