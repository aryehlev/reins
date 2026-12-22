package reins_test

// Served tools, models, policies and controllers that panic, block, end their goroutine, ignore their
// deadline, or return what cannot be sent; and request IDs that come twice.

import (
	"context"
	"errors"
	"fmt"
	"math"
	"reflect"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// invoke sends an invoke request to the host and returns its ID.
func invokeOn(fake *wireFake, id, capability string, args map[string]any, deadlineMS int) {
	fake.send(map[string]any{"v": 1, "op": "invoke", "id": id, "run": "run_1", "capability": capability,
		"effect": "run_1/" + id, "args": args, "deadline_ms": deadlineMS})
}

func decideOn(fake *wireFake, id, controller string) {
	request := map[string]any{"v": 1, "op": "decide", "id": id, "run": "run_1", "input": map[string]any{},
		"state": map[string]any{}, "event": map[string]any{"type": "start"}}
	if controller != "" {
		request["controller"] = controller
	}
	fake.send(request)
}

// replyError is the error object of the host's reply to id.
func replyError(t *testing.T, fake *wireFake, id string) map[string]any {
	t.Helper()
	reply, _ := fake.await(0, 10*time.Second, replyTo(id))
	failure, ok := reply["error"].(map[string]any)
	if !ok {
		t.Fatalf("the reply to %s is not an error: %v", id, reply)
	}
	return failure
}

// TestServedHandlersThatMisbehave: handlers of served controllers, tools, models and policies
// that panic (also with nil), call runtime.Goexit, return errors with codes outside the
// registry or with data that cannot be encoded, return values that cannot be encoded, block
// past their deadline, or are cancelled. Every request that is not cancelled gets exactly one
// valid reply, promptly; a cancelled one gets none; the connection survives all of it.
func TestServedHandlersThatMisbehave(t *testing.T) {
	var lateCalls atomic.Int32
	tool := func(name string, fn reins.ToolFunc) reins.Tool {
		return reins.NewTool(reins.ToolSpec{Name: name, Description: name, InputSchema: map[string]any{"type": "object"}}, fn)
	}
	cancelled := make(chan error, 1)
	tools := []reins.Tool{
		tool("panics", func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) { panic("boom") }),
		tool("panics-nil", func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) { panic(nil) }),
		tool("goexit", func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
			runtime.Goexit()
			return reins.ToolResult{}, nil
		}),
		tool("bad-code", func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{}, &reins.Error{Code: "Not A Code", Message: "made up"}
		}),
		tool("x-code", func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{}, reins.NewError("x_rate_limited", "slow down").WithData("after_ms", 50)
		}),
		tool("bad-data", func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{}, reins.NewError(reins.CodeToolFailed, "the data is broken").WithData("ratio", math.NaN())
		}),
		tool("bad-value", func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{Value: map[string]any{"f": func() {}}}, nil
		}),
		tool("bad-evidence", func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{Value: 1, Evidence: []reins.Evidence{{Name: "e", Data: math.Inf(1)}}}, nil
		}),
		tool("empty-error", func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{}, &reins.Error{}
		}),
		tool("blocks", func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			<-ctx.Done()
			return reins.ToolResult{}, ctx.Err()
		}),
		tool("ignores-deadline", func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			time.Sleep(400 * time.Millisecond)
			lateCalls.Add(1)
			return reins.ToolResult{Value: "late"}, nil
		}),
		tool("cancelled", func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			progress("working")
			<-ctx.Done()
			cancelled <- ctx.Err()
			progress("after cancel")
			return reins.ToolResult{Value: "after cancel"}, nil
		}),
	}
	models := map[string]reins.Model{
		"panics": reins.ModelFunc(func(context.Context, reins.ModelCall, func(any)) (any, error) { panic(errors.New("model panic")) }),
		"bad-output": reins.ModelFunc(func(context.Context, reins.ModelCall, func(any)) (any, error) {
			return math.NaN(), nil
		}),
	}
	policies := map[string]reins.Policy{
		"panics": reins.PolicyFunc(func(context.Context, reins.PolicyQuery) (reins.PolicyDecision, error) { panic("policy panic") }),
		"goexit": reins.PolicyFunc(func(context.Context, reins.PolicyQuery) (reins.PolicyDecision, error) {
			runtime.Goexit()
			return reins.PolicyDecision{}, nil
		}),
	}
	controllers := map[string]reins.Controller{
		"panics": reins.ControllerFunc(func(context.Context, reins.DecideCall) (reins.Decision, error) { panic("controller panic") }),
		"goexit": reins.ControllerFunc(func(context.Context, reins.DecideCall) (reins.Decision, error) {
			runtime.Goexit()
			return reins.Decision{}, nil
		}),
		"bad-state": reins.ControllerFunc(func(context.Context, reins.DecideCall) (reins.Decision, error) {
			return reins.Decision{State: "not an object", Action: reins.Finish(nil)}, nil
		}),
		"no-action": reins.ControllerFunc(func(context.Context, reins.DecideCall) (reins.Decision, error) {
			return reins.Decision{}, nil
		}),
		"bad-emit": reins.ControllerFunc(func(context.Context, reins.DecideCall) (reins.Decision, error) {
			return reins.Decision{Action: reins.Finish(nil), Emit: []reins.EmitItem{{Name: "x", Data: make(chan int)}}}, nil
		}),
		"bad-error-code": reins.ControllerFunc(func(context.Context, reins.DecideCall) (reins.Decision, error) {
			return reins.Decision{}, &reins.Error{Code: "oops", Message: "a code of my own"}
		}),
	}
	client, fake := attachWire(t, reins.Options{Tools: tools, Models: models, Policies: policies, Controllers: controllers})

	type expectation struct {
		code    reins.Code
		message string
	}
	invokes := map[string]expectation{
		"tool:panics":       {reins.CodeInternal, "panicked: boom"},
		"tool:panics-nil":   {reins.CodeInternal, "panicked"},
		"tool:goexit":       {reins.CodeInternal, "Goexit"},
		"tool:bad-code":     {reins.CodeToolFailed, "Not A Code"},
		"tool:x-code":       {"x_rate_limited", "slow down"},
		"tool:bad-data":     {reins.CodeToolFailed, "the data is broken"},
		"tool:bad-value":    {reins.CodeToolFailed, "cannot be encoded"},
		"tool:bad-evidence": {reins.CodeToolFailed, "cannot be"},
		"tool:empty-error":  {reins.CodeToolFailed, ""},
		"model:panics":      {reins.CodeInternal, "model panic"},
		"model:bad-output":  {reins.CodeModelFailed, "cannot be encoded"},
		"policy:panics":     {reins.CodeInternal, "policy panic"},
		"policy:goexit":     {reins.CodeInternal, "Goexit"},
	}
	index := 0
	ids := map[string]string{}
	for capability := range invokes {
		index++
		id := fmt.Sprintf("run_1/call_%d", index)
		ids[capability] = id
		args := map[string]any{}
		if strings.HasPrefix(capability, "policy:") {
			args = map[string]any{"effect": "run_1/3", "tool": "t", "args": map[string]any{}, "args_hash": "sha256:" + strings.Repeat("0", 64), "effects": []string{}}
		}
		invokeOn(fake, id, capability, args, 30000)
	}
	for capability, want := range invokes {
		failure := replyError(t, fake, ids[capability])
		if reins.Code(fmt.Sprint(failure["code"])) != want.code || !strings.Contains(fmt.Sprint(failure["message"]), want.message) {
			t.Errorf("%s: %v, want %s with %q", capability, failure, want.code, want.message)
		}
	}
	decides := map[string]expectation{
		"panics":         {reins.CodeInternal, "controller panic"},
		"goexit":         {reins.CodeInternal, "Goexit"},
		"bad-state":      {reins.CodeInternal, "must be a JSON object"},
		"no-action":      {reins.CodeInternal, "without a type"},
		"bad-emit":       {reins.CodeInternal, "cannot be sent"},
		"bad-error-code": {reins.CodeInternal, "oops"},
	}
	for name := range decides {
		decideOn(fake, "decide/"+name, name)
	}
	for name, want := range decides {
		failure := replyError(t, fake, "decide/"+name)
		if reins.Code(fmt.Sprint(failure["code"])) != want.code || !strings.Contains(fmt.Sprint(failure["message"]), want.message) {
			t.Errorf("controller %s: %v, want %s with %q", name, failure, want.code, want.message)
		}
	}
	decideOn(fake, "decide/unknown", "nobody")
	if failure := replyError(t, fake, "decide/unknown"); failure["code"] != "not_found" ||
		!reflect.DeepEqual(failure["data"], map[string]any{"controller": "nobody"}) {
		t.Errorf("an unknown controller: %v", failure)
	}

	// A handler that blocks until its deadline gets deadline_exceeded, sent at the deadline.
	began := time.Now()
	invokeOn(fake, "run_1/blocks", "tool:blocks", map[string]any{}, 200)
	if failure := replyError(t, fake, "run_1/blocks"); failure["code"] != "deadline_exceeded" || time.Since(began) > 5*time.Second {
		t.Errorf("a blocked handler: %v after %v", failure, time.Since(began))
	}
	// A handler that ignores its deadline still gets exactly one reply (the runtime discards
	// it as late).
	invokeOn(fake, "run_1/late", "tool:ignores-deadline", map[string]any{}, 50)
	reply, _ := fake.await(0, 5*time.Second, replyTo("run_1/late"))
	if reply["value"] != "late" {
		t.Errorf("the late reply: %v", reply)
	}

	// A cancelled request gets no reply and no stream item after the cancel.
	invokeOn(fake, "run_1/cancelled", "tool:cancelled", map[string]any{}, 30000)
	_, at := fake.await(0, 5*time.Second, func(m map[string]any) bool { return m["id"] == "run_1/cancelled" && m["delta"] == "working" })
	fake.send(map[string]any{"v": 1, "op": "cancel", "id": "run_1/cancelled"})
	if err := <-cancelled; !errors.Is(err, context.Canceled) {
		t.Errorf("the cancelled handler's context: %v", err)
	}
	// A second request with the same ID while the first one is in flight is ignored.
	invokeOn(fake, "run_1/twice", "tool:blocks", map[string]any{}, 300)
	invokeOn(fake, "run_1/twice", "tool:x-code", map[string]any{}, 300)
	time.Sleep(600 * time.Millisecond)
	after := fake.all()[at+1:]
	twice := 0
	for _, message := range after {
		if message["id"] == "run_1/cancelled" {
			t.Errorf("a line for the cancelled request: %v", message)
		}
		if message["id"] == "run_1/twice" {
			twice++
			if failure, _ := message["error"].(map[string]any); failure["code"] != "deadline_exceeded" {
				t.Errorf("the reply to the first of two requests with one ID: %v", message)
			}
		}
	}
	if twice != 1 {
		t.Errorf("%d replies to two requests with one ID in flight", twice)
	}
	if !strings.Contains(fake.logged(), "second request") {
		t.Errorf("the second request was not logged: %s", fake.logged())
	}
	if lateCalls.Load() != 1 {
		t.Errorf("the late handler ran %d times", lateCalls.Load())
	}
	if err := client.Err(); err != nil {
		t.Fatalf("the connection ended: %v", err)
	}
	// Every reply the host sent validated (checked by the tracer when the test ends).
}
