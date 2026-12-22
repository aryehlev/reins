// Quickstart repairs a failing test with the built-in coding loop, approving every write in code.
//
//	cargo build -p reins-runtime                               # in the root of the repository
//	go run ./examples/quickstart                               # in bindings/go: offline, with a scripted model
//	ANTHROPIC_API_KEY=... go run ./examples/quickstart MODEL   # with a live Anthropic model
//
// The project is a small Rust crate in a temporary directory: add() subtracts, so its test fails.
package main

import (
	"context"
	"encoding/json"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"runtime"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/coding"
	"github.com/aryehlev/reins/bindings/go/tools"
)

func fixTests(ctx context.Context, project string, model reins.ModelBinding) error {
	editing := tools.Editing()       // read, search, patch, git, run checks
	effects := tools.Grants(editing) // fs.read, fs.write, exec
	agent := reins.New(reins.Config{
		Model:  model,
		Tools:  editing,
		Loop:   coding.Repair(coding.MaxRepairs(2)), // the built-in loop
		Verify: coding.Require("cargo.test"),        // the run cannot complete unless this passes
		// Allow everything, but ask this program before a write.
		Policy: reins.StaticPolicy(reins.DecisionAllow,
			reins.PolicyRule{Effect: reins.EffectFSWrite, Decision: reins.DecisionDefer}),
		Grants:   effects,
		MaxSteps: 24,
	})
	defer agent.Close()

	workspace := reins.Disposable(project, effects...) // the agent works on a copy
	run, err := agent.Start(ctx, reins.Task{Goal: "Make the tests pass.", Workspace: workspace})
	if err != nil {
		return err
	}
	events, err := run.Subscribe(ctx, 0)
	if err != nil {
		return err
	}
	for event := range events.Events() {
		decoded, err := event.Decode()
		if err != nil {
			return err
		}
		switch event := decoded.(type) {
		case *reins.EvidenceRecorded:
			fmt.Println("check:  ", event.Evidence.Summary)
		case *reins.ApprovalRequested:
			fmt.Println("approve:", event.Tool, event.Paths)
			if _, err := run.Resolve(ctx, event.ID, reins.Allow()); err != nil {
				return err
			}
		}
	}
	result, err := run.Wait(ctx)
	if err != nil {
		return err
	}
	fmt.Println("result: ", result.Status)
	if result.Status != reins.StatusCompleted {
		return fmt.Errorf("the run %s: %w", result.Status, result.Error)
	}
	for _, change := range result.Diffs { // empty when nothing had to change
		diff, err := run.VerifiedDiff(ctx, change)
		if err != nil {
			return err
		}
		if err := diff.ApplyTo(project); err != nil { // only now does your project change
			return err
		}
	}
	return nil
}

var files = map[string]string{
	"Cargo.toml": "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
	"Cargo.lock": "version = 3\n\n[[package]]\nname = \"calc\"\nversion = \"0.1.0\"\n",
	".gitignore": "/target\n",
	"src/lib.rs": `pub fn add(a: i32, b: i32) -> i32 {
    a - b
}

#[test]
fn adds() {
    assert_eq!(add(2, 3), 5);
}
`,
}

const patch = `--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 pub fn add(a: i32, b: i32) -> i32 {
-    a - b
+    a + b
 }
`

// scriptedModel stands in for a real model: it proposes one patch, then says that it is done.
func scriptedModel(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
	chat, err := call.Chat()
	if err != nil {
		return nil, err
	}
	for _, message := range chat.Messages {
		if message.Role == reins.RoleAssistant {
			return reins.ChatOutput{Text: "add() now adds.", Stop: reins.StopEnd}, nil
		}
	}
	args, err := json.Marshal(map[string]string{"patch": patch})
	return reins.ChatOutput{
		ToolCalls: []reins.ProposedCall{{ID: "patch_1", Name: tools.ApplyPatch, Args: args}},
		Stop:      reins.StopToolCalls,
	}, err
}

func main() {
	if err := run(); err != nil {
		log.Fatal(err)
	}
}

func run() error {
	if os.Getenv(reins.RuntimeEnv) == "" {
		os.Setenv(reins.RuntimeEnv, builtRuntime())
	}
	model := reins.ServedModel("scripted", reins.ModelFunc(scriptedModel))
	if len(os.Args) > 1 {
		model = reins.Anthropic(os.Args[1])
	}
	project, err := os.MkdirTemp("", "calc")
	if err != nil {
		return err
	}
	defer os.RemoveAll(project)
	for name, text := range files {
		path := filepath.Join(project, name)
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			return err
		}
		if err := os.WriteFile(path, []byte(text), 0o644); err != nil {
			return err
		}
	}
	if err := fixTests(context.Background(), project, model); err != nil {
		return err
	}
	repaired, err := os.ReadFile(filepath.Join(project, "src", "lib.rs"))
	fmt.Printf("\n%s", repaired)
	return err
}

// builtRuntime is where `cargo build -p reins-runtime` puts the runtime in this repository.
func builtRuntime() string {
	_, source, _, _ := runtime.Caller(0)
	path := filepath.Join(filepath.Dir(source), "..", "..", "..", "..", "target", "debug", "reins-runtime")
	if runtime.GOOS == "windows" {
		path += ".exe"
	}
	return path
}
