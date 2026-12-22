package reins_test

// The code of docs/reference/go.md and the tests that run it against the real runtime. Every Go block of that
// page is an excerpt of this file, of readme_examples_test.go or of the example worker.

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/coding"
	"github.com/aryehlev/reins/bindings/go/internal/httpruntime"
	"github.com/aryehlev/reins/bindings/go/tools"
	"github.com/aryehlev/reins/bindings/go/worker"
)

// Models and keys.

func modelWithFallback() reins.ModelBinding {
	model := reins.Anthropic("MODEL")
	model.Fallback = []reins.ModelTarget{{Provider: "anthropic", Model: "OTHER"}}
	return model
}

// Host operations.

func measureApp(ctx context.Context, project string) (reins.RunResult, error) {
	client, err := reins.Connect(ctx, reins.Options{
		Controllers: map[string]reins.Controller{"measure": measure},
		Tools:       []reins.Tool{fileSize},
		Policies:    map[string]reins.Policy{"gate": askFirst},
	})
	if err != nil {
		return reins.RunResult{}, err
	}
	defer client.Close()
	started, err := client.Start(ctx, reins.StartParams{
		Task: reins.Task{Goal: "Measure it.", Workspace: reins.Disposable(project, reins.EffectFSRead)},
		Config: reins.RunConfig{
			Controller: reins.Hosted("measure"),
			Tools:      []string{"file_size"},
			Policy:     reins.HostPolicy("gate"),
			Grants:     []string{reins.EffectFSRead},
		},
	})
	if err != nil {
		return reins.RunResult{}, err
	}
	result, err := client.Wait(ctx, started.Run)
	if err != nil || result.Status != reins.StatusAwaitingApproval {
		return result, err
	}
	fmt.Println("approve", result.Pending[0].Tool, result.Pending[0].Paths)
	if _, err := client.Resolve(ctx, started.Run, result.Pending[0].ID, reins.Allow()); err != nil {
		return result, err
	}
	return client.Wait(ctx, started.Run)
}

// Applying a change.

func inspect(content []byte, directory string) error {
	diff, err := reins.ParseVerifiedDiff(content)
	if err != nil {
		return err
	}
	for _, file := range diff.Files {
		fmt.Println(file.Path, file.BaseMode, "to", file.ResultMode)
	}
	return diff.Check(directory) // writes nothing
}

// Agents.

func composedAgent(directory string, model reins.ModelBinding) *reins.Agent {
	toolSet := tools.Combine(tools.Editing(), tools.Host(todos))
	agent := reins.New(reins.Config{
		Model:    model,
		Context:  coding.RepoContext(coding.MaxEntries(200), coding.Rules("AGENTS.md")),
		Tools:    toolSet,
		Loop:     coding.Repair(coding.MaxRepairs(2)),
		Verify:   coding.Require("todos"),
		Policy:   reins.StaticPolicy(reins.DecisionAllow),
		Grants:   tools.Grants(toolSet),
		Store:    reins.SQLiteStore(filepath.Join(directory, "runs.db")),
		MaxSteps: 24,
		Budget:   &reins.Budget{MaxTokens: 500_000, MaxElapsedMS: 600_000},
	})
	return agent
}

// Tools.

var fileSize = reins.NewTool(reins.ToolSpec{
	Name:        "file_size",
	Description: "The size of a file in bytes.",
	InputSchema: map[string]any{
		"type":       "object",
		"properties": map[string]any{"path": map[string]any{"type": "string"}},
		"required":   []string{"path"},
	},
	PathArgs:   []string{"/path"},
	Effects:    []string{reins.EffectFSRead},
	Idempotent: true,
}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	var args struct{ Path string }
	if err := call.Decode(&args); err != nil {
		return reins.ToolResult{}, err
	}
	progress(map[string]any{"file": args.Path})
	info, err := os.Stat(filepath.Join(call.Workspace.Root, filepath.FromSlash(args.Path)))
	if err != nil {
		return reins.ToolResult{}, err
	}
	return reins.ToolResult{Value: map[string]any{"bytes": info.Size()}}, nil
})

// Controllers, models and policies.

var measure = reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
	if call.Event.Type == reins.EventTypeStart {
		return reins.Decision{Action: reins.CallTool("file_size", map[string]any{"path": "app.go"})}, nil
	}
	if call.Event.Failed() {
		return reins.Decision{Action: reins.FailWith(call.Event.Error)}, nil
	}
	// call.Signals is what the host sent since the last decision.
	return reins.Decision{Action: reins.Finish(map[string]any{"size": call.Event.Value, "messages": call.Signals})}, nil
})

var askFirst = reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
	if query.Tool == "file_size" {
		return reins.PolicyDefer("A person checks every path.", 10*time.Minute), nil
	}
	return reins.PolicyAllow(""), nil
})

// Context builders and observers.

const houseRule = "Never change generated files."

var addHouseRule = reins.ContextBuilderFunc(func(
	ctx context.Context, request reins.ContextRequest,
) (reins.ContextValue, error) {
	chat, err := request.Chat()
	if err != nil {
		return reins.ContextValue{}, err
	}
	chat.System += "\n\n" + houseRule
	item := reins.ContextItem{Source: "house_rule", Bytes: int64(len(houseRule)), Selected: true}
	return reins.ContextValue{Args: chat, Items: []reins.ContextItem{item}}, nil
})

var logTypes = reins.ObserverFunc(func(ctx context.Context, batch reins.ObserverBatch) error {
	for _, event := range batch.Events {
		fmt.Println(event.Run, event.Seq, event.Type)
	}
	return nil
})

func observedAgent(model reins.ModelBinding) *reins.Agent {
	agent := reins.New(reins.Config{
		Runtime: reins.Options{
			ContextBuilders: map[string]reins.ContextBuilder{"house_rule": addHouseRule},
			Observers:       map[string]reins.Observer{"types": logTypes},
		},
		Context: &reins.ContextSettings{Builder: "house_rule"},
		Model:   model,
		Loop:    coding.Repair(),
	})
	return agent
}

// Structured output and media.

func screenshotMessage(png []byte) reins.Message {
	message := reins.UserBlocks(
		reins.TextBlock("What is wrong on this screen?"),
		reins.ImageFromBytes("image/png", png),
	)
	return message
}

// Artifacts of a call.

var report = reins.NewTool(reins.ToolSpec{
	Name:        "report",
	Description: "Write a long report.",
}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	text := strings.Repeat("One line of the report.\n", 10_000)
	stored, err := reins.ArtifactsFrom(ctx).Put(ctx, reins.ArtifactText, "text/plain", []byte(text))
	if err != nil {
		return reins.ToolResult{}, err
	}
	return reins.ToolResult{Value: map[string]any{"report": stored}}, nil
})

// Changing what a connection serves.

func replaceTool(ctx context.Context, client *reins.Client) error {
	_, err := client.Update(ctx,
		reins.Handlers{Tools: []reins.Tool{fileSize}},
		reins.Withdrawal{Tools: []string{"report"}})
	return err
}

// Script loops.

func patchInACopy(ctx *reins.ScriptContext) (reins.Outcome, error) {
	var answer struct{ Patch string }
	question := map[string]any{"task": ctx.Task()}
	if err := ctx.AskInto("coder", "propose_patch", question, &answer); err != nil {
		return reins.Outcome{}, err
	}
	trial, err := ctx.Trial(answer.Patch) // a copy of the workspace, with the patch
	defer trial.Close()                   // discards the copy, unless trial.Success selected it
	if err != nil {
		return ctx.Blocked("the patch does not apply", map[string]any{"error": err.Error()})
	}
	checked, err := trial.Tool("todos", nil)
	if err != nil {
		return reins.Outcome{}, err
	}
	ctx.Emit("checked", checked.Value)
	if !checked.Evidence[0].Passed {
		return ctx.Blocked("todos left", checked.Value)
	}
	return trial.Success("done")
}

func patchAgent(model reins.ModelBinding) *reins.Agent {
	toolSet := tools.Combine(tools.Editing(), tools.Builtin(tools.Fork, tools.Discard), tools.Host(todos))
	agent := reins.New(reins.Config{
		Model:  model,
		Tools:  toolSet,
		Loop:   reins.HostLoop("patch", reins.Script(patchInACopy)),
		Policy: reins.StaticPolicy(reins.DecisionAllow),
		Grants: tools.Grants(toolSet),
	})
	return agent
}

func fanOut(ctx *reins.ScriptContext) (reins.Outcome, error) {
	_, err := ctx.Spawn(
		reins.ChildSpec{Key: "lexer", Controller: "port_one", Input: map[string]any{"part": "lexer"}},
		reins.ChildSpec{Key: "parser", Controller: "port_one", Input: map[string]any{"part": "parser"}},
	)
	if err != nil {
		return reins.Outcome{}, err
	}
	children, err := ctx.Join() // every child, in the order of the spawns
	if err != nil {
		return reins.Outcome{}, err
	}
	parts := map[string]any{}
	for _, child := range children {
		parts[child.Key] = child.Output
	}
	return ctx.Success(parts)
}

func portOne(ctx *reins.ScriptContext) (reins.Outcome, error) {
	var task struct{ Part string }
	if err := ctx.DecodeTask(&task); err != nil {
		return reins.Outcome{}, err
	}
	return ctx.Success("ported " + task.Part)
}

func fanOutLoop() reins.Loop {
	loop := reins.HostLoop("fan_out", reins.Script(fanOut))
	loop.Serve["port_one"] = reins.Script(portOne)
	return loop
}

// Workers.

func serveRemotely(ctx context.Context, url, tokenFile string, ready func()) error {
	return worker.ServeHTTP(ctx, worker.HTTPOptions{
		Options:   worker.Options{Tools: []reins.Tool{fileSize}},
		URL:       url,
		TokenFile: tokenFile,
		Worker:    "files",
		Ready:     ready,
	})
}

func remoteFiles() map[string]reins.Worker {
	workers := map[string]reins.Worker{"files": reins.RemoteWorker()}
	return workers
}

// HTTP.

func measureOverHTTP(ctx context.Context, url, tokenFile string, task reins.Task) (reins.RunResult, error) {
	token, err := os.ReadFile(tokenFile)
	if err != nil {
		return reins.RunResult{}, err
	}
	client, err := reins.ConnectHTTP(ctx, url, strings.TrimSpace(string(token)), reins.HTTPOptions{
		Worker:      "app",
		Controllers: map[string]reins.Controller{"measure": measure},
		Tools:       []reins.Tool{fileSize},
	})
	if err != nil {
		return reins.RunResult{}, err
	}
	defer client.Close()
	started, err := client.Start(ctx, reins.StartParams{Task: task, Config: reins.RunConfig{
		Controller: reins.Hosted("measure"),
		Tools:      []string{"file_size"},
		Policy:     reins.StaticPolicy(reins.DecisionAllow),
		Grants:     []string{reins.EffectFSRead},
	}})
	if err != nil {
		return reins.RunResult{}, err
	}
	return client.Wait(ctx, started.Run)
}

// Errors.

func explain(err error) string {
	var failure *reins.Error
	switch {
	case errors.As(err, &failure):
		return fmt.Sprint(failure.Code, " ", failure.DataString("reason"), ": ", failure.Message)
	case errors.Is(err, reins.ErrTransport):
		return "no answer of the protocol; whether the operation happened is unknown"
	case errors.Is(err, reins.ErrClosed):
		return "the connection has ended"
	default:
		return err.Error()
	}
}

func TestAModelWithAFallback(t *testing.T) {
	useRuntime(t)
	provider := newProvider(t)
	var mu sync.Mutex
	var asked []string
	first := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body struct{ Model string }
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		mu.Lock()
		asked = append(asked, body.Model)
		mu.Unlock()
		if body.Model != "OTHER" {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusBadRequest)
			fmt.Fprint(w, `{"type":"error","error":{"type":"invalid_request_error","message":"no such model"}}`)
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, anthropicAnswer)
	}))
	defer first.Close()
	t.Setenv("ANTHROPIC_BASE_URL", first.URL)
	t.Setenv("ANTHROPIC_API_KEY", "test-key")
	completed(t, finish(t, reins.New(reins.Config{Model: modelWithFallback(), Loop: coding.Repair()}), reins.Task{Goal: "Say something."}))
	mu.Lock()
	defer mu.Unlock()
	if !slices.Equal(asked, []string{"MODEL", "OTHER"}) || len(provider.requests()) != 0 {
		t.Fatalf("asked %v", asked)
	}
}

func TestMeasuringWithoutAnAgent(t *testing.T) {
	useRuntime(t)
	project, _ := projectOf(t, map[string]string{"app.go": "package a"})
	var result reins.RunResult
	var err error
	output := printed(t, func() { result, err = measureApp(timeout(t), project) })
	if err != nil {
		t.Fatal(err)
	}
	completed(t, result)
	if output != "approve file_size [app.go]\n" || string(result.Output) != `{"messages":null,"size":{"bytes":10}}` {
		t.Fatalf("%q %s", output, result.Output)
	}
}

// The other form of a controller takes messages from the host; the path rules see the paths of a call.
func TestASignalReachesAController(t *testing.T) {
	ctx := timeout(t)
	project, task := projectOf(t, map[string]string{"app.go": "package a"})
	client, _ := connect(t, reins.Options{
		Controllers: map[string]reins.Controller{"measure": measure},
		Tools:       []reins.Tool{fileSize},
		Policies:    map[string]reins.Policy{"gate": askFirst},
	})
	config := reins.RunConfig{
		Controller: reins.Hosted("measure"), Tools: []string{"file_size"},
		Policy: reins.HostPolicy("gate"), Grants: []string{reins.EffectFSRead},
	}
	started, err := client.Start(ctx, reins.StartParams{Task: task, Config: config})
	if err != nil {
		t.Fatal(err)
	}
	waiting, err := client.Wait(ctx, started.Run)
	if err != nil || len(waiting.Pending) != 1 {
		t.Fatalf("%+v %v", waiting, err)
	}
	if _, err := client.Signal(ctx, started.Run, "Hurry."); err != nil {
		t.Fatal(err)
	}
	if _, err := client.Resolve(ctx, started.Run, waiting.Pending[0].ID, reins.Allow()); err != nil {
		t.Fatal(err)
	}
	result, err := client.Wait(ctx, started.Run)
	if err != nil {
		t.Fatal(err)
	}
	var output struct{ Messages []reins.Signal }
	if err := result.DecodeOutput(&output); err != nil || len(output.Messages) != 1 || string(output.Messages[0].Input) != `"Hurry."` {
		t.Fatalf("%s %v", result.Output, err)
	}
	config.Policy = reins.StaticPolicy(reins.DecisionAllow, reins.PolicyRule{Paths: []string{"app.*"}, Decision: reins.DecisionDeny})
	refused, err := client.Start(ctx, reins.StartParams{Task: task, Config: config})
	if err != nil {
		t.Fatal(err)
	}
	if result, err := client.Wait(ctx, refused.Run); err != nil || result.Error == nil || result.Error.Code != reins.CodeDenied {
		t.Fatalf("a path rule for %s: %+v %v", project, result, err)
	}
}

func TestAComposedAgentWithARunIDOfItsOwn(t *testing.T) {
	useRuntime(t)
	ctx := timeout(t)
	project, task := projectOf(t, map[string]string{"app.go": "package a // TODO"})
	agent := composedAgent(t.TempDir(), playing(proposes("app.go", "package a // TODO", "package a"), done))
	defer agent.Close()
	run, err := agent.StartWith(ctx, task, reins.StartOptions{Run: "ticket-4711"})
	if err != nil {
		t.Fatal(err)
	}
	result, err := run.Wait(ctx)
	if err != nil {
		t.Fatal(err)
	}
	completed(t, result)
	_, err = agent.StartWith(ctx, task, reins.StartOptions{Run: "ticket-4711"})
	if told := explain(err); !strings.HasPrefix(told, "conflict run_exists: ") {
		t.Fatalf("a second start: %s", told)
	}
	content, _, err := run.ReadArtifact(ctx, result.Diffs[0].Ref)
	if err != nil {
		t.Fatal(err)
	}
	output := printed(t, func() { err = inspect(content, project) })
	if err != nil || output != "app.go 100644 to 100644\n" {
		t.Fatalf("%q %v", output, err)
	}
	if text := unixText(t, filepath.Join(project, "app.go")); text != "package a // TODO\n" {
		t.Fatalf("checking wrote %q", text)
	}
	if err := agent.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := run.Result(ctx); explain(err) != "the connection has ended" {
		t.Fatalf("after closing: %v", err)
	}
}

func TestAContextBuilderAndAnObserver(t *testing.T) {
	useRuntime(t)
	var system string
	model := reins.ServedModel("scripted", reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
		chat, err := call.Chat()
		system = chat.System
		return done, err
	}))
	output := printed(t, func() {
		agent := observedAgent(model)
		defer agent.Close()
		ctx := timeout(t)
		run, err := agent.Start(ctx, reins.Task{Goal: "Say something."})
		if err != nil {
			t.Error(err)
			return
		}
		if result, err := run.Wait(ctx); err != nil || result.Status != reins.StatusCompleted {
			t.Errorf("%+v %v", result, err)
		}
		// The batches come after the events were committed.
		for range 200 {
			content, err := os.ReadFile(os.Stdout.Name())
			if err != nil || strings.Contains(string(content), " run.completed\n") {
				return
			}
			time.Sleep(20 * time.Millisecond)
		}
	})
	if !strings.HasSuffix(system, "\n\n"+houseRule) || !strings.Contains(output, " run.completed\n") {
		t.Fatalf("system %q\n%s", system, output)
	}
}

func TestAMessageWithAnImage(t *testing.T) {
	encoded, err := json.Marshal(screenshotMessage([]byte("png")))
	want := fmt.Sprintf(`{"content":[{"text":"What is wrong on this screen?","type":"text"},`+
		`{"source":{"data":%q,"media_type":"image/png","type":"base64"},"type":"image"}],"role":"user"}`,
		base64.StdEncoding.EncodeToString([]byte("png")))
	var got, expected any
	if err != nil || json.Unmarshal(encoded, &got) != nil || json.Unmarshal([]byte(want), &expected) != nil ||
		fmt.Sprint(got) != fmt.Sprint(expected) {
		t.Fatalf("%s %v", encoded, err)
	}
}

func TestStoringAnArtifactAndReplacingItsTool(t *testing.T) {
	ctx := timeout(t)
	once := func(tool string, args map[string]any) reins.Controller {
		return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			outcome, err := ctx.Tool(tool, args)
			if err != nil {
				return reins.Outcome{}, err
			}
			return ctx.Success(outcome.Value)
		})
	}
	client, _ := connect(t, reins.Options{
		Tools: []reins.Tool{report},
		Controllers: map[string]reins.Controller{
			"report": once("report", nil), "size": once("file_size", map[string]any{"path": "app.go"}),
		},
	})
	_, task := projectOf(t, map[string]string{"app.go": "package a"})
	start := func(name, tool string) (reins.RunResult, error) {
		started, err := client.Start(ctx, reins.StartParams{Task: task, Config: reins.RunConfig{
			Controller: reins.Hosted(name), Tools: []string{tool},
			Policy: reins.StaticPolicy(reins.DecisionAllow), Grants: []string{reins.EffectFSRead},
		}})
		if err != nil {
			return reins.RunResult{}, err
		}
		return client.Wait(ctx, started.Run)
	}
	result, err := start("report", "report")
	if err != nil {
		t.Fatal(err)
	}
	completed(t, result)
	var output struct{ Report reins.ArtifactRef }
	if err := result.DecodeOutput(&output); err != nil {
		t.Fatal(err)
	}
	content, stored, err := client.ReadArtifact(ctx, result.Run, output.Report.Ref)
	if err != nil || len(content) != 240_000 || stored.MediaType != "text/plain" {
		t.Fatalf("%d bytes, %+v, %v", len(content), stored, err)
	}
	if _, err := start("size", "file_size"); err == nil {
		t.Fatal("a tool nobody serves")
	}
	if err := replaceTool(ctx, client); err != nil {
		t.Fatal(err)
	}
	if result, err := start("size", "file_size"); err != nil || string(result.Output) != `{"bytes":10}` {
		t.Fatalf("%+v %v", result, err)
	}
	if _, err := start("report", "report"); err == nil {
		t.Fatal("a tool that was withdrawn")
	}
}

func TestAPatchInACopy(t *testing.T) {
	useRuntime(t)
	project, task := projectOf(t, map[string]string{"app.go": "package a // TODO"})
	answer := func(before, after string) reins.ModelBinding {
		args, err := json.Marshal(map[string]string{"patch": patchOf("app.go", before, after)})
		if err != nil {
			t.Fatal(err)
		}
		return playing(reins.ChatOutput{
			ToolCalls: []reins.ProposedCall{{ID: "patch", Name: "propose_patch", Args: args}}, Stop: reins.StopToolCalls,
		})
	}
	result := finish(t, patchAgent(answer("package a // TODO", "package a")), task)
	completed(t, result)
	if string(result.Output) != `"done"` || len(result.Diffs) != 1 || result.Diffs[0].Files[0].Path != "app.go" {
		t.Fatalf("%+v", result)
	}
	for problem, model := range map[string]reins.ModelBinding{
		"todos left":               answer("package a // TODO", "package b // TODO"),
		"the patch does not apply": answer("package c", "package d"),
	} {
		if result := finish(t, patchAgent(model), task); result.Error == nil || result.Error.Code != reins.CodeBlocked || result.Error.Message != problem {
			t.Fatalf("%s: %+v", problem, result.Error)
		}
	}
	if text := unixText(t, filepath.Join(project, "app.go")); text != "package a // TODO\n" {
		t.Fatalf("the project changed: %q", text)
	}
}

func TestAFanOut(t *testing.T) {
	useRuntime(t)
	result := finish(t, reins.New(reins.Config{Loop: fanOutLoop()}), reins.Task{Goal: "Port it."})
	completed(t, result)
	if string(result.Output) != `{"lexer":"ported lexer","parser":"ported parser"}` {
		t.Fatalf("output %s", result.Output)
	}
}

func TestServingAndMeasuringOverHTTP(t *testing.T) {
	useRuntime(t)
	dir := t.TempDir()
	server, err := httpruntime.Start(httpruntime.Options{
		Runtime: runtimePath, Dir: dir, Principals: []httpruntime.Principal{
			{Name: "app", Host: true, Workers: []string{"app"}}, {Name: "files", Workers: []string{"files"}},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = server.Stop() })
	ctx := timeout(t)
	_, task := projectOf(t, map[string]string{"app.go": "package a"})
	result, err := measureOverHTTP(ctx, server.Endpoint, filepath.Join(dir, "app.token"), task)
	if err != nil {
		t.Fatal(err)
	}
	completed(t, result)

	// The same tool, served by another program.
	serving, stop := context.WithCancel(ctx)
	defer stop()
	ready, stopped := make(chan struct{}), make(chan error, 1)
	go func() {
		stopped <- serveRemotely(serving, server.Endpoint, filepath.Join(dir, "files.token"), func() { close(ready) })
	}()
	select {
	case <-ready:
	case err := <-stopped:
		t.Fatal(err)
	}
	client, err := reins.ConnectHTTP(ctx, server.Endpoint, server.Tokens["app"], reins.HTTPOptions{Worker: "app"})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	result = finish(t, reins.New(reins.Config{
		Client: client, Loop: reins.HostLoop("measure", measure), Workers: remoteFiles(), Tools: tools.Builtin("file_size"),
		Policy: reins.StaticPolicy(reins.DecisionAllow), Grants: []string{reins.EffectFSRead},
	}), task)
	completed(t, result)
	stop()
	if err := <-stopped; err != nil {
		t.Fatal(err)
	}
}
