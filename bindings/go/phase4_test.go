package reins_test

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/tools"
)

// The tests of this file play protocol revision 1.4 (run information, per-controller
// capabilities, provide and the remote worker's update, served context builders and observers,
// artifacts of host-served tools, media and structured requests, Trial and Ask) end to end
// against the runtime built from the tree, over pipes (Connect) and over HTTP (ConnectHTTP
// serving as the remote worker go-host).

var transports = []string{"pipes", "http"}

// serveOn connects a client that serves what opts serve over the transport.
func serveOn(t *testing.T, transport string, opts reins.Options) *reins.Client {
	t.Helper()
	if transport == "pipes" {
		client, _ := connect(t, opts)
		return client
	}
	server := startHTTP(t, nil)
	client, _ := connectHTTP(t, server, reins.HTTPOptions{
		Capabilities:    opts.Capabilities,
		Controllers:     opts.Controllers,
		Tools:           opts.Tools,
		Models:          opts.Models,
		Policies:        opts.Policies,
		ContextBuilders: opts.ContextBuilders,
		Observers:       opts.Observers,
		Worker:          "go-host",
	})
	return client
}

// declares is a controller that declares the capabilities it handles.
type declares struct {
	reins.ControllerFunc
	capabilities []string
}

func (d declares) Capabilities() []string { return d.capabilities }

// featuredModel is a model that declares its chat features.
type featuredModel struct {
	reins.ModelFunc
	features []reins.ChatFeature
}

func (m featuredModel) Features() []reins.ChatFeature { return m.features }

var noteTool = reins.NewTool(reins.ToolSpec{
	Name: "note", Description: "Records a note.", InputSchema: map[string]any{"type": "object"}, Idempotent: true,
}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
	return reins.ToolResult{Value: map[string]any{"noted": json.RawMessage(call.Args)}}, nil
})

// steeringAsker asks for input, then finishes with what finish makes of the request with the response.
func steeringAsker(capabilities []string, finish func(call reins.DecideCall) map[string]any) declares {
	return declares{capabilities: capabilities, ControllerFunc: func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		if call.Event.Type == reins.EventTypeStart {
			return reins.Decision{Action: reins.AskInput("Steer?", nil)}, nil
		}
		return reins.Decision{Action: reins.Finish(finish(call))}, nil
	}}
}

func outputOf(t *testing.T, result reins.RunResult) map[string]any {
	t.Helper()
	if result.Status != reins.StatusCompleted {
		t.Fatalf("the run ended %s: %+v", result.Status, result.Error)
	}
	var output map[string]any
	if err := json.Unmarshal(result.Output, &output); err != nil {
		t.Fatalf("the output %s: %v", result.Output, err)
	}
	return output
}

// G3 and run_info: each controller's runs are governed by its own capability set, base ∪
// (declared ∩ the connection's); a controller that declares run_info sees the run information,
// one that does not, none; a signal to the run of a controller that does not declare signal is
// unsupported_capability.
func TestPerControllerCapabilitiesAndRunInfo(t *testing.T) {
	for _, transport := range transports {
		t.Run(transport, func(t *testing.T) {
			steer := steeringAsker([]string{reins.CapInput, reins.CapSignal, reins.CapRunInfo}, func(call reins.DecideCall) map[string]any {
				signals := []string{}
				for _, signal := range call.Signals {
					var text string
					_ = json.Unmarshal(signal.Input, &text)
					signals = append(signals, text)
				}
				var options any
				_ = call.RunInfo.DecodeOptions(&options)
				return map[string]any{"signals": signals, "tools": call.RunInfo.ToolNames(), "options": options}
			})
			plain := steeringAsker([]string{reins.CapInput}, func(call reins.DecideCall) map[string]any {
				return map[string]any{"run_info": call.RunInfo != nil, "signals": len(call.Signals)}
			})
			client := serveOn(t, transport, reins.Options{
				Capabilities: []string{reins.CapModel, reins.CapTool, reins.CapFinish, reins.CapFail, reins.CapInput,
					reins.CapSignal, reins.CapRunInfo, reins.CapProvide},
				Controllers: map[string]reins.Controller{"steer": steer, "plain": plain},
				Tools:       []reins.Tool{noteTool},
			})
			if got := client.ControllerCapabilities("plain"); !reflect.DeepEqual(got, []string{"model", "tool", "finish", "fail", "input"}) {
				t.Fatalf("the capabilities of plain: %v", got)
			}
			if got := client.ControllerCapabilities("steer"); !slices.Contains(got, reins.CapSignal) || !slices.Contains(got, reins.CapRunInfo) {
				t.Fatalf("the capabilities of steer: %v", got)
			}
			ctx := timeout(t)
			config := func(controller string) reins.RunConfig {
				return reins.RunConfig{
					Controller: reins.ControllerSpec{Kind: "host", Name: controller, Options: map[string]any{"attempts": 2}},
					Tools:      []string{"note"},
					Policy:     reins.StaticPolicy(reins.DecisionAllow),
				}
			}
			for _, name := range []string{"steer", "plain"} {
				if _, err := client.Start(ctx, reins.StartParams{Run: name, Config: config(name)}); err != nil {
					t.Fatalf("start %s: %v", name, err)
				}
				waiting, err := client.Wait(ctx, name)
				if err != nil || waiting.Status != reins.StatusAwaitingInput || len(waiting.Pending) != 1 {
					t.Fatalf("%s: %+v %v", name, waiting, err)
				}
				_, err = client.Signal(ctx, name, "left")
				var failure *reins.Error
				switch {
				case name == "steer" && err != nil:
					t.Fatalf("a signal to steer: %v", err)
				case name == "plain" && (!errors.As(err, &failure) || failure.Code != reins.CodeUnsupportedCapability || failure.DataString("capability") != reins.CapSignal):
					t.Fatalf("a signal to plain: %v, want unsupported_capability (signal)", err)
				}
				if _, err := client.Resolve(ctx, name, waiting.Pending[0].ID, reins.Value(true)); err != nil {
					t.Fatal(err)
				}
			}
			steerResult, err := client.Wait(ctx, "steer")
			if err != nil {
				t.Fatal(err)
			}
			if got := outputOf(t, steerResult); !reflect.DeepEqual(got, map[string]any{
				"signals": []any{"left"}, "tools": []any{"note"}, "options": map[string]any{"attempts": float64(2)},
			}) {
				t.Fatalf("steer's output %v", got)
			}
			plainResult, err := client.Wait(ctx, "plain")
			if err != nil {
				t.Fatal(err)
			}
			if got := outputOf(t, plainResult); !reflect.DeepEqual(got, map[string]any{"run_info": false, "signals": float64(0)}) {
				t.Fatalf("plain's output %v", got)
			}
		})
	}
}

// G2 and the remote worker's update: Update adds a tool and a controller that the runtime did
// not know, a run sees them, and a withdrawn tool makes the configuration that names it
// invalid. An Agent given a client that does not serve its loop provides it with Update.
func TestUpdateAddsAndWithdraws(t *testing.T) {
	for _, transport := range transports {
		t.Run(transport, func(t *testing.T) {
			added := reins.NewTool(reins.ToolSpec{
				Name: "added", Description: "Added later.", InputSchema: map[string]any{"type": "object"}, Idempotent: true,
			}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
				return reins.ToolResult{Value: map[string]any{"added": true}}, nil
			})
			late := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
				result, err := ctx.Tool("added", map[string]any{})
				if err != nil {
					return reins.Outcome{}, err
				}
				return ctx.Success(result.Value)
			})
			client := serveOn(t, transport, reins.Options{Tools: []reins.Tool{noteTool}})
			ctx := timeout(t)
			config := reins.RunConfig{Controller: reins.Hosted("late"), Tools: []string{"added"}, Policy: reins.StaticPolicy(reins.DecisionAllow)}
			if _, err := client.Start(ctx, reins.StartParams{Run: "before", Config: config}); !reins.IsCode(err, reins.CodeValidationFailed) {
				t.Fatalf("a run of what is not served yet: %v", err)
			}
			names, err := client.Update(ctx, reins.Handlers{
				Controllers: map[string]reins.Controller{"late": late},
				Tools:       []reins.Tool{added},
			}, reins.Withdrawal{})
			if err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(names.Tools, []string{"added", "note"}) || !reflect.DeepEqual(names.Controllers, []string{"late"}) {
				t.Fatalf("provided %+v", names)
			}
			if _, err := client.Start(ctx, reins.StartParams{Run: "after", Config: config}); err != nil {
				t.Fatal(err)
			}
			result, err := client.Wait(ctx, "after")
			if err != nil {
				t.Fatal(err)
			}
			if got := outputOf(t, result); got["added"] != true {
				t.Fatalf("output %v", got)
			}
			// A name both added and withdrawn is refused before anything is sent.
			if _, err := client.Update(ctx, reins.Handlers{Tools: []reins.Tool{added}}, reins.Withdrawal{Tools: []string{"added"}}); !reins.IsCode(err, reins.CodeInvalidMessage) {
				t.Fatalf("added and withdrawn: %v", err)
			}
			names, err = client.Update(ctx, reins.Handlers{}, reins.Withdrawal{Tools: []string{"added"}})
			if err != nil || !reflect.DeepEqual(names.Tools, []string{"note"}) {
				t.Fatalf("after the withdrawal %+v %v", names, err)
			}
			if _, err := client.Start(ctx, reins.StartParams{Run: "withdrawn", Config: config}); !reins.IsCode(err, reins.CodeValidationFailed) {
				t.Fatalf("a run of a withdrawn tool: %v", err)
			}
			// G2: the agent provides its loop's controller on the client it was given.
			agent := reins.New(reins.Config{Client: client, Loop: reins.HostLoop("finisher", finisher)})
			run, err := agent.Start(ctx, reins.Task{Goal: "echo"})
			if err != nil {
				t.Fatalf("an agent on a given client: %v", err)
			}
			if finished, err := run.Wait(ctx); err != nil || finished.Status != reins.StatusCompleted {
				t.Fatalf("%+v %v", finished, err)
			}
			if err := agent.Close(); err != nil || client.Err() != nil {
				t.Fatalf("the agent closed the client: %v %v", err, client.Err())
			}
		})
	}
}

// P8: a context builder the host serves assembles the input of a model call, and an observer the
// host serves receives the run's committed events, redacted.
func TestServedContextBuilderAndObserver(t *testing.T) {
	for _, transport := range transports {
		t.Run(transport, func(t *testing.T) {
			type built struct {
				role      string
				options   string
				maxTokens int64
			}
			builds := make(chan built, 4)
			builder := reins.ContextBuilderFunc(func(ctx context.Context, request reins.ContextRequest) (reins.ContextValue, error) {
				builds <- built{role: request.Role, options: string(request.Options), maxTokens: request.MaxTokens}
				chat, err := request.Chat()
				if err != nil {
					return reins.ContextValue{}, err
				}
				chat.Messages = append([]reins.Message{reins.UserText("Notes: keep it short.")}, chat.Messages...)
				return reins.ContextValue{Args: chat, Items: []reins.ContextItem{{Source: "rule", Ref: "notes", Bytes: 21, Selected: true}}}, nil
			})
			var mu sync.Mutex
			var observed []reins.Event
			changed := make(chan struct{}, 1)
			observer := reins.ObserverFunc(func(ctx context.Context, batch reins.ObserverBatch) error {
				mu.Lock()
				observed = append(observed, batch.Events...)
				mu.Unlock()
				select {
				case changed <- struct{}{}:
				default:
				}
				return nil
			})
			model := reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, _ func(any)) (any, error) {
				chat, err := call.Chat()
				if err != nil || len(chat.Messages) == 0 {
					return nil, errors.New("no messages")
				}
				return reins.ChatOutput{Text: chat.Messages[0].Text, Stop: reins.StopEnd}, nil
			})
			ask := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
				reply, err := ctx.Model("coder", reins.ChatRequest{Messages: []reins.Message{reins.UserText("Summarize.")}, MaxTokens: 64})
				if err != nil {
					return reins.Outcome{}, err
				}
				var chat reins.ChatOutput
				if err := json.Unmarshal(reply, &chat); err != nil {
					return reins.Outcome{}, err
				}
				return ctx.Success(chat.Text)
			})
			client := serveOn(t, transport, reins.Options{
				Controllers:     map[string]reins.Controller{"ask": ask},
				Models:          map[string]reins.Model{"coder": model},
				ContextBuilders: map[string]reins.ContextBuilder{"notes": builder},
				Observers:       map[string]reins.Observer{"audit": observer},
			})
			ctx := timeout(t)
			_, err := client.Start(ctx, reins.StartParams{Run: "notes", Config: reins.RunConfig{
				Controller: reins.Hosted("ask"),
				Models:     map[string]reins.ModelBinding{"coder": {Provider: "coder"}},
				Context:    &reins.ContextSettings{Builder: "notes", MaxTokens: 1000, Options: map[string]any{"style": "short"}},
			}})
			if err != nil {
				t.Fatal(err)
			}
			result, err := client.Wait(ctx, "notes")
			if err != nil || result.Status != reins.StatusCompleted || string(result.Output) != `"Notes: keep it short."` {
				t.Fatalf("%+v %v", result, err)
			}
			if got := <-builds; got != (built{role: "coder", options: `{"style":"short"}`, maxTokens: 1000}) {
				t.Fatalf("the builder got %+v", got)
			}
			// Delivery to an observer is best effort and after the commit: wait for the end.
			deadline := time.After(15 * time.Second)
			for {
				mu.Lock()
				var completed *reins.Event
				for i := range observed {
					if observed[i].Type == reins.EventRunCompleted {
						completed = &observed[i]
					}
				}
				mu.Unlock()
				if completed != nil {
					if completed.Run != "notes" || strings.Contains(string(completed.Raw), "keep it short") {
						t.Fatalf("the observer got %s", completed.Raw)
					}
					break
				}
				select {
				case <-changed:
				case <-deadline:
					t.Fatalf("the observer did not see run.completed: %d events", len(observed))
				}
			}
		})
	}
}

// onePixel is a PNG of one pixel.
const onePixel = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mP438AAAAQBAYD718vxAAAAAElFTkSuQmCC"

// P1, S1 and the rich content: a host-served tool puts an image as an artifact of its call (the
// host operation put_artifact over pipes, the lease step artifact_put over HTTP) and reads it
// back; the script sends it to a model that declares the chat feature image, which receives it
// as base64; it asks a model that declares structured with Structured, and one that does not
// with Ask (the tool convention); the run information carries the roles' features.
func TestArtifactsMediaStructuredAndAsk(t *testing.T) {
	png, err := base64.StdEncoding.DecodeString(onePixel)
	if err != nil {
		t.Fatal(err)
	}
	for _, transport := range transports {
		t.Run(transport, func(t *testing.T) {
			snapshot := reins.NewTool(reins.ToolSpec{
				Name: "snapshot", Description: "Takes a picture.", InputSchema: map[string]any{"type": "object"}, Idempotent: true,
			}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
				artifacts := reins.ArtifactsFrom(ctx)
				ref, err := artifacts.Put(ctx, reins.ArtifactBinary, "image/png", png)
				if err != nil {
					return reins.ToolResult{}, err
				}
				content, descriptor, err := artifacts.ReadAll(ctx, "", ref.Ref, 1<<20)
				if err != nil {
					return reins.ToolResult{}, err
				}
				// A limit below the size is too_large, with the numbers.
				_, _, tooSmall := artifacts.ReadAll(ctx, "", ref.Ref, 10)
				var failure *reins.Error
				if !errors.As(tooSmall, &failure) || failure.Code != reins.CodeValidationFailed || failure.Data["limit"] != int64(10) {
					return reins.ToolResult{}, errors.New("ReadAll above its limit did not fail as too_large")
				}
				return reins.ToolResult{Value: map[string]any{
					"image": ref.Ref, "same": string(content) == string(png), "bytes": descriptor.Bytes, "digest": ref.Digest != "",
				}}, nil
			})
			requests := make(chan json.RawMessage, 8)
			vision := featuredModel{features: []reins.ChatFeature{reins.FeatureImage}, ModelFunc: func(ctx context.Context, call reins.ModelCall, _ func(any)) (any, error) {
				requests <- call.Args
				return reins.ChatOutput{Text: "one pixel", Stop: reins.StopEnd}, nil
			}}
			planner := featuredModel{features: []reins.ChatFeature{reins.FeatureStructured}, ModelFunc: func(ctx context.Context, call reins.ModelCall, _ func(any)) (any, error) {
				requests <- call.Args
				return reins.ChatOutput{Stop: reins.StopEnd, Structured: json.RawMessage(`{"steps":["read","write"]}`)}, nil
			}}
			plain := reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, _ func(any)) (any, error) {
				requests <- call.Args
				return reins.ChatOutput{Stop: reins.StopToolCalls, ToolCalls: []reins.ProposedCall{{ID: "c1", Name: "answer", Args: json.RawMessage(`{"ok":true}`)}}}, nil
			})
			look := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
				taken, err := ctx.Tool("snapshot", map[string]any{})
				if err != nil {
					return reins.Outcome{}, err
				}
				var snap struct {
					Image  string `json:"image"`
					Same   bool   `json:"same"`
					Bytes  int64  `json:"bytes"`
					Digest bool   `json:"digest"`
				}
				if err := taken.Decode(&snap); err != nil {
					return reins.Outcome{}, err
				}
				seen, err := ctx.Model("eyes", reins.ChatRequest{Messages: []reins.Message{
					reins.UserBlocks(reins.TextBlock("What is in the image?"), reins.ImageBlock(reins.ArtifactSource(snap.Image))),
				}, MaxTokens: 16})
				if err != nil {
					return reins.Outcome{}, err
				}
				var eyes reins.ChatOutput
				if err := json.Unmarshal(seen, &eyes); err != nil {
					return reins.Outcome{}, err
				}
				var plan struct {
					Steps []string `json:"steps"`
				}
				schema := map[string]any{"type": "object", "properties": map[string]any{"steps": map[string]any{"type": "array"}}, "required": []string{"steps"}}
				if err := ctx.StructuredInto("planner", "plan", map[string]any{"goal": "port"}, schema, &plan); err != nil {
					return reins.Outcome{}, err
				}
				var answer map[string]any
				if err := ctx.AskInto("plain", "answer", map[string]any{"question": "ok?"}, &answer); err != nil {
					return reins.Outcome{}, err
				}
				return ctx.Success(map[string]any{
					"image": snap.Image, "same": snap.Same, "bytes": snap.Bytes, "digest": snap.Digest,
					"seen": eyes.Text, "plan": plan.Steps, "answer": answer,
					"eyes": ctx.Features("eyes"), "plain": ctx.Features("plain"),
				})
			})
			client := serveOn(t, transport, reins.Options{
				Controllers: map[string]reins.Controller{"look": look},
				Tools:       []reins.Tool{snapshot},
				Models:      map[string]reins.Model{"vision": vision, "planner": planner, "plain": plain},
			})
			for _, capability := range []string{reins.CapArtifacts, reins.CapProvide} {
				if transport == "pipes" && !client.HasCapability(capability) {
					t.Fatalf("the connection did not negotiate %s: %v", capability, client.Capabilities())
				}
			}
			ctx := timeout(t)
			_, err := client.Start(ctx, reins.StartParams{Run: "look", Config: reins.RunConfig{
				Controller: reins.Hosted("look"),
				Tools:      []string{"snapshot"},
				Models: map[string]reins.ModelBinding{
					"eyes": {Provider: "vision"}, "planner": {Provider: "planner"}, "plain": {Provider: "plain"},
				},
				Policy: reins.StaticPolicy(reins.DecisionAllow),
			}})
			if err != nil {
				t.Fatal(err)
			}
			result, err := client.Wait(ctx, "look")
			if err != nil {
				t.Fatal(err)
			}
			output := outputOf(t, result)
			image, _ := output["image"].(string)
			delete(output, "image")
			want := map[string]any{
				"same": true, "bytes": float64(len(png)), "digest": true, "seen": "one pixel",
				"plan": []any{"read", "write"}, "answer": map[string]any{"ok": true},
				"eyes": []any{"image"}, "plain": []any{},
			}
			if image == "" || !reflect.DeepEqual(output, want) {
				t.Fatalf("output %v", output)
			}
			content, descriptor, err := client.ReadArtifact(ctx, "look", image)
			if err != nil || string(content) != string(png) || descriptor.MediaType != "image/png" || descriptor.Kind != reins.ArtifactBinary {
				t.Fatalf("the image read back: %+v %v", descriptor, err)
			}
			// The vision model got the image as base64; the planner the structured member; the plain
			// model the tool of the convention.
			var eyes, plan, ask map[string]any
			for _, target := range []*map[string]any{&eyes, &plan, &ask} {
				select {
				case args := <-requests:
					if err := json.Unmarshal(args, target); err != nil {
						t.Fatal(err)
					}
				case <-ctx.Done():
					t.Fatal("a model request is missing")
				}
			}
			block := eyes["messages"].([]any)[0].(map[string]any)["content"].([]any)[1]
			if !reflect.DeepEqual(block, map[string]any{"type": "image", "source": map[string]any{"type": "base64", "media_type": "image/png", "data": onePixel}}) {
				t.Fatalf("the image block %v", block)
			}
			if structured, _ := plan["structured"].(map[string]any); structured["name"] != "plan" {
				t.Fatalf("the structured request %v", plan)
			}
			if tools, _ := ask["tools"].([]any); len(tools) != 1 || tools[0].(map[string]any)["name"] != "answer" {
				t.Fatalf("the ask request %v", ask)
			}
		})
	}
}

// GO-HELPERS: a Trial that was not selected is discarded by its deferred Close when the run
// information lists workspace.discard; the fork is gone afterwards.
func TestTrialCloseDiscardsAgainstTheRuntime(t *testing.T) {
	for _, transport := range transports {
		t.Run(transport, func(t *testing.T) {
			source := t.TempDir()
			if err := os.WriteFile(filepath.Join(source, "a.txt"), []byte("a\n"), 0o644); err != nil {
				t.Fatal(err)
			}
			trial := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
				attempt, err := ctx.Trial("")
				if err != nil {
					return reins.Outcome{}, err
				}
				defer attempt.Close()
				read, err := attempt.Tool(tools.Read, map[string]any{"path": "a.txt"})
				if err != nil {
					return reins.Outcome{}, err
				}
				return ctx.Success(map[string]any{"fork": attempt.Workspace, "read": read.Value})
			})
			set := tools.Builtin(tools.Read, tools.Fork, tools.Discard)
			client := serveOn(t, transport, reins.Options{})
			agent := reins.New(reins.Config{
				Client: client,
				Tools:  set,
				Loop:   reins.HostLoop("trial", trial),
				Policy: reins.StaticPolicy(reins.DecisionAllow),
				Grants: tools.Grants(set),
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
			output := outputOf(t, result)
			events, _, err := run.Events(ctx, 0, reins.Limit(1000))
			if err != nil {
				t.Fatal(err)
			}
			var called []string
			for _, event := range events {
				if event.Type == reins.EventToolCompleted {
					var completed struct {
						Tool string `json:"tool"`
					}
					_ = json.Unmarshal(event.Raw, &completed)
					called = append(called, completed.Tool)
				}
			}
			if !reflect.DeepEqual(called, []string{tools.Fork, tools.Read, tools.Discard}) {
				t.Fatalf("the tools called %v (output %v)", called, output)
			}
		})
	}
}
