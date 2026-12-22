package reins_test

// The run configuration that an Agent composes, checked against the protocol's schema, and the parts that
// do not fit together.

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/coding"
	"github.com/aryehlev/reins/bindings/go/tools"
)

const brokenCalc = "def add(a, b):\n    return a - b\n"

const fixCalc = `--- a/calc.py
+++ b/calc.py
@@ -1,2 +1,2 @@
 def add(a, b):
-    return a - b
+    return a + b
`

// parityTool is the check "parity", served by the host: it reads the workspace's copy
// of calc.py through the root of its handle.
var parityTool = reins.NewTool(reins.ToolSpec{
	Name:        "parity",
	Description: "Checks that add adds.",
	InputSchema: map[string]any{"type": "object"},
	Effects:     []string{reins.EffectFSRead},
}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	if call.Workspace == nil || call.Workspace.Root == "" {
		return reins.ToolResult{}, reins.NewError(reins.CodeToolFailed, "no workspace root")
	}
	content, err := os.ReadFile(filepath.Join(call.Workspace.Root, "calc.py"))
	if err != nil {
		return reins.ToolResult{}, err
	}
	passed := strings.Contains(string(content), "a + b")
	return reins.ToolResult{
		Value:    map[string]any{"passed": passed},
		Evidence: []reins.Evidence{{Name: "parity", Passed: passed, Summary: map[bool]string{true: "add adds", false: "add subtracts"}[passed]}},
	}, nil
})

// fixer is a served model: it patches calc.py, then ends its turn.
type fixer struct {
	calls    atomic.Int32
	mu       sync.Mutex
	requests []reins.ChatRequest
}

func (f *fixer) Call(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
	request, err := call.Chat()
	if err != nil {
		return nil, err
	}
	f.mu.Lock()
	f.requests = append(f.requests, request)
	f.mu.Unlock()
	if f.calls.Add(1) == 1 {
		args, _ := json.Marshal(map[string]any{"patch": fixCalc})
		return reins.ChatOutput{
			ToolCalls: []reins.ProposedCall{{ID: "toolu_1", Name: tools.ApplyPatch, Args: args}},
			Stop:      reins.StopToolCalls,
			Usage:     reins.ModelUsage{InputTokens: 100, OutputTokens: 20},
		}, nil
	}
	return reins.ChatOutput{Text: "Fixed add.", Stop: reins.StopEnd, Usage: reins.ModelUsage{InputTokens: 150, OutputTokens: 5}}, nil
}

func TestTheComposedAgentRepairsInADisposableWorkspace(t *testing.T) {
	needRuntime(t)
	source := t.TempDir()
	if err := os.WriteFile(filepath.Join(source, "calc.py"), []byte(brokenCalc), 0o644); err != nil {
		t.Fatal(err)
	}
	model := &fixer{}
	tr := newTracer(t)
	toolSet := tools.Combine(tools.Editing(), tools.Host(parityTool))
	agent := reins.New(reins.Config{
		Runtime:  reins.Options{Runtime: runtimePath, Trace: tr.trace, Logf: t.Logf, Stderr: testWriter{t}},
		Store:    reins.MemoryStore(),
		Model:    reins.ServedModel("scripted", model),
		Context:  coding.RepoContext(),
		Tools:    toolSet,
		Loop:     coding.Repair(coding.MaxRepairs(1), coding.MaxTurns(5)),
		Verify:   coding.Require("parity"),
		Policy:   reins.StaticPolicy(reins.DecisionAllow),
		Grants:   tools.Grants(toolSet),
		MaxSteps: 40,
	})
	t.Cleanup(func() {
		if err := agent.Close(); err != nil {
			t.Errorf("Close: %v", err)
		}
		tr.check()
	})
	ctx := timeout(t)
	run, err := agent.Start(ctx, reins.Task{
		Goal:      "Make add() add.",
		Workspace: reins.Disposable(source, reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec),
	})
	if err != nil {
		t.Fatal(err)
	}
	result, err := run.Wait(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if result.Status != reins.StatusCompleted {
		events, _, _ := run.Events(ctx, 0, reins.Limit(1000))
		t.Fatalf("result %+v\nevents %v\nlast %s", result, types(events), events[len(events)-1].Raw)
	}
	var output struct {
		Summary string `json:"summary"`
		Checks  []struct {
			Name   string `json:"name"`
			Passed bool   `json:"passed"`
		} `json:"checks"`
		Attempts int `json:"attempts"`
	}
	if err := result.DecodeOutput(&output); err != nil {
		t.Fatal(err)
	}
	if output.Summary != "Fixed add." || len(output.Checks) != 1 || output.Checks[0].Name != "parity" ||
		!output.Checks[0].Passed || output.Attempts != 1 {
		t.Fatalf("output %s", result.Output)
	}
	if len(result.Diffs) != 1 || len(result.Diffs[0].Files) != 1 || result.Diffs[0].Files[0].Path != "calc.py" {
		t.Fatalf("diffs %+v", result.Diffs)
	}
	diff, _, err := run.ReadArtifact(ctx, result.Diffs[0].Ref)
	if err != nil || !strings.Contains(string(diff), "+    return a + b") {
		t.Fatalf("the diff artifact: %s %v", diff, err)
	}
	passed := false
	for _, evidence := range result.Evidence {
		passed = passed || (evidence.Name == "parity" && evidence.Passed)
	}
	if !passed {
		t.Fatalf("evidence %+v", result.Evidence)
	}
	// The disposable workspace left the source alone.
	if content, _ := os.ReadFile(filepath.Join(source, "calc.py")); string(content) != brokenCalc {
		t.Fatalf("the source changed: %q", content)
	}
	// The model saw the repository map of coding.repo and the patch tool.
	model.mu.Lock()
	first := model.requests[0]
	model.mu.Unlock()
	offered := map[string]bool{}
	for _, tool := range first.Tools {
		offered[tool.Name] = true
	}
	if !strings.Contains(first.System, "calc.py") || !offered[tools.ApplyPatch] {
		t.Fatalf("the first request: system %q, tools %v", first.System, offered)
	}
	if result.Usage.InputTokens != 250 {
		t.Fatalf("usage %+v", result.Usage)
	}
}

func TestTheReviewerStartsWithItsOptions(t *testing.T) {
	needRuntime(t)
	source := t.TempDir()
	if err := os.WriteFile(filepath.Join(source, "calc.py"), []byte(brokenCalc), 0o644); err != nil {
		t.Fatal(err)
	}
	var roles []string
	var mu sync.Mutex
	unavailable := reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
		mu.Lock()
		roles = append(roles, call.Role)
		mu.Unlock()
		return nil, reins.NewError(reins.CodeModelFailed, "no model in this test")
	})
	tr := newTracer(t)
	agent := reins.New(reins.Config{
		Runtime: reins.Options{Runtime: runtimePath, Trace: tr.trace, Logf: t.Logf, Stderr: testWriter{t}},
		Model:   reins.ServedModel("unavailable", unavailable),
		Tools:   tools.ReadOnly(),
		Loop:    coding.Review(coding.MaxCorrections(1), coding.OfferTools(tools.Read, tools.List), coding.MaxTurns(3)),
		Policy:  reins.StaticPolicy(reins.DecisionAllow),
		Grants:  tools.Grants(tools.ReadOnly()),
	})
	t.Cleanup(func() {
		agent.Close()
		tr.check()
	})
	ctx := timeout(t)
	run, err := agent.Start(ctx, reins.Task{Goal: "Review the change.", Workspace: reins.Disposable(source, reins.EffectFSRead, reins.EffectExec)})
	if err != nil {
		t.Fatal(err)
	}
	result, err := run.Wait(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if result.Status != reins.StatusFailed || result.Error == nil || result.Error.Code != reins.CodeModelFailed {
		t.Fatalf("%+v", result)
	}
	mu.Lock()
	defer mu.Unlock()
	if len(roles) != 1 || roles[0] != "reviewer" {
		t.Fatalf("roles %v", roles)
	}
	// Options the controller does not accept refuse the start, with the path of the option.
	bad := reins.New(reins.Config{
		Runtime: reins.Options{Runtime: runtimePath, Trace: tr.trace, Logf: t.Logf},
		Tools:   tools.ReadOnly(),
		Loop:    coding.Review(coding.MaxCorrections(1000)),
	})
	t.Cleanup(func() { bad.Close() })
	_, err = bad.Start(ctx, reins.Task{Goal: "x"})
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeValidationFailed {
		t.Fatalf("bad options: %v", err)
	}
	if data, _ := json.Marshal(failure.Data); !strings.Contains(string(data), "max_corrections") {
		t.Fatalf("bad options: %v %v", err, failure)
	}
}
