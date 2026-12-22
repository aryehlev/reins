package reins_test

// How errors and panics of handlers reach a run, what the runtime refuses and with which data, and a
// runtime that does not start.

import (
	"context"
	"encoding/json"
	"errors"
	"path/filepath"
	"strings"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
)

// outcomes is a controller that calls the tool named by its input and finishes with the
// error the tool's outcome carried.
var outcomes = reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
	if call.Event.Type == reins.EventTypeStart {
		var input struct {
			Tool string `json:"tool"`
		}
		if err := call.DecodeInput(&input); err != nil {
			return reins.Decision{}, err
		}
		return reins.Decision{Action: reins.CallTool(input.Tool, map[string]any{})}, nil
	}
	return reins.Decision{Action: reins.Finish(map[string]any{"error": call.Event.Error, "value": call.Event.Value})}, nil
})

func failingTool(name string, fn func() error) reins.Tool {
	return reins.NewTool(reins.ToolSpec{Name: name, Description: "Fails.", InputSchema: map[string]any{"type": "object"}},
		func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{}, fn()
		})
}

func TestErrorsOfServedExtensions(t *testing.T) {
	deny := reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
		return reins.PolicyDecision{}, errors.New("the policy service is down")
	})
	broken := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		return reins.Decision{}, errors.New("the controller broke")
	})
	panicking := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		panic("the controller panicked")
	})
	failsWith := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		return reins.Decision{Action: reins.Fail(reins.CodeBlocked, "cannot go on")}, nil
	})
	client, _ := connect(t, reins.Options{
		Controllers: map[string]reins.Controller{"outcomes": outcomes, "broken": broken, "panicking": panicking, "fails": failsWith},
		Tools: []reins.Tool{
			failingTool("plain", func() error { return errors.New("boom") }),
			failingTool("coded", func() error {
				return reins.NewError("x_quota", "over quota").WithData("limit", 3)
			}),
			failingTool("panics", func() error { panic("tool panic") }),
			failingTool("restricted", func() error { return reins.NewError(reins.CodeConflict, "not mine to say") }),
		},
		Policies: map[string]reins.Policy{"down": deny},
	})
	ctx := timeout(t)
	run := func(controller string, tool string, policy *reins.PolicyConfig) reins.RunResult {
		t.Helper()
		snapshot, err := client.Start(ctx, reins.StartParams{
			Task: reins.Task{Input: map[string]any{"tool": tool}},
			Config: reins.RunConfig{
				Controller: reins.Hosted(controller),
				Tools:      []string{"plain", "coded", "panics", "restricted"},
				Policy:     policy,
			},
		})
		if err != nil {
			t.Fatal(err)
		}
		result, err := client.Wait(ctx, snapshot.Run)
		if err != nil {
			t.Fatal(err)
		}
		return result
	}
	toolError := func(tool string, policy *reins.PolicyConfig) *reins.Error {
		t.Helper()
		result := run("outcomes", tool, policy)
		var output struct {
			Error *reins.Error `json:"error"`
		}
		if err := result.DecodeOutput(&output); err != nil || output.Error == nil {
			t.Fatalf("%s: %s %v", tool, result.Output, err)
		}
		return output.Error
	}
	allow := reins.StaticPolicy(reins.DecisionAllow)

	// A plain Go error is tool_failed; a panic is internal; a registered code passes as the
	// cause of tool_failed when the tool may not report it itself; an extension code passes.
	if failure := toolError("plain", allow); failure.Code != reins.CodeToolFailed || failure.Message != "boom" {
		t.Errorf("plain: %+v", failure)
	}
	if failure := toolError("panics", allow); failure.Code != reins.CodeInternal {
		t.Errorf("panics: %+v", failure)
	}
	coded := toolError("coded", allow)
	if coded.Code != "x_quota" || coded.Message != "over quota" || coded.Data["limit"] != json.Number("3") {
		t.Errorf("coded: %+v", coded)
	}
	restricted := toolError("restricted", allow)
	if cause := restricted.Cause(); restricted.Code != reins.CodeToolFailed || cause == nil || cause.Code != reins.CodeConflict {
		t.Errorf("restricted: %+v", restricted)
	}
	// A policy that fails denies.
	if failure := toolError("plain", reins.HostPolicy("down")); failure.Code != reins.CodeDenied {
		t.Errorf("a failing policy: %+v", failure)
	}

	// A controller's error fails the run with controller_failed and the cause.
	for _, name := range []string{"broken", "panicking"} {
		result := run(name, "plain", allow)
		if result.Status != reins.StatusFailed || result.Error == nil || result.Error.Code != reins.CodeControllerFailed {
			t.Fatalf("%s: %+v", name, result)
		}
		cause := result.Error.Cause()
		if cause == nil || cause.Code != reins.CodeInternal {
			t.Errorf("%s: cause %+v", name, cause)
		}
	}
	// A fail action is the run's error, as errors.As finds it.
	result := run("fails", "plain", allow)
	var failure *reins.Error
	if !errors.As(error(result.Error), &failure) || failure.Code != reins.CodeBlocked || !errors.Is(result.Error, reins.NewError(reins.CodeBlocked, "")) {
		t.Fatalf("fails: %+v", result.Error)
	}
}

func TestErrorsOfHostOperations(t *testing.T) {
	client, tr := connect(t, reins.Options{Controllers: map[string]reins.Controller{"finisher": finisher}})
	ctx := timeout(t)
	// A request the runtime's schema refuses: invalid_message with the path.
	tr.allowInvalid(`"limit":0`)
	_, _, err := client.Events(ctx, "run_x", 0, reins.Limit(0))
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeInvalidMessage || failure.DataString("path") == "" {
		t.Fatalf("limit 0: %#v", err)
	}
	// An unknown controller: the run is refused.
	_, err = client.Start(ctx, reins.StartParams{Config: reins.RunConfig{Controller: reins.Hosted("nobody")}})
	if !errors.As(err, &failure) || failure.Code != reins.CodeValidationFailed || failure.DataString("stage") != "config" {
		t.Fatalf("an unknown controller: %v", err)
	}
	// Resolving an unknown request.
	snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{Controller: reins.Hosted("finisher")}})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := client.Wait(ctx, snapshot.Run); err != nil {
		t.Fatal(err)
	}
	_, err = client.Resolve(ctx, snapshot.Run, "req_9", reins.Allow())
	if !reins.IsCode(err, reins.CodeNotFound) || !reins.CodeOf(err).Registered() {
		t.Fatalf("resolve of an unknown request: %v", err)
	}
	if errors.As(err, &failure); failure.DataString("request") != "req_9" {
		t.Fatalf("data %v", failure.Data)
	}
	if reins.CodeOf(errors.New("plain")) != "" || reins.CodeOf(nil) != "" {
		t.Fatal("CodeOf of a plain error")
	}
}

func TestARuntimeThatRefusesItsArguments(t *testing.T) {
	needRuntime(t)
	ctx := timeout(t)
	_, err := reins.Connect(ctx, reins.Options{Runtime: runtimePath, Args: []string{"--no-such-flag"}})
	if err == nil || !errors.Is(err, reins.ErrClosed) || !strings.Contains(err.Error(), "exit status 2") ||
		!strings.Contains(err.Error(), "no-such-flag") {
		t.Fatalf("bad arguments: %v", err)
	}
	// How the runtime ended is said once, not by the reader and again by Connect.
	if n := strings.Count(err.Error(), "the runtime exited"); n != 1 {
		t.Fatalf("the ending is described %d times: %v", n, err)
	}
	missing := reins.SQLiteStore(filepath.Join(t.TempDir(), "missing", "runs.db"))
	_, err = reins.Connect(ctx, reins.Options{Runtime: runtimePath, Args: []string{"--store", missing.String()}})
	if err == nil || !strings.Contains(err.Error(), "exit status 1") {
		t.Fatalf("a store that cannot be opened: %v", err)
	}
	if n := strings.Count(err.Error(), "the runtime exited"); n != 1 {
		t.Fatalf("the ending is described %d times: %v", n, err)
	}
	if n := strings.Count(err.Error(), "cannot be opened"); n != 1 {
		t.Fatalf("the diagnostics are repeated %d times: %v", n, err)
	}
}
