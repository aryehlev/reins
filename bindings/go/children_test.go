package reins_test

// Child runs of script controllers against the real runtime (sections 6.8.9 and 10.11), over a pipe
// and over HTTP: a parent script spawns two script children that each ask the host for an input,
// joins them and finishes with their answers. A second test kills the runtime while the parent
// waits in its join and continues on a new runtime process on the same SQLite store, where the
// parent's journal is replayed by a new script controller.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// askerScript asks the host the prompt that is its task and finishes with {prompt, answer}.
func askerScript() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		var prompt string
		if err := ctx.DecodeTask(&prompt); err != nil {
			return reins.Outcome{}, err
		}
		answer, err := ctx.Input(prompt)
		if err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(map[string]any{"prompt": prompt, "answer": answer})
	})
}

// fanOutScript spawns the children a and b (controller asker), joins every child and finishes
// with the run IDs the spawn returned and, by key, the run, status and output each join result
// carries.
func fanOutScript() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		spawned, err := ctx.Spawn(
			reins.ChildSpec{Key: "a", Controller: "asker", Input: "first?"},
			reins.ChildSpec{Key: "b", Controller: "asker", Input: "second?"},
		)
		if err != nil {
			return reins.Outcome{}, err
		}
		runs := map[string]string{}
		for _, child := range spawned {
			runs[child.Key] = child.Run
		}
		joined, err := ctx.Join()
		if err != nil {
			return reins.Outcome{}, err
		}
		results := map[string]any{}
		for _, child := range joined {
			results[child.Key] = map[string]any{"run": child.Run, "status": child.Status, "output": child.Output}
		}
		return ctx.Success(map[string]any{"spawned": runs, "joined": results})
	})
}

// childScripts are the controllers of a host that serves the fan-out parent and its children.
func childScripts() map[string]reins.Controller {
	return map[string]reins.Controller{"fan": fanOutScript(), "asker": askerScript()}
}

// childHost is a runtime that serves the scripts of childScripts over a pipe or over HTTP, on a
// SQLite store, and can be killed and started again on that store.
type childHost struct {
	client *reins.Client
	// restart kills the runtime process and starts a new one on the same store and state
	// directory. It returns the client to use from then on.
	restart func() *reins.Client
}

func pipeChildHost(t *testing.T) childHost {
	t.Helper()
	dir := t.TempDir()
	options := func() reins.Options {
		// New controllers for each process: the second one knows only what the journal holds.
		return reins.Options{Args: durable(dir, "--lease-ms", "500"), Controllers: childScripts()}
	}
	first, _ := connect(t, options())
	return childHost{client: first, restart: func() *reins.Client {
		if err := first.Kill(); err != nil {
			t.Fatal(err)
		}
		second, _ := connect(t, options())
		return second
	}}
}

func httpChildHost(t *testing.T) childHost {
	t.Helper()
	dir := t.TempDir()
	server := startHTTP(t, map[string]any{"lease_ms": 1000, "heartbeat_ms": 200},
		durable(dir, "--lease-ms", "500")...)
	client, _ := connectHTTP(t, server, reins.HTTPOptions{
		Controllers: childScripts(),
		Worker:      "go-host",
		// Reconnections wait for the runtime to come back after a restart.
		ReconnectTimeout: 30 * time.Second,
	})
	return childHost{client: client, restart: func() *reins.Client {
		server.Kill()
		if err := server.Restart("--recover"); err != nil {
			t.Fatal(err)
		}
		return client
	}}
}

var childHosts = []struct {
	name  string
	start func(t *testing.T) childHost
}{
	{"pipes", pipeChildHost},
	{"http", httpChildHost},
}

// awaitEvent reads the durable events of run until one matches and returns it.
func awaitEvent(t *testing.T, ctx context.Context, client *reins.Client, run string, match func(reins.Event) bool) reins.Event {
	t.Helper()
	after := int64(0)
	for {
		page, err := client.EventsPage(ctx, run, after, reins.Limit(1000), reins.Wait(time.Second))
		if err != nil {
			t.Fatalf("events of %s: %v", run, err)
		}
		for _, event := range page.Events {
			if match(event) {
				return event
			}
		}
		after = page.Next
		if page.Done {
			t.Fatalf("%s ended without the event", run)
		}
	}
}

// childOf is the run ID of the child with key, from the parent's child.started event.
func childOf(t *testing.T, ctx context.Context, client *reins.Client, parent, key string) string {
	t.Helper()
	event := awaitEvent(t, ctx, client, parent, func(event reins.Event) bool {
		if event.Type != reins.EventChildStarted {
			return false
		}
		decoded, err := event.Decode()
		return err == nil && decoded.(*reins.ChildStarted).Key == key
	})
	decoded, _ := event.Decode()
	return decoded.(*reins.ChildStarted).Child
}

// decidedJoin matches the parent's step.decided of its join.
func decidedJoin(event reins.Event) bool {
	if event.Type != reins.EventStepDecided {
		return false
	}
	decoded, err := event.Decode()
	return err == nil && decoded.(*reins.StepDecided).Action.Type == "join"
}

// awaitInput waits until the child asks for its input and returns the request's ID.
func awaitInput(t *testing.T, ctx context.Context, client *reins.Client, child, prompt string) string {
	t.Helper()
	waiting, err := client.Wait(ctx, child)
	if err != nil {
		t.Fatal(err)
	}
	if waiting.Status != reins.StatusAwaitingInput || len(waiting.Pending) != 1 ||
		waiting.Pending[0].Kind != "input" || waiting.Pending[0].Prompt != prompt {
		t.Fatalf("the child %s: %+v", child, waiting)
	}
	return waiting.Pending[0].ID
}

// checkFanOut checks the parent's output: the spawn's and the join's run IDs are the children's,
// and each child completed with the host's answer.
func checkFanOut(t *testing.T, output json.RawMessage, children map[string]string, answers map[string]string) {
	t.Helper()
	var decoded struct {
		Spawned map[string]string `json:"spawned"`
		Joined  map[string]struct {
			Run    string          `json:"run"`
			Status reins.Status    `json:"status"`
			Output json.RawMessage `json:"output"`
		} `json:"joined"`
	}
	if err := json.Unmarshal(output, &decoded); err != nil {
		t.Fatalf("the parent's output %s: %v", output, err)
	}
	prompts := map[string]string{"a": "first?", "b": "second?"}
	for key, run := range children {
		joined := decoded.Joined[key]
		want := fmt.Sprintf(`{"answer":%q,"prompt":%q}`, answers[key], prompts[key])
		if decoded.Spawned[key] != run || joined.Run != run || joined.Status != reins.StatusCompleted ||
			canonical(t, joined.Output) != want {
			t.Fatalf("the child %s (%s) in the parent's output %s", key, run, output)
		}
	}
	if len(decoded.Spawned) != 2 || len(decoded.Joined) != 2 {
		t.Fatalf("the parent's output %s", output)
	}
}

func canonical(t *testing.T, value json.RawMessage) string {
	t.Helper()
	var decoded any
	if err := json.Unmarshal(value, &decoded); err != nil {
		t.Fatalf("%s: %v", value, err)
	}
	data, err := json.Marshal(decoded)
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

// TestScriptChildRunsEndToEnd runs a parent script that spawns two script children and joins
// them, on a runtime over a pipe and over HTTP. With max_concurrency 1 the second child waits
// for a slot until the first ends, so the order is exact.
func TestScriptChildRunsEndToEnd(t *testing.T) {
	for _, transport := range childHosts {
		t.Run(transport.name, func(t *testing.T) {
			host := transport.start(t)
			client := host.client
			if !client.HasCapability(reins.CapChildren) {
				t.Fatalf("children is not negotiated: %v", client.Capabilities())
			}
			ctx := timeout(t)
			snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{
				Controller: reins.Hosted("fan"),
				Budget:     &reins.Budget{MaxConcurrency: 1},
			}})
			if err != nil {
				t.Fatal(err)
			}
			parent := snapshot.Run
			a := childOf(t, ctx, client, parent, "a")
			b := childOf(t, ctx, client, parent, "b")
			if a == b || a == parent || b == parent {
				t.Fatalf("the child run IDs %q and %q of %q", a, b, parent)
			}
			requestA := awaitInput(t, ctx, client, a, "first?")
			// b was created but waits for a slot: it has decided nothing and is still running.
			waitingB, _, err := client.Events(ctx, b, 0)
			if err != nil {
				t.Fatal(err)
			}
			if fmt.Sprint(types(waitingB)) != "[run.started]" {
				t.Fatalf("the waiting child's log: %v", types(waitingB))
			}
			started, err := waitingB[0].Decode()
			if err != nil || started.(*reins.RunStarted).Parent != parent || started.(*reins.RunStarted).Controller != "asker" {
				t.Fatalf("the child's run.started: %s %v", waitingB[0].Raw, err)
			}
			if result, err := client.Result(ctx, b); err != nil || result.Status != reins.StatusRunning || len(result.Pending) != 0 {
				t.Fatalf("the waiting child's result: %+v %v", result, err)
			}
			if result, err := client.Result(ctx, parent); err != nil || result.Status != reins.StatusRunning || len(result.Pending) != 0 {
				t.Fatalf("the parent waits in its join with no request of its own: %+v %v", result, err)
			}
			if _, err := client.Resolve(ctx, a, requestA, reins.Value("one")); err != nil {
				t.Fatal(err)
			}
			requestB := awaitInput(t, ctx, client, b, "second?")
			if _, err := client.Resolve(ctx, b, requestB, reins.Value("two")); err != nil {
				t.Fatal(err)
			}
			result, err := client.Wait(ctx, parent)
			if err != nil || result.Status != reins.StatusCompleted {
				t.Fatalf("the parent: %+v %v", result, err)
			}
			children := map[string]string{"a": a, "b": b}
			checkFanOut(t, result.Output, children, map[string]string{"a": "one", "b": "two"})
			events, _, err := client.Events(ctx, parent, 0, reins.Limit(1000))
			if err != nil {
				t.Fatal(err)
			}
			want := "[run.started step.decided child.started child.started step.decided child.finished child.finished step.decided run.completed]"
			if fmt.Sprint(types(events)) != want {
				t.Fatalf("the parent's log: %v", types(events))
			}
			for key, child := range children {
				childResult, err := client.Result(ctx, child)
				if err != nil || childResult.Status != reins.StatusCompleted {
					t.Fatalf("the child %s: %+v %v", key, childResult, err)
				}
			}
		})
	}
}

// TestScriptChildRunsSurviveARestart kills the runtime while the parent waits in its join and
// both children wait for inputs. A new runtime process on the same store continues the tree:
// each child was created once, and the parent's script, a new controller in the pipe case,
// replays its journal (the spawn entry) when the join ends.
func TestScriptChildRunsSurviveARestart(t *testing.T) {
	for _, transport := range childHosts {
		t.Run(transport.name, func(t *testing.T) {
			host := transport.start(t)
			client := host.client
			ctx := timeout(t)
			snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{
				Controller: reins.Hosted("fan"),
				Budget:     &reins.Budget{MaxConcurrency: 2},
			}})
			if err != nil {
				t.Fatal(err)
			}
			parent := snapshot.Run
			a := childOf(t, ctx, client, parent, "a")
			b := childOf(t, ctx, client, parent, "b")
			awaitEvent(t, ctx, client, parent, decidedJoin)
			requestA := awaitInput(t, ctx, client, a, "first?")
			requestB := awaitInput(t, ctx, client, b, "second?")

			client = host.restart()
			// Until the dead process's lease lapses a resume fails with run_owned.
			for _, run := range []string{parent, a, b} {
				resumeOwned(t, ctx, client, run)
			}
			if _, err := client.Resolve(ctx, a, requestA, reins.Value("after")); err != nil {
				t.Fatal(err)
			}
			if _, err := client.Resolve(ctx, b, requestB, reins.Value("restart")); err != nil {
				t.Fatal(err)
			}
			result, err := client.Wait(ctx, parent)
			if err != nil || result.Status != reins.StatusCompleted {
				t.Fatalf("the parent: %+v %v", result, err)
			}
			checkFanOut(t, result.Output, map[string]string{"a": a, "b": b}, map[string]string{"a": "after", "b": "restart"})
			events, _, err := client.Events(ctx, parent, 0, reins.Limit(1000))
			if err != nil {
				t.Fatal(err)
			}
			if count(events, reins.EventChildStarted) != 2 || count(events, reins.EventChildFinished) != 2 ||
				count(events, reins.EventStepDecided) != 3 || events[len(events)-1].Type != reins.EventRunCompleted {
				t.Fatalf("the parent's log: %v", types(events))
			}
		})
	}
}

// resumeOwned resumes run, retrying while the killed process's lease holds it.
func resumeOwned(t *testing.T, ctx context.Context, client *reins.Client, run string) {
	t.Helper()
	for {
		_, err := client.Resume(ctx, run)
		var failure *reins.Error
		if errors.As(err, &failure) && failure.Code == reins.CodeConflict && failure.DataString("reason") == "run_owned" {
			select {
			case <-time.After(100 * time.Millisecond):
				continue
			case <-ctx.Done():
				t.Fatalf("the lease of %s never lapsed", run)
			}
		}
		if err != nil {
			t.Fatalf("resume %s: %v", run, err)
		}
		return
	}
}

// needPython skips a test whose MCP fixture server the runtime starts with python3 when python3
// is missing.
func needPython(t *testing.T) {
	t.Helper()
	needRuntime(t)
	if _, err := exec.LookPath("python3"); err != nil {
		t.Skip("python3 is not installed: the MCP fixture server cannot run")
	}
}

// writeSettings writes a runtime settings file into dir and returns its path.
func writeSettings(t *testing.T, dir string, settings map[string]any) string {
	t.Helper()
	data, err := json.Marshal(settings)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "settings.json")
	if err := os.WriteFile(path, data, 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

// messageText is the text of a chat message, plain or in text blocks.
func messageText(message reins.Message) string {
	text := message.Text
	for _, block := range message.Blocks {
		text += block.Text
	}
	return text
}

// mcpFixture is the MCP fixture server of reins-mcp, which the runtime starts with python3.
func mcpFixture(t *testing.T) string {
	t.Helper()
	path, err := filepath.Abs(filepath.Join("..", "..", "adapters", "mcp", "tests", "fixtures", "mcp_server.py"))
	if err != nil {
		t.Fatal(err)
	}
	return path
}

// TestScriptMCPCallThroughTheRuntime runs MCPCall against the runtime's MCP wiring (section
// 6.8.8): the fixture server's ask_name asks for a form elicitation, which the script turns into
// an input the host answers, and its summarize asks for sampling, which the script turns into a
// model action on the role of the settings, served by this host. Both answers reach the server
// through the companion tool mcp.fx.
func TestScriptMCPCallThroughTheRuntime(t *testing.T) {
	needPython(t)
	dir := t.TempDir()
	settings := writeSettings(t, dir, map[string]any{"mcp": map[string]any{
		"stop_ms": 500,
		"servers": map[string]any{"fx": map[string]any{
			"command":     []string{"python3", mcpFixture(t), "--input"},
			"effects":     []string{},
			"elicitation": true,
			"sampling":    map[string]any{"role": "helper"},
		}},
	}})
	var mu sync.Mutex
	var asked []reins.ChatRequest
	model := reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
		var request reins.ChatRequest
		if err := json.Unmarshal(call.Args, &request); err != nil {
			return nil, err
		}
		mu.Lock()
		asked = append(asked, request)
		mu.Unlock()
		return reins.ChatOutput{Text: "Short.", Stop: reins.StopEnd}, nil
	})
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		name, err := ctx.MCPCall("fx", "ask_name", map[string]any{})
		if err != nil {
			return reins.Outcome{}, err
		}
		summary, err := ctx.MCPCall("fx", "summarize", map[string]any{"text": "the text"})
		if err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(map[string]any{"name": name.Value, "summary": summary.Value})
	})
	client, _ := connect(t, reins.Options{
		Args:        []string{"--settings", settings},
		Controllers: map[string]reins.Controller{"script": script},
		Models:      map[string]reins.Model{"talker": model},
	})
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Hosted("script"),
		Tools:      []string{"mcp.fx.ask_name", "mcp.fx.summarize", "mcp.fx"},
		Models:     map[string]reins.ModelBinding{"helper": {Provider: "talker"}},
		Grants:     []string{"net", "model"},
		Policy:     reins.StaticPolicy(reins.DecisionAllow),
	}})
	if err != nil {
		t.Fatal(err)
	}
	waiting, err := client.Wait(ctx, snapshot.Run)
	if err != nil || waiting.Status != reins.StatusAwaitingInput || len(waiting.Pending) != 1 ||
		waiting.Pending[0].Prompt != "The MCP server fx asks: What is your name?" {
		t.Fatalf("the elicitation: %+v %v", waiting, err)
	}
	answer := map[string]any{"action": "accept", "content": map[string]any{"name": "Ada"}}
	if _, err := client.Resolve(ctx, snapshot.Run, waiting.Pending[0].ID, reins.Value(answer)); err != nil {
		t.Fatal(err)
	}
	result, err := client.Wait(ctx, snapshot.Run)
	if err != nil || result.Status != reins.StatusCompleted {
		t.Fatalf("the run: %+v %v", result, err)
	}
	var output struct {
		Name    struct{ Content []struct{ Text string } } `json:"name"`
		Summary struct{ Content []struct{ Text string } } `json:"summary"`
	}
	if err := json.Unmarshal(result.Output, &output); err != nil || len(output.Name.Content) != 1 || len(output.Summary.Content) != 1 {
		t.Fatalf("the output %s: %v", result.Output, err)
	}
	if output.Name.Content[0].Text != "hello Ada" {
		t.Fatalf("the elicitation's result: %s", result.Output)
	}
	var sampled struct {
		Content struct{ Text string } `json:"content"`
	}
	if err := json.Unmarshal([]byte(output.Summary.Content[0].Text), &sampled); err != nil || sampled.Content.Text != "Short." {
		t.Fatalf("the sampling result: %s %v", result.Output, err)
	}
	mu.Lock()
	defer mu.Unlock()
	if len(asked) != 1 || len(asked[0].Messages) != 1 || !strings.Contains(messageText(asked[0].Messages[0]), "Summarize: the text") {
		t.Fatalf("the model was asked %+v", asked)
	}
	events, _, err := client.Events(ctx, snapshot.Run, 0, reins.Limit(1000))
	if err != nil {
		t.Fatal(err)
	}
	failed, companion := 0, 0
	for _, event := range events {
		decoded, err := event.Decode()
		if err != nil {
			t.Fatal(err)
		}
		switch typed := decoded.(type) {
		case *reins.ToolFailed:
			if typed.Error.DataString("reason") == "input_required" && strings.HasPrefix(typed.Tool, "mcp.fx.") {
				failed++
			}
		case *reins.ToolCompleted:
			if typed.Tool == "mcp.fx" {
				companion++
			}
		}
	}
	if failed != 2 || companion != 2 {
		t.Fatalf("input_required failures %d, companion calls %d: %v", failed, companion, types(events))
	}
}
