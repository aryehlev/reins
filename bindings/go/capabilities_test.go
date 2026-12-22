package reins_test

// What Connect offers in hello: only what served scripts handle, or a given set as it is. A run of a script
// refuses a signal, and an agent refuses a connection that negotiated more than its script handles.

import (
	"context"
	"slices"
	"strings"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
)

// askThenFinish is a script that asks for input and then finishes with the answer.
func askThenFinish() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		answer, err := ctx.Input("go on?")
		if err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(map[string]any{"answer": answer})
	})
}

// A script ignores signals, so an agent whose loop is a script must not let the runtime accept
// one: the runtime it starts offers only the script's capabilities, and a signal fails with
// unsupported_capability, as with the Rust script controller.
func TestAComposedScriptRunRefusesSignals(t *testing.T) {
	needRuntime(t)
	tr := newTracer(t)
	agent := reins.New(reins.Config{
		Runtime: reins.Options{Runtime: runtimePath, Trace: tr.trace, Logf: t.Logf, Stderr: testWriter{t}},
		Loop:    reins.HostLoop("s", askThenFinish()),
	})
	t.Cleanup(func() {
		if err := agent.Close(); err != nil {
			t.Errorf("Close: %v", err)
		}
		tr.check()
	})
	ctx := timeout(t)
	run, err := agent.Start(ctx, reins.Task{Goal: "ask"})
	if err != nil {
		t.Fatal(err)
	}
	waiting, err := run.Wait(ctx)
	if err != nil || waiting.Status != reins.StatusAwaitingInput || len(waiting.Pending) != 1 {
		t.Fatalf("%+v %v", waiting, err)
	}
	for _, capability := range []string{reins.CapSignal, reins.CapVerify, reins.CapBudget} {
		if run.Client.HasCapability(capability) {
			t.Errorf("the agent's connection negotiated %s: %v", capability, run.Client.Capabilities())
		}
	}
	if _, err := run.Signal(ctx, map[string]any{"note": "stop"}); !reins.IsCode(err, reins.CodeUnsupportedCapability) {
		t.Fatalf("a signal to a script run: %v, want unsupported_capability", err)
	}
	if _, err := run.Resolve(ctx, waiting.Pending[0].ID, reins.Value(true)); err != nil {
		t.Fatal(err)
	}
	result, err := run.Wait(ctx)
	if err != nil || result.Status != reins.StatusCompleted || string(result.Output) != `{"answer":true}` {
		t.Fatalf("%+v %v", result, err)
	}
	events, _, err := run.Events(ctx, 0, reins.Limit(1000))
	if err != nil {
		t.Fatal(err)
	}
	if n := count(events, reins.EventSignalAccepted); n != 0 {
		t.Fatalf("%d signals accepted: %v", n, types(events))
	}
}

// Connect without Options.Capabilities offers what every served controller handles; a set
// given is offered as it is. An agent refuses a connection, given or its own, that negotiated
// more than a script of its loop handles.
func TestServedControllersNarrowTheOfferedCapabilities(t *testing.T) {
	needRuntime(t)
	cases := []struct {
		name        string
		options     reins.Options
		want, avoid []string
	}{
		{"a script", reins.Options{Controllers: map[string]reins.Controller{"script": askThenFinish(), "finisher": finisher}},
			[]string{reins.CapInput, reins.CapCheckpoint, reins.CapEmit, reins.CapWorkspaces},
			[]string{reins.CapSignal, reins.CapVerify, reins.CapBudget}},
		{"no script", reins.Options{Controllers: map[string]reins.Controller{"finisher": finisher}},
			[]string{reins.CapSignal, reins.CapVerify, reins.CapBudget}, nil},
		{"a script and every capability asked for", reins.Options{
			Controllers:  map[string]reins.Controller{"script": askThenFinish()},
			Capabilities: reins.AllCapabilities,
		}, []string{reins.CapSignal, reins.CapVerify}, nil},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			client, _ := connect(t, tc.options)
			got := client.Capabilities()
			for _, want := range tc.want {
				if !slices.Contains(got, want) {
					t.Errorf("negotiated %v, without %s", got, want)
				}
			}
			for _, avoid := range tc.avoid {
				if slices.Contains(got, avoid) {
					t.Errorf("negotiated %v, with %s", got, avoid)
				}
			}
		})
	}

	ask := askThenFinish()
	wide, _ := connect(t, reins.Options{Controllers: map[string]reins.Controller{"s": ask}, Capabilities: reins.AllCapabilities})
	given := reins.New(reins.Config{Client: wide, Loop: reins.HostLoop("s", ask)})
	if _, err := given.Start(timeout(t), reins.Task{Goal: "ask"}); err == nil || !strings.Contains(err.Error(), `which the controller "s" does not handle`) || !reins.IsCode(err, reins.CodeValidationFailed) {
		t.Fatalf("an agent on a client that negotiated signal: %v", err)
	}
	owned := reins.New(reins.Config{
		Runtime: reins.Options{Runtime: runtimePath, Capabilities: reins.AllCapabilities, Logf: t.Logf, Stderr: testWriter{t}},
		Loop:    reins.HostLoop("s", askThenFinish()),
	})
	t.Cleanup(func() { owned.Close() })
	ctx, cancel := context.WithCancel(timeout(t))
	defer cancel()
	if _, err := owned.Start(ctx, reins.Task{Goal: "ask"}); err == nil || !strings.Contains(err.Error(), "does not handle") {
		t.Fatalf("an agent asked to offer every capability with a script loop: %v", err)
	}
}
