package reins_test

// The host operations against the runtime: hello, start, events, cancel, run IDs that exist already or not
// at all, and the wire form of pending requests.

import (
	"context"
	"encoding/json"
	"errors"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
)

// finisher is a host-served controller that finishes at once with its input.
var finisher = reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
	var input any
	if err := call.DecodeInput(&input); err != nil {
		return reins.Decision{}, err
	}
	return reins.Decision{Action: reins.Finish(map[string]any{"echo": input})}, nil
})

func TestHelloAndStartWithAHostedController(t *testing.T) {
	client, _ := connect(t, reins.Options{Controllers: map[string]reins.Controller{"finisher": finisher}})
	ctx := timeout(t)

	hello := client.Hello()
	if hello.Protocol != 1 || hello.Runtime.Name == "" {
		t.Fatalf("hello: %+v", hello)
	}
	if !client.HasCapability(reins.CapCheckpoint) {
		t.Fatalf("negotiated %v", client.Capabilities())
	}

	snapshot, err := client.Start(ctx, reins.StartParams{
		Task:   reins.Task{Goal: "say hello", Input: map[string]any{"n": 1}},
		Config: reins.RunConfig{Controller: reins.Hosted("finisher")},
	})
	if err != nil {
		t.Fatal(err)
	}
	result, err := client.Wait(ctx, snapshot.Run)
	if err != nil {
		t.Fatal(err)
	}
	if result.Status != reins.StatusCompleted {
		t.Fatalf("result: %+v", result)
	}
	var output struct {
		Echo map[string]any `json:"echo"`
	}
	if err := result.DecodeOutput(&output); err != nil {
		t.Fatal(err)
	}
	if output.Echo["task"] != "say hello" || output.Echo["n"] != float64(1) {
		t.Fatalf("output %s", result.Output)
	}
	events, next, err := client.Events(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	if len(events) == 0 || events[0].Type != reins.EventRunStarted || events[len(events)-1].Type != reins.EventRunCompleted {
		t.Fatalf("events %v", events)
	}
	if next != events[len(events)-1].Seq {
		t.Fatalf("next %d", next)
	}
	typed, err := events[len(events)-1].Decode()
	if err != nil {
		t.Fatal(err)
	}
	if completed, ok := typed.(*reins.RunCompleted); !ok || !json.Valid(completed.Output) {
		t.Fatalf("typed %#v", typed)
	}
	again, err := client.Cancel(ctx, snapshot.Run)
	if err != nil || again.Status != reins.StatusCompleted {
		t.Fatalf("cancel of a finished run: %+v %v", again, err)
	}
	_, err = client.Start(ctx, reins.StartParams{
		Run:    snapshot.Run,
		Task:   reins.Task{Input: 1},
		Config: reins.RunConfig{Controller: reins.Hosted("finisher")},
	})
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeConflict || failure.DataString("reason") != "run_exists" {
		t.Fatalf("start with a taken run ID: %v", err)
	}
	_, _, err = client.Events(ctx, "no-such-run", 0)
	if !reins.IsCode(err, reins.CodeNotFound) || !errors.Is(err, reins.NewError(reins.CodeNotFound, "")) {
		t.Fatalf("events of an unknown run: %v", err)
	}
}

// TestPendingRequestKeepsTheWireForm decodes pending requests and encodes them again: an empty
// list or object the runtime sent stays empty, and an absent member stays absent.
func TestPendingRequestKeepsTheWireForm(t *testing.T) {
	for _, wire := range []string{
		`{"kind":"approval","id":"req_1","seq":3,"tool":"workspace.read","effects":[],"paths":[],"base_hashes":{}}`,
		`{"kind":"approval","id":"req_2","seq":4,"tool":"workspace.write","effects":["fs.write"],"paths":["a.txt"],"base_hashes":{"a.txt":null}}`,
		`{"kind":"input","id":"req_3","seq":5,"prompt":"Which one?"}`,
	} {
		var pending reins.PendingRequest
		if err := json.Unmarshal([]byte(wire), &pending); err != nil {
			t.Fatal(err)
		}
		again, err := json.Marshal(pending)
		if err != nil {
			t.Fatal(err)
		}
		var want, got any
		_ = json.Unmarshal([]byte(wire), &want)
		_ = json.Unmarshal(again, &got)
		if wantText, gotText := string(mustMarshal(t, want)), string(mustMarshal(t, got)); wantText != gotText {
			t.Fatalf("round trip of %s gave %s", wantText, gotText)
		}
	}
}
