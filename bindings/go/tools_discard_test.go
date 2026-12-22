package reins_test

// A script discards a copy of the workspace with the built-in tool, and the copy is gone.

import (
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/tools"
)

// TestTheBuiltinDiscardToolDiscardsAFork: tools.Discard names the runtime's workspace.discard
// (protocol section 10.10, revision 1.4), whose effect is fs.write, so tools.Grants of a set that
// holds it grants fs.write. A script forks the run's workspace and discards the fork; a later use
// of the fork is not_found with data.workspace.
func TestTheBuiltinDiscardToolDiscardsAFork(t *testing.T) {
	needRuntime(t)
	if !tools.IsBuiltin(tools.Discard) || !reflect.DeepEqual(tools.Effects(tools.Discard), []string{reins.EffectFSWrite}) {
		t.Fatalf("tools.Discard %q: builtin %v, effects %v", tools.Discard, tools.IsBuiltin(tools.Discard), tools.Effects(tools.Discard))
	}
	source := t.TempDir()
	if err := os.WriteFile(filepath.Join(source, "a.txt"), []byte("a\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	discard := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		fork, err := ctx.Tool(tools.Fork, map[string]any{})
		if err != nil {
			return reins.Outcome{}, err
		}
		var forked struct {
			Workspace string `json:"workspace"`
		}
		if err := fork.Decode(&forked); err != nil {
			return reins.Outcome{}, err
		}
		discarded, err := ctx.ToolIn(forked.Workspace, tools.Discard, map[string]any{})
		if err != nil {
			return reins.Outcome{}, err
		}
		_, err = ctx.ToolIn(forked.Workspace, tools.Read, map[string]any{"path": "a.txt"})
		var failure *reins.Error
		if !errors.As(err, &failure) {
			return reins.Outcome{}, reins.NewError(reins.CodeInternal, "reading the discarded fork did not fail")
		}
		return ctx.Success(map[string]any{
			"fork":      forked.Workspace,
			"discarded": discarded.Value,
			"after":     string(failure.Code),
			"workspace": failure.DataString("workspace"),
		})
	})
	set := tools.Builtin(tools.Read, tools.Fork, tools.Discard)
	tr := newTracer(t)
	agent := reins.New(reins.Config{
		Runtime: reins.Options{Runtime: runtimePath, Trace: tr.trace, Logf: t.Logf, Stderr: testWriter{t}},
		Store:   reins.MemoryStore(),
		Tools:   set,
		Loop:    reins.HostLoop("discard", discard),
		Policy:  reins.StaticPolicy(reins.DecisionAllow),
		Grants:  tools.Grants(set),
	})
	t.Cleanup(func() {
		if err := agent.Close(); err != nil {
			t.Errorf("Close: %v", err)
		}
		tr.check()
	})
	ctx := timeout(t)
	run, err := agent.Start(ctx, reins.Task{Workspace: reins.Disposable(source, reins.EffectFSRead, reins.EffectFSWrite)})
	if err != nil {
		t.Fatal(err)
	}
	result, err := run.Wait(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if result.Status != reins.StatusCompleted {
		t.Fatalf("result %+v (error %+v)", result, result.Error)
	}
	var output struct {
		Fork      string         `json:"fork"`
		Discarded map[string]any `json:"discarded"`
		After     string         `json:"after"`
		Workspace string         `json:"workspace"`
	}
	if err := result.DecodeOutput(&output); err != nil {
		t.Fatal(err)
	}
	if output.Fork == "" || output.Discarded["discarded"] != output.Fork || output.After != string(reins.CodeNotFound) || output.Workspace != output.Fork {
		t.Fatalf("output %+v", output)
	}
}
