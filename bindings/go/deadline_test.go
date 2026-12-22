package reins_test

// The context of a served controller ends at the deadline of its decide request, and has none without one.

import (
	"context"
	"slices"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// TestServedControllerContextHasTheDecideDeadline: with capability deadline the decide request
// carries deadline_ms, and the served controller's context ends that long after the request
// arrived; a controller that waits for its context gets deadline_exceeded at the deadline.
// Without the member the context has no deadline (section 6.1, capability deadline).
func TestServedControllerContextHasTheDecideDeadline(t *testing.T) {
	type seen struct {
		deadline time.Time
		has      bool
		call     reins.DecideCall
	}
	calls := make(chan seen, 2)
	controllers := map[string]reins.Controller{
		"waits": reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
			deadline, has := ctx.Deadline()
			calls <- seen{deadline, has, call}
			<-ctx.Done()
			return reins.Decision{}, ctx.Err()
		}),
		"answers": reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
			deadline, has := ctx.Deadline()
			calls <- seen{deadline, has, call}
			return reins.Decision{Action: reins.Finish(nil)}, nil
		}),
	}
	_, fake := attachWire(t, reins.Options{Controllers: controllers})

	sent := time.Now()
	fake.send(map[string]any{"v": 1, "op": "decide", "id": "run_1/0", "run": "run_1", "controller": "waits",
		"input": map[string]any{}, "state": map[string]any{}, "event": map[string]any{"type": "start"}, "deadline_ms": 300})
	got := <-calls
	if !got.has || got.call.DeadlineMS != 300 || !got.call.Deadline.Equal(got.deadline) {
		t.Fatalf("the controller saw deadline %v (%v), DeadlineMS %d, Deadline %v", got.deadline, got.has, got.call.DeadlineMS, got.call.Deadline)
	}
	if left := got.deadline.Sub(sent); left < 250*time.Millisecond || left > 2*time.Second {
		t.Fatalf("the context ends %v after the request was sent, want about 300ms", left)
	}
	if failure := replyError(t, fake, "run_1/0"); failure["code"] != string(reins.CodeDeadlineExceeded) {
		t.Fatalf("a controller that waits past its deadline: %v", failure)
	}
	if elapsed := time.Since(sent); elapsed < 250*time.Millisecond || elapsed > 5*time.Second {
		t.Fatalf("the reply came after %v, want about 300ms", elapsed)
	}

	fake.send(map[string]any{"v": 1, "op": "decide", "id": "run_2/0", "run": "run_2", "controller": "answers",
		"input": map[string]any{}, "state": map[string]any{}, "event": map[string]any{"type": "start"}})
	got = <-calls
	if got.has || got.call.DeadlineMS != 0 || !got.call.Deadline.IsZero() {
		t.Fatalf("without deadline_ms the controller saw a deadline: %v %d %v", got.deadline, got.call.DeadlineMS, got.call.Deadline)
	}
	reply, _ := fake.await(0, 10*time.Second, replyTo("run_2/0"))
	if _, failed := reply["error"]; failed {
		t.Fatalf("the controller without a deadline: %v", reply)
	}
}

// TestHostsOfferTheDeadlineCapability: deadline is a capability of the binding, offered by
// default, and a script controller declares it.
func TestHostsOfferTheDeadlineCapability(t *testing.T) {
	if !slices.Contains(reins.AllCapabilities, reins.CapDeadline) {
		t.Fatalf("AllCapabilities %v lacks deadline", reins.AllCapabilities)
	}
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) { return ctx.Success(nil) })
	if !slices.Contains(script.Capabilities(), reins.CapDeadline) {
		t.Fatalf("a script declares %v, without deadline", script.Capabilities())
	}
}
