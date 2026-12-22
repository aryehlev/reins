package reins_test

// Client.Wait close to its deadline asks a few times, not again and again.

import (
	"context"
	"errors"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// Wait on a run that stays running, with a deadline closer than the 50 ms it leaves for the
// reply, asks for the result a few times (the waits shrink to nothing as the deadline nears)
// instead of polling until the deadline passes.
func TestWaitDoesNotPollNearItsDeadline(t *testing.T) {
	release := make(chan struct{})
	t.Cleanup(func() { close(release) })
	blocking := reins.NewTool(reins.ToolSpec{
		Name: "block", Description: "Blocks until the test ends.", InputSchema: map[string]any{"type": "object"},
	}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		select {
		case <-release:
		case <-ctx.Done():
		}
		return reins.ToolResult{Value: true}, nil
	})
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		if _, err := ctx.Tool("block", map[string]any{}); err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(true)
	})
	tr := newTracer(t)
	var results atomic.Int64
	client, _ := connect(t, reins.Options{
		Controllers: map[string]reins.Controller{"script": script},
		Tools:       []reins.Tool{blocking},
		Trace: func(direction string, line []byte) {
			if direction == "send" && strings.Contains(string(line), `"op":"result"`) {
				results.Add(1)
			}
			tr.trace(direction, line)
		},
	})
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Hosted("script"), Tools: []string{"block"}, Policy: reins.StaticPolicy(reins.DecisionAllow),
	}})
	if err != nil {
		t.Fatal(err)
	}
	// The run reaches its tool call and stays running.
	if _, err := client.Result(ctx, snapshot.Run, reins.Wait(200*time.Millisecond)); err != nil {
		t.Fatal(err)
	}
	for _, within := range []time.Duration{45 * time.Millisecond, 120 * time.Millisecond} {
		before := results.Load()
		short, cancel := context.WithTimeout(context.Background(), within)
		started := time.Now()
		result, err := client.Wait(short, snapshot.Run)
		cancel()
		if !errors.Is(err, context.DeadlineExceeded) || result.Status != reins.StatusRunning {
			t.Fatalf("Wait within %v: %+v, %v", within, result, err)
		}
		if elapsed := time.Since(started); elapsed > within+time.Second {
			t.Fatalf("Wait within %v returned after %v", within, elapsed)
		}
		if sent := results.Load() - before; sent > 3 {
			t.Fatalf("Wait within %v sent %d result requests; at most 3", within, sent)
		}
	}
}
