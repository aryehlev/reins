//go:build linux || darwin

package reins_test

// A run without a terminal: a copy of the test binary in a session of its own, without input and with
// nearly no environment, answers an approval through the API and prints the result.

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"strings"
	"syscall"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
)

// headlessChild marks the copy of the test binary that plays the host program.
const headlessChild = "REINS_TEST_HEADLESS_CHILD"

// TestAHostProgramRunsWithoutATerminalOrInput is the release test "run without a terminal": a
// host program in a new session (no controlling terminal), with standard input at end of file
// and an environment that holds nothing but the runtime's path, runs a run whose tool call needs
// an approval, answers it through the API and prints the structured result.
func TestAHostProgramRunsWithoutATerminalOrInput(t *testing.T) {
	if os.Getenv(headlessChild) == "1" {
		headlessHost(t)
		return
	}
	needRuntime(t)
	child := exec.CommandContext(timeout(t), os.Args[0], "-test.run=^TestAHostProgramRunsWithoutATerminalOrInput$")
	child.Env = []string{headlessChild + "=1", reins.RuntimeEnv + "=" + runtimePath}
	child.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
	var stdout, stderr bytes.Buffer
	child.Stdout = &stdout
	child.Stderr = &stderr
	if err := child.Run(); err != nil {
		t.Fatalf("the host program failed: %v\n%s%s", err, stdout.String(), stderr.String())
	}
	if stderr.Len() != 0 {
		t.Fatalf("the host program wrote to standard error: %s", stderr.String())
	}
	var got struct {
		Status string         `json:"status"`
		Output map[string]any `json:"output"`
		Asked  int            `json:"asked"`
	}
	line, _, _ := strings.Cut(stdout.String(), "\n")
	if err := json.Unmarshal([]byte(line), &got); err != nil {
		t.Fatalf("output %q: %v", stdout.String(), err)
	}
	if got.Status != string(reins.StatusCompleted) || got.Output["noted"] != "ship it" || got.Asked != 1 {
		t.Fatalf("result %+v", got)
	}
}

// headlessHost is the host program.
func headlessHost(t *testing.T) {
	if tty, err := os.Open("/dev/tty"); err == nil {
		tty.Close()
		t.Fatal("the host program has a controlling terminal")
	}
	note := reins.NewTool(reins.ToolSpec{
		Name:        "note",
		Description: "Record a note.",
		InputSchema: map[string]any{"type": "object"},
		Effects:     []string{},
		Idempotent:  true,
	}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		var args struct {
			Text string `json:"text"`
		}
		if err := call.Decode(&args); err != nil {
			return reins.ToolResult{}, err
		}
		return reins.ToolResult{Value: map[string]any{"noted": args.Text}}, nil
	})
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		value, err := ctx.Tool("note", map[string]any{"text": "ship it"})
		if err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(value.Value)
	})
	client, err := reins.Connect(timeout(t), reins.Options{
		Runtime:     os.Getenv(reins.RuntimeEnv),
		Controllers: map[string]reins.Controller{"s": script},
		Tools:       []reins.Tool{note},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{
		Task: reins.Task{Goal: "note something"},
		Config: reins.RunConfig{
			Controller: reins.Hosted("s"),
			Tools:      []string{"note"},
			Policy:     reins.StaticPolicy(reins.DecisionDeny, reins.PolicyRule{Tool: "note", Decision: reins.DecisionDefer}),
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	sub, err := client.Subscribe(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	asked := 0
	collect(t, ctx, client, sub, func(event reins.Event) {
		if typed, _ := event.Decode(); typed != nil {
			if approval, ok := typed.(*reins.ApprovalRequested); ok {
				asked++
				if _, err := client.Resolve(ctx, snapshot.Run, approval.ID, reins.Allow()); err != nil {
					t.Errorf("resolve: %v", err)
				}
			}
		}
	})
	result, err := client.Result(ctx, snapshot.Run)
	if err != nil {
		t.Fatal(err)
	}
	var output any
	if err := result.DecodeOutput(&output); err != nil {
		t.Fatal(err)
	}
	line, err := json.Marshal(map[string]any{"status": result.Status, "output": output, "asked": asked})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := fmt.Fprintf(os.Stdout, "%s\n", line); err != nil && !errors.Is(err, os.ErrClosed) {
		t.Fatal(err)
	}
}
