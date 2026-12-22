package reins_test

// The code of README.md. Every Go block of that page is an excerpt of this file or of a program under
// examples/, and readme_test.go runs all of it against the real runtime with models that need no key.

import (
	"bytes"
	"context"
	"fmt"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"slices"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/coding"
	"github.com/aryehlev/reins/bindings/go/tools"
)

// Choose a model.

func anthropicAgent() *reins.Agent {
	agent := reins.New(reins.Config{Model: reins.Anthropic("MODEL"), Loop: coding.Repair()})
	return agent
}

func gatewayAgent(url string) *reins.Agent {
	model := reins.OpenAI("MODEL", url)
	model.Options["api_key_env"] = "LLM_KEY" // the variable that holds the key, never the key
	agent := reins.New(reins.Config{
		Model:   model,
		Loop:    coding.Repair(),
		Runtime: reins.Options{Args: []string{"--allow-endpoint-key", "LLM_KEY=" + url}},
	})
	return agent
}

func myModel(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
	chat, err := call.Chat() // the system prompt, the messages and the tools on offer
	if err != nil {
		return nil, err
	}
	last := chat.Messages[len(chat.Messages)-1]
	asked := last.Text
	for _, block := range last.Blocks { // a message is a text or a list of blocks
		asked += block.Text
	}
	return reins.ChatOutput{Text: "I was asked: " + asked, Stop: reins.StopEnd}, nil
}

func ownModelAgent() *reins.Agent {
	model := reins.ServedModel("mine", reins.ModelFunc(myModel))
	agent := reins.New(reins.Config{Model: model, Loop: coding.Repair()})
	return agent
}

// Follow and steer a run.

func follow(ctx context.Context, run *reins.Run, after int64) (reins.RunResult, error) {
	events, err := run.Subscribe(ctx, after) // 0: from the first event
	if err != nil {
		return reins.RunResult{}, err
	}
	for event := range events.Events() {
		decoded, err := event.Decode()
		if err != nil {
			return reins.RunResult{}, err
		}
		switch event := decoded.(type) {
		case *reins.ApprovalRequested:
			fmt.Println(event.Seq, "approve", event.Tool, event.Paths)
			answer := reins.Deny().WithReason("Change only app.go.")
			if slices.Equal(event.Paths, []string{"app.go"}) {
				answer = reins.Allow()
			}
			_, err = run.Resolve(ctx, event.ID, answer)
		case *reins.InputRequested:
			fmt.Println(event.Seq, "answer", event.Prompt)
			_, err = run.Resolve(ctx, event.ID, reins.Value("yes"))
		case *reins.ToolCompleted:
			fmt.Println(event.Seq, "done", event.Tool)
		}
		if err != nil {
			return reins.RunResult{}, err
		}
	}
	return run.Result(ctx)
}

func stop(ctx context.Context, run *reins.Run) error {
	_, err := run.Cancel(ctx, reins.Reason("The user pressed stop."))
	return err
}

// Add your own tool.

var todos = reins.NewTool(reins.ToolSpec{
	Name:        "todos",
	Description: "List the Go files that contain TODO.",
	Effects:     []string{reins.EffectFSRead},
	Idempotent:  true,
}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	project := os.DirFS(call.Workspace.Root)
	files := []string{}
	err := fs.WalkDir(project, ".", func(name string, entry fs.DirEntry, err error) error {
		if err != nil || entry.IsDir() || path.Ext(name) != ".go" {
			return err
		}
		text, err := fs.ReadFile(project, name)
		if bytes.Contains(text, []byte("TODO")) {
			files = append(files, name)
		}
		return err
	})
	return reins.ToolResult{
		Value:    map[string]any{"files": files},
		Evidence: []reins.Evidence{{Name: "todos", Passed: len(files) == 0}},
	}, err
})

func todoAgent(model reins.ModelBinding) *reins.Agent {
	toolSet := tools.Combine(tools.Editing(), tools.Host(todos))
	agent := reins.New(reins.Config{
		Model:    model,
		Tools:    toolSet,
		Loop:     coding.Repair(),
		Verify:   coding.Require("todos"), // the run completes only when todos passes
		Policy:   reins.StaticPolicy(reins.DecisionAllow),
		Grants:   tools.Grants(toolSet),
		MaxSteps: 24,
	})
	return agent
}

// Write your own loop.

var patchSchema = map[string]any{
	"type":                 "object",
	"properties":           map[string]any{"patch": map[string]any{"type": "string"}},
	"required":             []string{"patch"},
	"additionalProperties": false,
}

func removeTodos(ctx *reins.ScriptContext) (reins.Outcome, error) {
	for attempt := range 3 {
		var found struct{ Files []string }
		if err := callTool(ctx, "todos", nil, &found); err != nil {
			return reins.Outcome{}, err
		}
		if len(found.Files) == 0 {
			return ctx.Success(map[string]any{"attempts": attempt})
		}
		for _, path := range found.Files {
			if err := resolveTodos(ctx, path); err != nil {
				return reins.Outcome{}, err
			}
		}
	}
	return ctx.Blocked("todos_left", nil)
}

func resolveTodos(ctx *reins.ScriptContext, path string) error {
	var file struct{ Content string }
	if err := callTool(ctx, tools.Read, map[string]any{"path": path}, &file); err != nil {
		return err
	}
	var answer struct{ Patch string }
	question := map[string]any{"task": ctx.Task(), "path": path, "content": file.Content}
	if err := ctx.StructuredInto("coder", "unified_diff", question, patchSchema, &answer); err != nil {
		return err
	}
	return callTool(ctx, tools.ApplyPatch, map[string]any{"patch": answer.Patch}, nil)
}

func callTool(ctx *reins.ScriptContext, name string, args, value any) error {
	outcome, err := ctx.Tool(name, args)
	if err != nil || value == nil {
		return err
	}
	return outcome.Decode(value)
}

func scriptAgent(model reins.ModelBinding) *reins.Agent {
	toolSet := tools.Combine(tools.Editing(), tools.Host(todos))
	agent := reins.New(reins.Config{
		Model:    model,
		Tools:    toolSet,
		Loop:     reins.HostLoop("remove_todos", reins.Script(removeTodos)),
		Policy:   reins.StaticPolicy(reins.DecisionAllow),
		Grants:   tools.Grants(toolSet),
		MaxSteps: 24,
	})
	return agent
}

// Keep runs across restarts.

func durableAgent(dir string, model reins.ModelBinding) *reins.Agent {
	agent := reins.New(reins.Config{
		Store:   reins.SQLiteStore(filepath.Join(dir, "runs.db")),
		Runtime: reins.Options{Args: []string{"--state-dir", filepath.Join(dir, "state")}}, // copies of projects
		Model:   model,
		Tools:   tools.Editing(),
		Loop:    coding.Repair(),
		Policy: reins.StaticPolicy(reins.DecisionAllow,
			reins.PolicyRule{Effect: reins.EffectFSWrite, Decision: reins.DecisionDefer}),
		Grants: tools.Grants(tools.Editing()),
	})
	return agent
}

func pickUp(ctx context.Context, agent *reins.Agent, id string, after int64) (reins.RunResult, error) {
	run, err := agent.Run(ctx, id) // the ID that run.ID had in the earlier process
	if err != nil {
		return reins.RunResult{}, err
	}
	if _, err := run.Resume(ctx); err != nil {
		return reins.RunResult{}, err
	}
	return follow(ctx, run, after)
}

// Run code in a worker.

func withWorker(program string) reins.ToolSet {
	checks := reins.Worker{Command: []string{program}} // the path of the program
	toolSet := tools.Combine(tools.Editing(), tools.Worker("checks", checks, "syntax"))
	return toolSet
}

// Connect over HTTP.

func overHTTP(ctx context.Context, url, token string, model reins.ModelBinding, task reins.Task) (*reins.Run, error) {
	client, err := reins.ConnectHTTP(ctx, url, token, reins.HTTPOptions{Worker: "app"})
	if err != nil {
		return nil, err
	}
	agent := reins.New(reins.Config{Client: client, Model: model, Loop: coding.Repair()})
	run, err := agent.Start(ctx, task)
	return run, err
}

// Handle errors.

func apply(diff *reins.VerifiedDiff, project string) (bool, error) {
	err := diff.ApplyTo(project)
	if reins.IsCode(err, reins.CodeStaleRevision) {
		fmt.Println("the project changed since the run started:", err)
		return false, nil
	}
	return err == nil, err
}

func resumeWhenFree(ctx context.Context, run *reins.Run) error {
	for {
		_, err := run.Resume(ctx)
		wait, owned := reins.RetryAfter(err) // another process owns the run, for at most wait
		if !owned {
			return err
		}
		time.Sleep(wait)
	}
}
