# Reins for Go

Build a coding agent into your Go program. The agent works on a copy of a project, runs your checks, asks your program
before a risky step, and returns a diff that you can verify and apply.

The package drives the Reins runtime, a separate program named `reins-runtime`, which it starts for you or reaches over
HTTP. It needs Go 1.24 or later and has no dependencies.

## Install

Nothing is released yet. Install the runtime (this needs a Rust toolchain) and, in your module, the package from the
repository:

```sh
cargo install --locked --git https://github.com/aryehlev/reins reins-runtime
go get github.com/aryehlev/reins/bindings/go@main
```

The package starts the `reins-runtime` it finds on your `PATH`. To use another one, set `REINS_RUNTIME` to its path or
pass `Runtime: reins.Options{Runtime: path}` in `reins.Config`.

The examples below use `reins` (`github.com/aryehlev/reins/bindings/go`) and three packages under it: `coding` (the
built-in loops), `tools` (the built-in tools) and `worker`.

## Quick start

In this example a scripted model repairs a small Rust project whose test fails, so you need no key:

```sh
git clone https://github.com/aryehlev/reins && cd reins
cargo build -p reins-runtime
cd bindings/go
go run ./examples/quickstart
```

It prints this, and then the repaired file:

```text
check:   cargo.test failed (exit 101; 1 failed, 0 ignored, 0 passed) in 0.2 s
approve: workspace.apply_patch [src/lib.rs]
check:   cargo.test passed (exit 0; 0 failed, 0 ignored, 1 passed) in 0.1 s
result:  completed
```

The agent, from [`main.go`](examples/quickstart/main.go):

```go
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
```

The *loop* decides each next step, the *policy* says which tool calls may run, and `Grants` lists the kinds of side
effect a run may have at all.

Try it on your own project with `fixTests(ctx, "path/to/project", reins.Anthropic("MODEL"))`. Only a Rust project has
the check `cargo.test`; without it the run fails with "blocked: the check cargo.test cannot run". In a project with a
`go.mod`, require `go.test` instead, which runs `go test ./...`. The
[list of checks](../../docs/reference/tools.md#checks) has the other languages.

## Choose a model

The runtime calls the model provider and reads the key from its own environment, which is your program's unless you
change it. Keys never appear in a run's configuration, events or result.

**Anthropic.** The runtime reads `ANTHROPIC_API_KEY`; nothing else is needed:

```go
agent := reins.New(reins.Config{Model: reins.Anthropic("MODEL"), Loop: coding.Repair()})
```

**An OpenAI-compatible server.** You must allow its address, and name the environment variable whose key may be sent
there. Here `url` is the base address, such as `https://llm.example.com/v1`, and the key is in `LLM_KEY`:

```go
model := reins.OpenAI("MODEL", url)
model.Options["api_key_env"] = "LLM_KEY" // the variable that holds the key, never the key
agent := reins.New(reins.Config{
	Model:   model,
	Loop:    coding.Repair(),
	Runtime: reins.Options{Args: []string{"--allow-endpoint-key", "LLM_KEY=" + url}},
})
```

For a server without a key, use `reins.OpenAI("MODEL", url)` and the argument `--allow-endpoint` with the address.

**Your own.** A function of your program answers. Pass it as `reins.ServedModel("mine", reins.ModelFunc(myModel))`:

```go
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
```

In the reference: [models](../../docs/reference/go.md#models-and-keys),
[a model of your own that calls tools](../../docs/reference/go.md#controllers-models-and-policies)

## Follow and steer a run

A run writes every step to a log of numbered events. When the policy wants an approval, or a loop asks a question, the
run waits for your answer. This function follows a run to its end:

```go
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
```

- **Reconnect:** `follow(ctx, run, seq)` goes on after event `seq`. `agent.Run(ctx, id)` finds a run by its `run.ID`.
  From 0 you see every request again. A request takes one answer: the same one again is refused with
  `already_resolved`, another one with `request_not_pending`.
- **Stop:** `run.Cancel(ctx, reins.Reason("The user pressed stop."))`. Cancelling `ctx` stops the waiting, not the run.
- **Send a message:** `run.Signal(ctx, "Keep the public API.")` works only with a loop that reads messages. The built-in
  loops and the scripts below refuse it with `unsupported_capability`.

[Operations and events in the reference](../../docs/reference/go.md#host-operations)

## Add your own tool

A tool is a function that the loop, or the model through it, can call. It runs in your program. It can return evidence:
a named check that passed or failed.

```go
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
```

Add it to the built-in tools. Requiring its evidence makes it a check that the agent must pass:

```go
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
```

The loop runs the tool. For the model to call it too, name it in the loop's option `coding.OfferTools`, with every other
tool that the model needs: this list replaces the [default one](../../docs/reference/coding.md#options-of-the-loop).

The model can also ask a language server where a name is defined and used:
[how to set it up](../../adapters/lsp/README.md#use-it-from-python-go-or-typescript).

[Tools in the reference](../../docs/reference/go.md#tools)

## Write your own loop

A loop decides what happens next. Write it as ordinary code: each call on `ctx` is a step that the runtime carries out
and records.

```go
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
```

Pass it to the agent as `Loop: reins.HostLoop("remove_todos", reins.Script(removeTodos))`. `"coder"` is the role that
`Model` fills, and `patchSchema` is a JSON Schema for an object with the string `patch`.

**The one rule:** after every step the function runs again from the top, and the steps already taken return their
recorded answers. So it must not read files, the network, the clock or random numbers itself; let a tool do that.
`ctx` can also ask the user, try a patch on a copy, and start child runs.

[Script loops in the reference](../../docs/reference/go.md#script-loops)

## Keep runs across restarts

Runs live in memory unless you give the agent a store and a state directory. `dir` must exist, and survive the restart:

```go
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
```

After a restart, build the same agent and resume the run by its ID. `after` is the number of the last event that was
handled:

```go
run, err := agent.Run(ctx, id) // the ID that run.ID had in the earlier process
if err != nil {
	return reins.RunResult{}, err
}
if _, err := run.Resume(ctx); err != nil {
	return reins.RunResult{}, err
}
return follow(ctx, run, after)
```

[Stores and recovery in the reference](../../docs/reference/go.md#stores-and-recovery)

## Run code in a worker

A worker is a process of yours that the runtime starts for a run. It can serve tools, loops and models. This one serves
a tool:

```go
var syntax = reins.NewTool(reins.ToolSpec{
	Name:        "syntax",
	Description: "Parse every Go file.",
	Effects:     []string{reins.EffectFSRead},
	Idempotent:  true,
}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	project := os.DirFS(call.Workspace.Root)
	errors := []string{}
	err := fs.WalkDir(project, ".", func(name string, entry fs.DirEntry, err error) error {
		if err != nil || entry.IsDir() || path.Ext(name) != ".go" {
			return err
		}
		text, err := fs.ReadFile(project, name)
		if err != nil {
			return err
		}
		if _, err := parser.ParseFile(token.NewFileSet(), name, text, 0); err != nil {
			errors = append(errors, err.Error())
		}
		return nil
	})
	return reins.ToolResult{
		Value:    map[string]any{"errors": errors},
		Evidence: []reins.Evidence{{Name: "syntax", Passed: len(errors) == 0}},
	}, err
})
```

```go
func main() {
	err := worker.Serve(context.Background(), worker.Options{Name: "checks", Tools: []reins.Tool{syntax}})
	if err != nil {
		log.Fatal(err)
	}
}
```

Build [the example](examples/worker/main.go) with `go build -o checks ./examples/worker` in `bindings/go`. An agent uses
it with these tools, where `program` is the path of the binary:

```go
checks := reins.Worker{Command: []string{program}} // the path of the program
toolSet := tools.Combine(tools.Editing(), tools.Worker("checks", checks, "syntax"))
```

`tools.Grants` does not know what a worker's tools need. `syntax` needs `fs.read`, as the editing tools do. A worker
does not inherit your environment variables: name what it needs in `Env`.

[Workers in the reference](../../docs/reference/go.md#workers)

## Connect over HTTP

One runtime can [serve several programs over HTTP](../../docs/reference/runtime.md#http-endpoint). Whoever runs it gives
you its address, `url`, and a token:

```go
client, err := reins.ConnectHTTP(ctx, url, token, reins.HTTPOptions{Worker: "app"})
if err != nil {
	return nil, err
}
agent := reins.New(reins.Config{Client: client, Model: model, Loop: coding.Repair()})
run, err := agent.Start(ctx, task)
```

`Worker: "app"` is the name under which your program serves its own tools, loops and models. The token must be allowed
to use that name.

[HTTP in the reference](../../docs/reference/go.md#http)

## Handle errors

A refused operation returns a `*reins.Error`, with a `Code` and `Data`. A run that fails is no error of the call: its
result has the status `failed` and an `Error`. A diff, for example, does not apply to a project that changed meanwhile:

```go
func apply(diff *reins.VerifiedDiff, project string) (bool, error) {
	err := diff.ApplyTo(project)
	if reins.IsCode(err, reins.CodeStaleRevision) {
		fmt.Println("the project changed since the run started:", err)
		return false, nil
	}
	return err == nil, err
}
```

[Errors in the reference](../../docs/reference/go.md#errors)

## Limits

- Not released: the API may change. The Anthropic and OpenAI-compatible adapters have not run against the live APIs.
- Without `Policy`, every tool call is denied. A tool also needs its effects in `Grants` and in the workspace.
- `reins.Disposable` works on a copy. `reins.Local` lets the agent change your directory itself.
- Commands and checks run as your user, without a [sandbox](../../docs/reference/runtime.md#isolation-and-limits),
  unless the runtime's settings turn it on (Linux only). Nothing contains a tool that runs in your program.
- After a crash, a tool declared `Idempotent` may run again. Declare it only when that is safe.
- `run.Wait` also returns when the run waits for your answer. Check `result.Status`.
- Your tools, models and loops must be safe for concurrent use: each request runs in its own goroutine.
- Plain `http://` works only for the local machine.

## More

- [Reference](../../docs/reference/go.md): every operation, option, error and bound of this package
- [Runtime](../../runtime/README.md) and its [settings](../../docs/reference/runtime.md#settings)
- [Built-in tools and checks](../../docs/reference/tools.md), [built-in loops](../../docs/reference/coding.md)
- [`examples/port`](../../examples/port/README.md): a complete program with a loop in Go and tools in Python
- [Protocol](../../protocol/README.md)

The tests run offline. They build the runtime with `cargo`, unless `REINS_RUNTIME` names one, and some run programs in
the other languages ([what they need](../../docs/reference/go.md#tests)):

```sh
cd bindings/go && go test ./...
```
