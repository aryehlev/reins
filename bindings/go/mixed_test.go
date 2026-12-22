package reins_test

// Two languages in one run: a script of this Go host calls a tool of a Python worker that the runtime
// starts. Skipped without python3.

import (
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
)

// pythonWorker is the Python tool worker of the mixed-language tests: text.stats, served with the
// Python binding's worker SDK from this checkout. It skips the test when python3 is missing.
func pythonWorker(t *testing.T) reins.Worker {
	t.Helper()
	python, err := exec.LookPath("python3")
	if err != nil {
		t.Skip("python3 is not installed: the Python worker cannot run")
	}
	source, err := filepath.Abs(filepath.Join("..", "python", "src"))
	if err != nil {
		t.Fatal(err)
	}
	worker := filepath.Join(filepath.Dir(source), "tests", "workers", "text_tool_worker.py")
	if _, err := os.Stat(worker); err != nil {
		t.Skipf("the Python binding is not in this checkout: %v", err)
	}
	return reins.Worker{Command: []string{python, worker}, Env: map[string]reins.EnvValue{"PYTHONPATH": reins.EnvLiteral(source)}}
}

// A Go host serves the run's controller while a Python worker the runtime starts serves a tool
// of the same run, next to the built-in workspace tools.
func TestAGoHostControllerUsesAPythonToolWorker(t *testing.T) {
	needRuntime(t)
	worker := pythonWorker(t)
	const notes = "remember the milk\nand the bread\n"
	tally := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		var task struct {
			Path string `json:"path"`
		}
		if err := ctx.DecodeTask(&task); err != nil {
			return reins.Outcome{}, err
		}
		read, err := ctx.Tool("workspace.read", map[string]any{"path": task.Path})
		if err != nil {
			return reins.Outcome{}, err
		}
		var file struct {
			Content string `json:"content"`
		}
		if err := read.Decode(&file); err != nil {
			return reins.Outcome{}, err
		}
		stats, err := ctx.Tool("text.stats", map[string]any{"text": file.Content})
		if err != nil {
			return reins.Outcome{}, err
		}
		var counts struct {
			Lines    int    `json:"lines"`
			Words    int    `json:"words"`
			ServedBy string `json:"served_by"`
		}
		if err := stats.Decode(&counts); err != nil {
			return reins.Outcome{}, err
		}
		passed := false
		for _, evidence := range stats.Evidence {
			passed = passed || (evidence.Name == "stats" && evidence.Passed)
		}
		if !passed {
			return ctx.Blocked("text.stats reported no passing stats evidence", map[string]any{"evidence": stats.Evidence})
		}
		ctx.Emit("x_mixed.tallied", map[string]any{"path": task.Path, "served_by": counts.ServedBy})
		return ctx.Success(map[string]any{"path": task.Path, "lines": counts.Lines, "words": counts.Words, "served_by": counts.ServedBy})
	})
	client, _ := connect(t, reins.Options{Controllers: map[string]reins.Controller{"tally": tally}, Capabilities: reins.ScriptCapabilities})
	source := t.TempDir()
	if err := os.WriteFile(filepath.Join(source, "notes.txt"), []byte(notes), 0o600); err != nil {
		t.Fatal(err)
	}
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{
		Task: reins.Task{
			Goal:      "Tally the notes.",
			Input:     json.RawMessage(`{"path":"notes.txt"}`),
			Workspace: reins.Disposable(source, reins.EffectFSRead),
		},
		Config: reins.RunConfig{
			Controller: reins.Hosted("tally"),
			Tools:      []string{"workspace.read", "text.stats"},
			Workers:    map[string]reins.Worker{"pyw": worker},
			Policy:     reins.StaticPolicy(reins.DecisionAllow),
			Grants:     []string{reins.EffectFSRead},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	result, err := client.Wait(ctx, snapshot.Run)
	if err != nil || result.Status != reins.StatusCompleted {
		t.Fatalf("the run: %+v, %v", result, err)
	}
	var output map[string]any
	if err := result.DecodeOutput(&output); err != nil {
		t.Fatal(err)
	}
	want := map[string]any{"path": "notes.txt", "lines": 2.0, "words": 6.0, "served_by": "python"}
	if !reflect.DeepEqual(output, want) {
		t.Fatalf("output %v, want %v", output, want)
	}
	events, _, err := client.Events(ctx, snapshot.Run, 0, reins.Limit(1000))
	if err != nil {
		t.Fatal(err)
	}
	var called, custom, recorded []string
	for _, event := range events {
		var raw struct {
			Tool string          `json:"tool"`
			Name string          `json:"name"`
			Data json.RawMessage `json:"data"`
			// Evidence is one item in evidence.recorded (an array in run.completed).
			Evidence json.RawMessage `json:"evidence"`
		}
		if err := json.Unmarshal(event.Raw, &raw); err != nil {
			t.Fatal(err)
		}
		switch event.Type {
		case "tool.started":
			called = append(called, raw.Tool)
		case "custom":
			custom = append(custom, raw.Name+" "+string(raw.Data))
		case "evidence.recorded":
			var evidence reins.BoundEvidence
			if err := json.Unmarshal(raw.Evidence, &evidence); err != nil {
				t.Fatal(err)
			}
			recorded = append(recorded, fmt.Sprintf("%s %v %s", evidence.Name, evidence.Passed, evidence.Summary))
		}
	}
	if strings.Join(called, ",") != "workspace.read,text.stats" {
		t.Fatalf("tool calls %v", called)
	}
	if len(custom) != 1 || custom[0] != `x_mixed.tallied {"path":"notes.txt","served_by":"python"}` {
		t.Fatalf("custom events %v", custom)
	}
	if len(recorded) != 1 || recorded[0] != "stats true 2 lines, 6 words" {
		t.Fatalf("evidence %v", recorded)
	}
	// Nothing changed the workspace, so the evidence is bound to the result's revision.
	if len(result.Evidence) != 1 || result.Evidence[0].Name != "stats" || !result.Evidence[0].Passed {
		t.Fatalf("the result's evidence %+v", result.Evidence)
	}
}
