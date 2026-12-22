package reins_test

// A script with tools, a model and a policy of the host, all through the runtime: approvals, questions,
// progress, subscriptions, signals, cancelling, waits that are given up, and several runs at a time.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// gate is a served policy: guarded tools need approval, everything else runs.
type gate struct {
	mu      sync.Mutex
	queries []reins.PolicyQuery
}

func (g *gate) Decide(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
	g.mu.Lock()
	g.queries = append(g.queries, query)
	g.mu.Unlock()
	if query.Tool == "guarded" {
		return reins.PolicyDefer("writes need approval", 0), nil
	}
	return reins.PolicyAllow("read-only"), nil
}

func (g *gate) seen() []reins.PolicyQuery {
	g.mu.Lock()
	defer g.mu.Unlock()
	return append([]reins.PolicyQuery(nil), g.queries...)
}

// collect reads a subscription until it ends, answering approval and input requests.
func collect(t *testing.T, ctx context.Context, client *reins.Client, sub *reins.Subscription,
	react func(reins.Event)) []reins.Event {
	t.Helper()
	var events []reins.Event
	for {
		select {
		case event, open := <-sub.Events():
			if !open {
				return events
			}
			events = append(events, event)
			if react != nil {
				react(event)
			}
		case <-ctx.Done():
			t.Fatalf("the subscription did not end: %v; events so far: %v", ctx.Err(), types(events))
		}
	}
}

func types(events []reins.Event) []string {
	var list []string
	for _, event := range events {
		list = append(list, event.Type)
	}
	return list
}

func count(events []reins.Event, eventType string) int {
	n := 0
	for _, event := range events {
		if event.Type == eventType {
			n++
		}
	}
	return n
}

func TestAScriptControllerWithHostToolsModelsAndPolicy(t *testing.T) {
	subscribed := make(chan struct{})
	lint := reins.NewTool(reins.ToolSpec{
		Name:        "lint",
		Description: "Lint.",
		InputSchema: map[string]any{"type": "object"},
		Effects:     []string{reins.EffectFSRead},
		Idempotent:  true,
	}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		if call.Workspace == nil || !reflect.DeepEqual(call.Workspace.Grants, []string{reins.EffectFSRead}) {
			return reins.ToolResult{}, reins.Errorf(reins.CodeInternal, "the call's workspace handle: %+v", call.Workspace)
		}
		select {
		case <-subscribed:
		case <-ctx.Done():
			return reins.ToolResult{}, ctx.Err()
		}
		progress(map[string]any{"done": 1, "of": 2})
		progress(map[string]any{"done": 2, "of": 2})
		return reins.ToolResult{
			Value:    map[string]any{"warnings": 0},
			Evidence: []reins.Evidence{{Name: "lint", Passed: true}},
		}, nil
	})
	var guardedCalls sync.WaitGroup
	guardedCalls.Add(1)
	guarded := reins.NewTool(reins.ToolSpec{
		Name:        "guarded",
		Description: "Needs approval.",
		InputSchema: map[string]any{"type": "object"},
		Effects:     []string{reins.EffectFSWrite},
	}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		defer guardedCalls.Done()
		var args struct {
			Path string `json:"path"`
		}
		if err := call.Decode(&args); err != nil {
			return reins.ToolResult{}, err
		}
		return reins.ToolResult{Value: map[string]any{"wrote": args.Path}}, nil
	})
	var modelCalls []reins.ModelCall
	var modelMu sync.Mutex
	model := reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
		modelMu.Lock()
		modelCalls = append(modelCalls, call)
		modelMu.Unlock()
		request, err := call.Chat()
		if err != nil {
			return nil, err
		}
		delta(map[string]any{"text": "Hel"})
		delta(map[string]any{"text": "lo"})
		return reins.ChatOutput{
			Text:  "Hello, " + request.Messages[0].Text,
			Stop:  reins.StopEnd,
			Usage: reins.ModelUsage{InputTokens: 3, OutputTokens: 2},
		}, nil
	})
	policy := &gate{}
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		var task struct {
			Task string `json:"task"`
		}
		if err := ctx.DecodeTask(&task); err != nil {
			return reins.Outcome{}, err
		}
		ctx.Emit("begin", map[string]any{"task": task.Task})
		linted, err := ctx.Tool("lint", map[string]any{})
		if err != nil {
			return reins.Outcome{}, err
		}
		reply, err := ctx.Model("coder", reins.ChatRequest{
			Messages:  []reins.Message{reins.UserText(task.Task)},
			MaxTokens: 64,
		})
		if err != nil {
			return reins.Outcome{}, err
		}
		var chat reins.ChatOutput
		if err := json.Unmarshal(reply, &chat); err != nil {
			return reins.Outcome{}, err
		}
		wrote, err := ctx.Tool("guarded", map[string]any{"path": "a.txt"})
		if err != nil {
			return reins.Outcome{}, err
		}
		choice, err := ctx.Input("which ending?")
		if err != nil {
			return reins.Outcome{}, err
		}
		if err := ctx.Checkpoint("half"); err != nil {
			return reins.Outcome{}, err
		}
		ctx.Emit("end")
		return ctx.Success(map[string]any{
			"lint": linted.Value, "evidence": len(linted.Evidence), "text": chat.Text,
			"wrote": wrote.Value, "choice": choice,
		})
	})

	client, _ := connect(t, reins.Options{
		Controllers: map[string]reins.Controller{"script": script, "finisher": finisher},
		Tools:       []reins.Tool{lint, guarded},
		Models:      map[string]reins.Model{"scripted": model},
		Policies:    map[string]reins.Policy{"gate": policy},
	})
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{
		Task: reins.Task{Goal: "world", Workspace: reins.Disposable(t.TempDir(), reins.EffectFSRead, reins.EffectFSWrite)},
		Config: reins.RunConfig{
			Controller: reins.Hosted("script"),
			Models:     map[string]reins.ModelBinding{"coder": {Provider: "scripted", Model: "m1"}},
			Tools:      []string{"lint", "guarded"},
			Policy:     reins.HostPolicy("gate"),
			Grants:     []string{reins.EffectFSRead, reins.EffectFSWrite},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	sub, err := client.Subscribe(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	if sub.ID() == "" || sub.Run() != snapshot.Run {
		t.Fatalf("subscription %q %q", sub.ID(), sub.Run())
	}
	close(subscribed)
	var approvals, inputs []string
	events := collect(t, ctx, client, sub, func(event reins.Event) {
		switch typed, _ := event.Decode(); typed := typed.(type) {
		case *reins.ApprovalRequested:
			approvals = append(approvals, typed.ID)
			if typed.Tool != "guarded" || string(typed.Args) != `{"path":"a.txt"}` {
				t.Errorf("approval request %s", event.Raw)
			}
			if _, err := client.Resolve(ctx, snapshot.Run, typed.ID, reins.Allow().WithReason("looks fine")); err != nil {
				t.Errorf("resolve approval: %v", err)
			}
		case *reins.InputRequested:
			inputs = append(inputs, typed.ID)
			if typed.Prompt != "which ending?" {
				t.Errorf("input request %s", event.Raw)
			}
			// The result names the pending request while the run waits.
			result, err := client.Result(ctx, snapshot.Run)
			if err != nil || result.Status != reins.StatusAwaitingInput || len(result.Pending) != 1 ||
				result.Pending[0].Kind != reins.PendingInput || result.Pending[0].ID != typed.ID {
				t.Errorf("result while waiting: %+v %v", result, err)
			}
			if _, err := client.Resolve(ctx, snapshot.Run, typed.ID, reins.Value("b")); err != nil {
				t.Errorf("resolve input: %v", err)
			}
			// Repeating the response is already_resolved.
			_, err = client.Resolve(ctx, snapshot.Run, typed.ID, reins.Value("b"))
			if !reins.IsCode(err, reins.CodeAlreadyResolved) {
				t.Errorf("a repeated resolve: %v", err)
			}
		}
	})
	if !sub.Ended() || sub.Err() != nil {
		t.Fatalf("the subscription: ended %v, err %v", sub.Ended(), sub.Err())
	}
	if len(approvals) != 1 || len(inputs) != 1 {
		t.Fatalf("approvals %v, inputs %v; events %v", approvals, inputs, types(events))
	}
	guardedCalls.Wait()
	for _, want := range []string{reins.EventToolProgress, reins.EventModelDelta} {
		if count(events, want) == 0 {
			t.Errorf("no %s in %v", want, types(events))
		}
	}
	for _, want := range []string{reins.EventCustom, reins.EventCheckpointSaved, reins.EventApprovalResolved,
		reins.EventInputResolved, reins.EventEvidenceRecorded, reins.EventRunCompleted} {
		if count(events, want) == 0 {
			t.Errorf("no %s in %v", want, types(events))
		}
	}
	if count(events, reins.EventCustom) != 2 {
		t.Errorf("custom events: %v", types(events))
	}
	for _, event := range events {
		if event.Ephemeral != (event.Type == reins.EventModelDelta || event.Type == reins.EventToolProgress) {
			t.Errorf("ephemeral %v for %s", event.Ephemeral, event.Type)
		}
		if typed, _ := event.Decode(); typed != nil {
			if custom, ok := typed.(*reins.Custom); ok && custom.Name == "begin" && string(custom.Data) != `{"task":"world"}` {
				t.Errorf("custom %s", event.Raw)
			}
			if checkpoint, ok := typed.(*reins.CheckpointSaved); ok && checkpoint.Label != "half" {
				t.Errorf("checkpoint %s", event.Raw)
			}
		}
	}
	result, err := client.Result(ctx, snapshot.Run)
	if err != nil {
		t.Fatal(err)
	}
	var output map[string]any
	if err := result.DecodeOutput(&output); err != nil {
		t.Fatal(err)
	}
	want := map[string]any{
		"lint": map[string]any{"warnings": float64(0)}, "evidence": float64(1), "text": "Hello, world",
		"wrote": map[string]any{"wrote": "a.txt"}, "choice": "b",
	}
	if result.Status != reins.StatusCompleted || !reflect.DeepEqual(output, want) {
		t.Fatalf("result %s %s", result.Status, result.Output)
	}
	if result.Usage.InputTokens != 3 || result.Usage.OutputTokens != 2 {
		t.Fatalf("usage %+v", result.Usage)
	}
	if len(modelCalls) != 1 || modelCalls[0].Role != "coder" || modelCalls[0].Model != "m1" ||
		modelCalls[0].Provider != "scripted" || modelCalls[0].Run != snapshot.Run {
		t.Fatalf("model calls %+v", modelCalls)
	}
	queries := policy.seen()
	if len(queries) != 2 || queries[0].Tool != "lint" || queries[1].Tool != "guarded" ||
		!strings.HasPrefix(queries[1].ArgsHash, "sha256:") || queries[1].Run != snapshot.Run ||
		!reflect.DeepEqual(queries[1].Effects, []string{reins.EffectFSWrite}) {
		t.Fatalf("policy queries %+v", queries)
	}
	// The durable log has every durable event the subscription saw, in order.
	durable, next, err := client.Events(ctx, snapshot.Run, 0, reins.Limit(1000))
	if err != nil {
		t.Fatal(err)
	}
	var seen []reins.Event
	for _, event := range events {
		if !event.Ephemeral {
			seen = append(seen, event)
		}
	}
	if !reflect.DeepEqual(types(durable), types(seen)) || next != durable[len(durable)-1].Seq {
		t.Fatalf("durable %v, subscribed %v", types(durable), types(seen))
	}
	// A page of two.
	page, err := client.EventsPage(ctx, snapshot.Run, 0, reins.Limit(2))
	if err != nil || len(page.Events) != 2 || page.Done || page.Next != page.Events[1].Seq {
		t.Fatalf("page %+v %v", page, err)
	}
	last, err := client.EventsPage(ctx, snapshot.Run, next)
	if err != nil || len(last.Events) != 0 || !last.Done || last.Status != reins.StatusCompleted {
		t.Fatalf("last page %+v %v", last, err)
	}
	if err := sub.Close(); err != nil {
		t.Fatalf("closing an ended subscription: %v", err)
	}
}

func TestSubscriptionsCloseAndAbandon(t *testing.T) {
	asks := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		if call.Event.Type == reins.EventTypeStart {
			return reins.Decision{Action: reins.AskInput("anything?", nil)}, nil
		}
		return reins.Decision{Action: reins.Finish(call.Event.Value)}, nil
	})
	client, _ := connect(t, reins.Options{Controllers: map[string]reins.Controller{"asks": asks}})
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{Controller: reins.Hosted("asks")}})
	if err != nil {
		t.Fatal(err)
	}
	waiting, err := client.Wait(ctx, snapshot.Run)
	if err != nil || waiting.Status != reins.StatusAwaitingInput {
		t.Fatalf("%+v %v", waiting, err)
	}
	sub, err := client.Subscribe(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	// The durable events so far arrive, then nothing until the run moves.
	var got []reins.Event
	for len(got) < int(waiting.Pending[0].Seq) {
		select {
		case event := <-sub.Events():
			got = append(got, event)
		case <-ctx.Done():
			t.Fatal(ctx.Err())
		}
	}
	// The cursor counts an event once its handoff completed, which the subscription records
	// right after the receive: it may lag the receive for a moment, never run ahead of it.
	for cursor := sub.Cursor(); cursor != waiting.Pending[0].Seq; cursor = sub.Cursor() {
		if cursor > waiting.Pending[0].Seq || ctx.Err() != nil {
			t.Fatalf("cursor %d, want %d", cursor, waiting.Pending[0].Seq)
		}
		time.Sleep(time.Millisecond)
	}
	if err := sub.Close(); err != nil {
		t.Fatal(err)
	}
	if _, open := <-sub.Events(); open {
		t.Fatal("events after Close")
	}
	if sub.Ended() {
		t.Fatal("a closed subscription reports the end of the run")
	}
	// Unsubscribing again is harmless (the runtime forgets a subscription once its writer has
	// stopped, so the answer is {} or not_found); an unknown subscription is not_found.
	if err := client.Unsubscribe(ctx, sub.ID()); err != nil && !reins.IsCode(err, reins.CodeNotFound) {
		t.Fatalf("a second unsubscribe: %v", err)
	}
	if err := client.Unsubscribe(ctx, "sub_unknown"); !reins.IsCode(err, reins.CodeNotFound) {
		t.Fatalf("unsubscribe of an unknown subscription: %v", err)
	}

	cancelled, stop := context.WithCancel(ctx)
	stop()
	if _, err := client.Subscribe(cancelled, snapshot.Run, 0); !errors.Is(err, context.Canceled) {
		t.Fatalf("subscribe with a cancelled context: %v", err)
	}
	if _, err := client.Resolve(ctx, snapshot.Run, waiting.Pending[0].ID, reins.Value(map[string]any{"ok": true})); err != nil {
		t.Fatal(err)
	}
	done, err := client.Wait(ctx, snapshot.Run)
	if err != nil || done.Status != reins.StatusCompleted || string(done.Output) != `{"ok":true}` {
		t.Fatalf("%+v %v", done, err)
	}
	// A subscription of a final run replays and ends.
	replay, err := client.Subscribe(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	events := collect(t, ctx, client, replay, nil)
	if !replay.Ended() || events[len(events)-1].Type != reins.EventRunCompleted {
		t.Fatalf("replay %v", types(events))
	}
	if _, err := client.Subscribe(ctx, "no-such-run", 0); !reins.IsCode(err, reins.CodeNotFound) {
		t.Fatalf("subscribe to an unknown run: %v", err)
	}
}

// blocker is a host tool that runs until its context ends.
type blocker struct {
	started chan struct{}
	ended   chan error
}

func newBlocker() *blocker {
	return &blocker{started: make(chan struct{}, 8), ended: make(chan error, 8)}
}

func (b *blocker) Spec() reins.ToolSpec {
	return reins.ToolSpec{Name: "block", Description: "Blocks.", InputSchema: map[string]any{"type": "object"}}
}

func (b *blocker) Invoke(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	b.started <- struct{}{}
	<-ctx.Done()
	b.ended <- ctx.Err()
	return reins.ToolResult{}, ctx.Err()
}

// toolThenFinish calls the tool "block", then finishes with what it received.
var toolThenFinish = reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
	if call.Event.Type == reins.EventTypeStart {
		return reins.Decision{Action: reins.CallTool("block", map[string]any{})}, nil
	}
	return reins.Decision{Action: reins.Finish(map[string]any{"event": call.Event.Type, "signals": len(call.Signals)})}, nil
})

func TestSignalCancelAndAbandonedWaits(t *testing.T) {
	block := newBlocker()
	client, _ := connect(t, reins.Options{
		Controllers: map[string]reins.Controller{"tool-then-finish": toolThenFinish},
		Tools:       []reins.Tool{block},
	})
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Hosted("tool-then-finish"),
		Tools:      []string{"block"},
		Policy:     reins.StaticPolicy(reins.DecisionAllow),
	}})
	if err != nil {
		t.Fatal(err)
	}
	select {
	case <-block.started:
	case <-ctx.Done():
		t.Fatal("the tool was not called")
	}
	receipt, err := client.Signal(ctx, snapshot.Run, map[string]any{"note": "use tabs"})
	if err != nil || receipt.Signal == "" || receipt.Seq == 0 {
		t.Fatalf("signal: %+v %v", receipt, err)
	}

	// A wait is bounded by the context's deadline: the result comes before it, still running.
	short, cancel := context.WithTimeout(ctx, 300*time.Millisecond)
	defer cancel()
	began := time.Now()
	running, err := client.Result(short, snapshot.Run, reins.Wait(30*time.Second))
	if err != nil || running.Status != reins.StatusRunning || time.Since(began) > 10*time.Second {
		t.Fatalf("a result within a deadline: %+v %v after %v", running, err, time.Since(began))
	}
	// A context that ends abandons the wait, not the run.
	abandon, abandonNow := context.WithCancel(ctx)
	go func() {
		time.Sleep(100 * time.Millisecond)
		abandonNow()
	}()
	began = time.Now()
	_, err = client.Result(abandon, snapshot.Run, reins.Wait(30*time.Second))
	if !errors.Is(err, context.Canceled) || time.Since(began) > 10*time.Second {
		t.Fatalf("an abandoned result: %v after %v", err, time.Since(began))
	}
	abandoned, stop := context.WithCancel(ctx)
	go func() {
		time.Sleep(100 * time.Millisecond)
		stop()
	}()
	if _, err := client.Wait(abandoned, snapshot.Run); !errors.Is(err, context.Canceled) {
		t.Fatalf("an abandoned Wait: %v", err)
	}
	select {
	case err := <-block.ended:
		t.Fatalf("abandoning a wait cancelled the tool: %v", err)
	default:
	}
	if result, err := client.Result(ctx, snapshot.Run); err != nil || result.Status != reins.StatusRunning {
		t.Fatalf("the run after abandoned waits: %+v %v", result, err)
	}

	// Cancel cancels the tool's context and the run.
	cancelledSnapshot, err := client.Cancel(ctx, snapshot.Run, reins.Reason("the user stopped it"))
	if err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-block.ended:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("the tool's context ended with %v", err)
		}
	case <-ctx.Done():
		t.Fatal("the tool's context was not cancelled")
	}
	result, err := client.Wait(ctx, snapshot.Run)
	if err != nil || result.Status != reins.StatusCancelled {
		t.Fatalf("after cancel: %+v %v (snapshot %+v)", result, err, cancelledSnapshot)
	}
	events, _, err := client.Events(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	last, err := events[len(events)-1].Decode()
	if err != nil {
		t.Fatal(err)
	}
	if typed, ok := last.(*reins.RunCancelled); !ok || typed.Reason != "the user stopped it" {
		t.Fatalf("the last event %s", events[len(events)-1].Raw)
	}
	if count(events, reins.EventSignalAccepted) != 1 {
		t.Fatalf("events %v", types(events))
	}
	// Cancelling again is idempotent; signalling a final run is an error.
	if again, err := client.Cancel(ctx, snapshot.Run); err != nil || again.Status != reins.StatusCancelled {
		t.Fatalf("a second cancel: %+v %v", again, err)
	}
	var failure *reins.Error
	if _, err := client.Signal(ctx, snapshot.Run, "late"); !errors.As(err, &failure) {
		t.Fatalf("a signal to a final run: %v", err)
	}
}

func TestSignalsReachTheController(t *testing.T) {
	var got []reins.Signal
	var mu sync.Mutex
	asks := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		mu.Lock()
		got = append(got, call.Signals...)
		mu.Unlock()
		if call.Event.Type == reins.EventTypeStart {
			return reins.Decision{Action: reins.AskInput("go on?", map[string]any{"type": "boolean"})}, nil
		}
		return reins.Decision{Action: reins.Finish(map[string]any{"signals": len(call.Signals)})}, nil
	})
	client, _ := connect(t, reins.Options{Controllers: map[string]reins.Controller{"asks": asks}})
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{Controller: reins.Hosted("asks")}})
	if err != nil {
		t.Fatal(err)
	}
	waiting, err := client.Wait(ctx, snapshot.Run)
	if err != nil || waiting.Status != reins.StatusAwaitingInput || waiting.Pending[0].Prompt != "go on?" {
		t.Fatalf("%+v %v", waiting, err)
	}
	receipt, err := client.Signal(ctx, snapshot.Run, map[string]any{"note": "use tabs"})
	if err != nil {
		t.Fatal(err)
	}
	// An input that does not match the request's schema is refused.
	if _, err := client.Resolve(ctx, snapshot.Run, waiting.Pending[0].ID, reins.Value("yes")); err == nil {
		t.Fatal("an input of the wrong type was accepted")
	}
	if _, err := client.Resolve(ctx, snapshot.Run, waiting.Pending[0].ID, reins.Value(true).WithIdentity("tester")); err != nil {
		t.Fatal(err)
	}
	result, err := client.Wait(ctx, snapshot.Run)
	if err != nil || result.Status != reins.StatusCompleted {
		t.Fatalf("%+v %v", result, err)
	}
	mu.Lock()
	signals := append([]reins.Signal(nil), got...)
	mu.Unlock()
	if len(signals) != 1 || signals[0].ID != receipt.Signal || string(signals[0].Input) != `{"note":"use tabs"}` {
		t.Fatalf("signals %+v", signals)
	}

	// Without the signal capability the runtime refuses signals for this host's controllers.
	limited, _ := connect(t, reins.Options{
		Controllers:  map[string]reins.Controller{"asks": asks},
		Capabilities: []string{reins.CapFinish, reins.CapFail, reins.CapInput},
	})
	if limited.HasCapability(reins.CapSignal) {
		t.Fatalf("negotiated %v", limited.Capabilities())
	}
	other, err := limited.Start(ctx, reins.StartParams{Config: reins.RunConfig{Controller: reins.Hosted("asks")}})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := limited.Wait(ctx, other.Run); err != nil {
		t.Fatal(err)
	}
	_, err = limited.Signal(ctx, other.Run, "x")
	if !reins.IsCode(err, reins.CodeUnsupportedCapability) {
		t.Fatalf("a signal without the capability: %v", err)
	}
}

func TestFindingTheRuntime(t *testing.T) {
	dir := t.TempDir()
	binary := filepath.Join(dir, runtimeName())
	if err := os.WriteFile(binary, []byte("#!/bin/sh\nexit 3\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv(reins.RuntimeEnv, "")
	t.Setenv("PATH", dir)
	if found, err := reins.FindRuntime(""); err != nil || found != binary {
		t.Fatalf("from PATH: %q %v", found, err)
	}
	other, script := filepath.Join(dir, "other"), "#!/bin/sh\nexit 3\n"
	if runtime.GOOS == "windows" {
		other, script = other+".cmd", "@exit 3\n"
	}
	if err := os.WriteFile(other, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv(reins.RuntimeEnv, other)
	if found, err := reins.FindRuntime(""); err != nil || found != other {
		t.Fatalf("from %s: %q %v", reins.RuntimeEnv, found, err)
	}
	if found, err := reins.FindRuntime(binary); err != nil || found != binary {
		t.Fatalf("from the option: %q %v", found, err)
	}
	if _, err := reins.FindRuntime(filepath.Join(dir, "missing")); err == nil {
		t.Fatal("a missing runtime was found")
	}
	if _, err := reins.FindRuntime(dir); err == nil {
		t.Fatal("a directory was taken for the runtime")
	}
	t.Setenv(reins.RuntimeEnv, "")
	t.Setenv("PATH", t.TempDir())
	if _, err := reins.FindRuntime(""); err == nil || !strings.Contains(err.Error(), reins.RuntimeEnv) {
		t.Fatalf("no runtime anywhere: %v", err)
	}
	// A runtime that exits at once: Connect fails and says how it ended.
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	_, err := reins.Connect(ctx, reins.Options{Runtime: other})
	if err == nil || !errors.Is(err, reins.ErrClosed) || !strings.Contains(err.Error(), "exit status 3") {
		t.Fatalf("a runtime that exits: %v", err)
	}
}

func TestConcurrentRunsOnOneConnection(t *testing.T) {
	client, _ := connect(t, reins.Options{
		Controllers: map[string]reins.Controller{"finisher": finisher, "asker": asker},
	})
	ctx := timeout(t)
	const runs = 24
	var wg sync.WaitGroup
	errs := make(chan error, runs)
	for i := 0; i < runs; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			controller := "finisher"
			if i%2 == 1 {
				controller = "asker"
			}
			snapshot, err := client.Start(ctx, reins.StartParams{
				Task:   reins.Task{Input: map[string]any{"i": i}},
				Config: reins.RunConfig{Controller: reins.Hosted(controller)},
			})
			if err != nil {
				errs <- err
				return
			}
			sub, err := client.Subscribe(ctx, snapshot.Run, 0)
			if err != nil {
				errs <- err
				return
			}
			defer sub.Close()
			result, err := client.Wait(ctx, snapshot.Run)
			if err != nil {
				errs <- err
				return
			}
			if result.Status == reins.StatusAwaitingInput {
				if _, err := client.Resolve(ctx, snapshot.Run, result.Pending[0].ID, reins.Value(i)); err != nil {
					errs <- err
					return
				}
				if result, err = client.Wait(ctx, snapshot.Run); err != nil {
					errs <- err
					return
				}
			}
			if result.Status != reins.StatusCompleted {
				errs <- fmt.Errorf("run %d: %+v", i, result)
				return
			}
			for event := range sub.Events() {
				if event.Run != snapshot.Run {
					errs <- fmt.Errorf("run %d got an event of %s", i, event.Run)
					return
				}
			}
			if !sub.Ended() {
				errs <- fmt.Errorf("run %d: the subscription did not end: %v", i, sub.Err())
			}
		}(i)
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Error(err)
	}
}

func TestScriptsAndTheVerificationGate(t *testing.T) {
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		answer, err := ctx.Input("ready?")
		if err != nil {
			return reins.Outcome{}, err
		}
		if err := ctx.Checkpoint(); err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(map[string]any{"answer": answer})
	})
	for _, tc := range []struct {
		name         string
		capabilities []string
	}{
		{"with the script's capabilities", reins.ScriptCapabilities},
		{"with every capability", reins.AllCapabilities},
	} {
		t.Run(tc.name, func(t *testing.T) {
			client, _ := connect(t, reins.Options{
				Controllers:  map[string]reins.Controller{"script": script},
				Capabilities: tc.capabilities,
			})
			ctx := timeout(t)
			for _, verify := range []*reins.Verify{nil, {Require: []string{"tests"}}} {
				snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{
					Controller: reins.Hosted("script"), Verify: verify,
				}})
				if err != nil {
					t.Fatal(err)
				}
				waiting, err := client.Wait(ctx, snapshot.Run)
				if err != nil || waiting.Status != reins.StatusAwaitingInput {
					t.Fatalf("%+v %v", waiting, err)
				}
				if _, err := client.Resolve(ctx, snapshot.Run, waiting.Pending[0].ID, reins.Value("yes")); err != nil {
					t.Fatal(err)
				}
				result, err := client.Wait(ctx, snapshot.Run)
				if err != nil {
					t.Fatal(err)
				}
				if verify == nil {
					if result.Status != reins.StatusCompleted || string(result.Output) != `{"answer":"yes"}` {
						t.Fatalf("%+v", result)
					}
					continue
				}
				// No evidence named tests: the gate refuses the finish and the run fails.
				if result.Status != reins.StatusFailed || result.Error == nil || result.Error.Code != reins.CodeVerificationFailed {
					t.Fatalf("with a gate: %+v", result)
				}
			}
		})
	}
}

// TestPathArgsBindAServedToolsPaths: a served tool names the paths of a call with PathArgs
// (protocol 1.3), so rules with paths match it, its approval requests carry the paths, and a
// path outside the workspace fails the call before policy is asked.
func TestPathArgsBindAServedToolsPaths(t *testing.T) {
	var mu sync.Mutex
	var wrote []string
	edit := reins.NewTool(reins.ToolSpec{
		Name:        "docs.edit",
		Description: "Edit documents.",
		InputSchema: map[string]any{"type": "object"},
		Effects:     []string{reins.EffectNet},
		Idempotent:  true,
		PathArgs:    []string{"/path", "/also"},
	}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		var args struct {
			Path string `json:"path"`
		}
		if err := call.Decode(&args); err != nil {
			return reins.ToolResult{}, err
		}
		mu.Lock()
		wrote = append(wrote, args.Path)
		mu.Unlock()
		return reins.ToolResult{Value: map[string]any{"ok": true}}, nil
	})
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		if _, err := ctx.Tool("docs.edit", map[string]any{"path": "docs/a.md", "also": []string{"docs/b.md"}}); err != nil {
			return reins.Outcome{}, fmt.Errorf("the call under docs/: %w", err)
		}
		_, denied := ctx.Tool("docs.edit", map[string]any{"path": "docs/c.md", "also": []string{"src/main.go"}})
		_, outside := ctx.Tool("docs.edit", map[string]any{"path": "docs/../../etc/passwd"})
		return ctx.Success(map[string]any{
			"denied":  reins.IsCode(denied, reins.CodeDenied),
			"outside": reins.IsCode(outside, reins.CodeValidationFailed),
		})
	})
	client, _ := connect(t, reins.Options{
		Controllers: map[string]reins.Controller{"script": script},
		Tools:       []reins.Tool{edit},
	})
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{
		Task: reins.Task{Goal: "edit"},
		Config: reins.RunConfig{
			Controller: reins.Hosted("script"),
			Tools:      []string{"docs.edit"},
			Policy: reins.StaticPolicy(reins.DecisionDeny,
				reins.PolicyRule{Tool: "docs.edit", Paths: []string{"docs/**"}, Decision: reins.DecisionAllow},
				reins.PolicyRule{Tool: "docs.edit", Decision: reins.DecisionDefer}),
			Grants: []string{reins.EffectNet},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	sub, err := client.Subscribe(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	var paths [][]string
	events := collect(t, ctx, client, sub, func(event reins.Event) {
		if typed, _ := event.Decode(); typed != nil {
			if approval, ok := typed.(*reins.ApprovalRequested); ok {
				paths = append(paths, approval.Paths)
				if _, err := client.Resolve(ctx, snapshot.Run, approval.ID, reins.Deny()); err != nil {
					t.Errorf("resolve: %v", err)
				}
			}
		}
	})
	result, err := client.Result(ctx, snapshot.Run)
	if err != nil || result.Status != reins.StatusCompleted {
		t.Fatalf("result %+v %v; events %v", result, err, types(events))
	}
	if got := string(result.Output); got != `{"denied":true,"outside":true}` {
		t.Errorf("output %s", got)
	}
	if !reflect.DeepEqual(paths, [][]string{{"docs/c.md", "src/main.go"}}) {
		t.Errorf("approval paths %v", paths)
	}
	mu.Lock()
	defer mu.Unlock()
	if !reflect.DeepEqual(wrote, []string{"docs/a.md"}) {
		t.Errorf("calls %v", wrote)
	}
}
