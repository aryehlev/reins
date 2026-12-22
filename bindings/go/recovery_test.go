package reins_test

// A run goes on in a second process, after Close and after Kill, from a SQLite store and a state directory;
// and artifacts of values that are too long for a message.

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// asker asks for input on start and finishes with the answer.
var asker = reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
	if call.Event.Type == reins.EventTypeStart {
		return reins.Decision{State: map[string]any{"asked": true}, Action: reins.AskInput("answer?", nil)}, nil
	}
	var state map[string]any
	if err := call.DecodeState(&state); err != nil {
		return reins.Decision{}, err
	}
	return reins.Decision{Action: reins.Finish(map[string]any{"answer": call.Event.Value, "state": state})}, nil
})

// durable are runtime arguments of a SQLite store and a state directory in dir.
func durable(dir string, extra ...string) []string {
	return append([]string{
		"--store", reins.SQLiteStore(filepath.Join(dir, "runs.db")).String(),
		"--state-dir", filepath.Join(dir, "state"),
	}, extra...)
}

func TestResumeOnAnotherProcessAfterClose(t *testing.T) {
	dir := t.TempDir()
	ctx := timeout(t)
	first, _ := connect(t, reins.Options{Args: durable(dir), Controllers: map[string]reins.Controller{"asker": asker}})
	snapshot, err := first.Start(ctx, reins.StartParams{Run: "run_durable", Config: reins.RunConfig{Controller: reins.Hosted("asker")}})
	if err != nil {
		t.Fatal(err)
	}
	waiting, err := first.Wait(ctx, snapshot.Run)
	if err != nil || waiting.Status != reins.StatusAwaitingInput {
		t.Fatalf("%+v %v", waiting, err)
	}
	if err := first.Close(); err != nil {
		t.Fatal(err)
	}
	if err := first.Close(); err != nil {
		t.Fatalf("a second Close: %v", err)
	}
	if _, err := first.Result(ctx, snapshot.Run); !errors.Is(err, reins.ErrClosed) {
		t.Fatalf("a request after Close: %v", err)
	}
	select {
	case <-first.Done():
	default:
		t.Fatal("Done is open after Close")
	}

	second, _ := connect(t, reins.Options{Args: durable(dir), Controllers: map[string]reins.Controller{"asker": asker}})
	resumed, err := second.Resume(ctx, snapshot.Run)
	if err != nil || resumed.Status != reins.StatusAwaitingInput {
		t.Fatalf("resume: %+v %v", resumed, err)
	}
	if again, err := second.Resume(ctx, snapshot.Run); err != nil || again.Run != snapshot.Run {
		t.Fatalf("a second resume: %+v %v", again, err)
	}
	if _, err := second.Resolve(ctx, snapshot.Run, waiting.Pending[0].ID, reins.Value(42)); err != nil {
		t.Fatal(err)
	}
	result, err := second.Wait(ctx, snapshot.Run)
	if err != nil || result.Status != reins.StatusCompleted ||
		string(result.Output) != `{"answer":42,"state":{"asked":true}}` {
		t.Fatalf("%+v %v", result, err)
	}
	events, _, err := second.Events(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	if count(events, reins.EventRunResumed) == 0 {
		t.Fatalf("events %v", types(events))
	}
	if _, err := second.Resume(ctx, "run_unknown"); !reins.IsCode(err, reins.CodeNotFound) {
		t.Fatalf("resume of an unknown run: %v", err)
	}
}

// flaky is a host tool that blocks on its first call (in the process that is killed) and
// answers on later ones.
type flaky struct {
	calls   atomic.Int32
	started chan struct{}
}

func (f *flaky) Spec() reins.ToolSpec {
	return reins.ToolSpec{Name: "flaky", Description: "Blocks once.", InputSchema: map[string]any{"type": "object"}, Idempotent: true}
}

func (f *flaky) Invoke(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	if f.calls.Add(1) == 1 {
		close(f.started)
		<-ctx.Done()
		return reins.ToolResult{}, ctx.Err()
	}
	return reins.ToolResult{Value: map[string]any{"attempt": f.calls.Load()}}, nil
}

func TestResumeAfterTheOwnerWasKilled(t *testing.T) {
	dir := t.TempDir()
	ctx := timeout(t)
	tool := &flaky{started: make(chan struct{})}
	controllers := map[string]reins.Controller{"tool-then-finish": reins.ControllerFunc(
		func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
			if call.Event.Type == reins.EventTypeStart {
				return reins.Decision{Action: reins.CallTool("flaky", map[string]any{})}, nil
			}
			return reins.Decision{Action: reins.Finish(call.Event.Value)}, nil
		})}
	options := reins.Options{Args: durable(dir, "--lease-ms", "300"), Controllers: controllers, Tools: []reins.Tool{tool}}
	first, _ := connect(t, options)
	snapshot, err := first.Start(ctx, reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Hosted("tool-then-finish"),
		Tools:      []string{"flaky"},
		Policy:     reins.StaticPolicy(reins.DecisionAllow),
	}})
	if err != nil {
		t.Fatal(err)
	}
	<-tool.started
	if err := first.Kill(); err != nil {
		t.Fatal(err)
	}
	if !errors.Is(first.Err(), reins.ErrClosed) {
		t.Fatalf("Err after Kill: %v", first.Err())
	}

	second, _ := connect(t, options)
	var resumed reins.RunSnapshot
	for {
		resumed, err = second.Resume(ctx, snapshot.Run)
		var failure *reins.Error
		if errors.As(err, &failure) && failure.Code == reins.CodeConflict && failure.DataString("reason") == "run_owned" {
			// The killed process still holds the lease, for at most --lease-ms.
			select {
			case <-time.After(100 * time.Millisecond):
				continue
			case <-ctx.Done():
				t.Fatal("the lease never expired")
			}
		}
		break
	}
	if err != nil {
		t.Fatalf("resume: %v", err)
	}
	result, err := second.Wait(ctx, resumed.Run)
	if err != nil {
		t.Fatal(err)
	}
	if result.Status != reins.StatusCompleted || !bytes.Contains(result.Output, []byte(`"attempt":2`)) {
		t.Fatalf("%+v %s", result, result.Output)
	}
}

func TestArtifactsOfLargeValues(t *testing.T) {
	big := strings.Repeat("0123456789abcdef", 6000) // 96 000 bytes: beyond the inline limit
	tool := reins.NewTool(reins.ToolSpec{Name: "big", Description: "A large value.", InputSchema: map[string]any{"type": "object"}},
		func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{Value: map[string]any{"text": big}}, nil
		})
	var seen atomic.Value
	controller := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		if call.Event.Type == reins.EventTypeStart {
			return reins.Decision{Action: reins.CallTool("big", map[string]any{})}, nil
		}
		seen.Store(append(json.RawMessage(nil), call.Event.Value...))
		return reins.Decision{Action: reins.Finish(map[string]any{"bytes": len(call.Event.Value)})}, nil
	})
	client, _ := connect(t, reins.Options{Controllers: map[string]reins.Controller{"c": controller}, Tools: []reins.Tool{tool}})
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Hosted("c"), Tools: []string{"big"}, Policy: reins.StaticPolicy(reins.DecisionAllow),
	}})
	if err != nil {
		t.Fatal(err)
	}
	if result, err := client.Wait(ctx, snapshot.Run); err != nil || result.Status != reins.StatusCompleted {
		t.Fatalf("%+v %v", result, err)
	}
	if value, _ := seen.Load().(json.RawMessage); !bytes.Contains(value, []byte(big)) {
		t.Fatalf("the controller saw %d bytes", len(value))
	}
	events, _, err := client.Events(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	var ref string
	for _, event := range events {
		if typed, _ := event.Decode(); typed != nil {
			if completed, ok := typed.(*reins.ToolCompleted); ok {
				ref = completed.ValueRef
				if completed.Value != nil {
					t.Fatalf("a large value inline: %d bytes", len(completed.Value))
				}
			}
		}
	}
	if ref == "" {
		t.Fatalf("no value_ref in %v", types(events))
	}
	content, info, err := client.ReadArtifact(ctx, snapshot.Run, ref)
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Contains(content, []byte(big)) || info.Ref != ref || info.Bytes != int64(len(content)) {
		t.Fatalf("artifact %+v, %d bytes", info, len(content))
	}
	chunk, err := client.Artifact(ctx, snapshot.Run, ref, reins.Offset(10), reins.Limit(100))
	if err != nil {
		t.Fatal(err)
	}
	part, err := chunk.Bytes()
	if err != nil || !bytes.Equal(part, content[10:110]) || chunk.Offset != 10 || chunk.EOF {
		t.Fatalf("chunk %+v %v", chunk, err)
	}
	if _, err := client.Artifact(ctx, snapshot.Run, "art_unknown"); !reins.IsCode(err, reins.CodeNotFound) {
		t.Fatalf("an unknown artifact: %v", err)
	}
}
