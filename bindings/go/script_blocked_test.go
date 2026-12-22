package reins

// A script that waits for something else than its context is found out, and one that computes is not.

import (
	"context"
	"encoding/json"
	"errors"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

const awaitedPrefix = "the script awaited something other than its context; scripts may only await ctx calls (it was blocked in `"

// decideBlocked decides the start of script with a context that ends after timeout.
func decideBlocked(t *testing.T, script *ScriptController, timeout time.Duration, state string, event string) (Decision, error, time.Duration) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	var decoded ControllerEvent
	if err := json.Unmarshal([]byte(event), &decoded); err != nil {
		t.Fatal(err)
	}
	started := time.Now()
	decision, err := script.Decide(ctx, DecideCall{ID: "r/0", Run: "r", Input: json.RawMessage(`{}`), State: json.RawMessage(state), Event: decoded})
	return decision, err, time.Since(started)
}

// busy computes for d without waiting on anything.
func busy(d time.Duration) int {
	n := 0
	for started := time.Now(); time.Since(started) < d; n++ {
	}
	return n
}

func TestBlockedScriptFailsPromptly(t *testing.T) {
	release := make(chan struct{})
	var held sync.Mutex
	held.Lock()
	var group sync.WaitGroup
	group.Add(1)
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		close(release)
		held.Unlock()
		group.Done()
		_ = listener.Close()
	})
	cases := []struct {
		name  string
		state string
		block func()
	}{
		{"a channel", "chan receive", func() { <-release }},
		{"a nil channel", "chan receive (nil chan)", func() {
			var never chan int
			<-never
		}},
		{"an empty select", "select (no cases)", func() { select {} }},
		{"a sleep", "sleep", func() { time.Sleep(time.Hour) }},
		{"a mutex", "sync.Mutex.Lock", func() { held.Lock(); held.Unlock() }},
		{"a wait group", "sync.WaitGroup.Wait", func() { group.Wait() }},
		{"the network", "IO wait", func() {
			if conn, err := listener.Accept(); err == nil {
				_ = conn.Close()
			}
		}},
		{"a child that is blocked", "chan receive", func() {
			child := make(chan struct{})
			go func() {
				<-release
				close(child)
			}()
			<-child
		}},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			script := Script(func(ctx *ScriptContext) (Outcome, error) {
				c.block()
				return ctx.Success(nil)
			}).WithBlockedLimit(50 * time.Millisecond)
			_, err, elapsed := decideBlocked(t, script, 10*time.Second, `{}`, `{"type":"start"}`)
			var failure *Error
			if !errors.As(err, &failure) || failure.Code != CodeInternal || ScriptErrorReason(err) != ScriptAwaitedOutside ||
				!strings.HasPrefix(failure.Message, awaitedPrefix) || !strings.Contains(failure.Message, "`"+c.state+"` for 50ms)") {
				t.Fatalf("decided with %v after %s", err, elapsed)
			}
			if elapsed > 3*time.Second {
				t.Fatalf("detected after %s", elapsed)
			}
		})
	}
}

func TestComputingScriptIsNotBlocked(t *testing.T) {
	script := Script(func(ctx *ScriptContext) (Outcome, error) {
		return ctx.Success(busy(300 * time.Millisecond))
	}).WithBlockedLimit(50 * time.Millisecond)
	decision, err, _ := decideBlocked(t, script, 10*time.Second, `{}`, `{"type":"start"}`)
	if err != nil || decision.Action.Type != ActionFinish {
		t.Fatalf("decided %+v, %v", decision.Action, err)
	}
}

func TestWaitingOnAComputingChildIsNotBlocked(t *testing.T) {
	script := Script(func(ctx *ScriptContext) (Outcome, error) {
		result := make(chan int)
		go func() {
			// A grandchild computes; the child waits for it.
			inner := make(chan int)
			go func() { inner <- busy(300 * time.Millisecond) }()
			result <- <-inner
		}()
		return ctx.Success(<-result)
	}).WithBlockedLimit(50 * time.Millisecond)
	decision, err, _ := decideBlocked(t, script, 10*time.Second, `{}`, `{"type":"start"}`)
	if err != nil || decision.Action.Type != ActionFinish {
		t.Fatalf("decided %+v, %v", decision.Action, err)
	}
}

func TestBlockedAfterJournaledSteps(t *testing.T) {
	release := make(chan struct{})
	t.Cleanup(func() { close(release) })
	var steps atomic.Int32
	script := Script(func(ctx *ScriptContext) (Outcome, error) {
		for i := 0; i < 2; i++ {
			if _, err := ctx.Tool("probe", map[string]any{"i": i}); err != nil {
				return Outcome{}, err
			}
			steps.Add(1)
		}
		<-release
		return ctx.Success(nil)
	}).WithBlockedLimit(50 * time.Millisecond)
	digest := func(i int) string { return argsDigest(map[string]any{"i": i}) }
	state := `{"journal":[{"type":"tool","name":"probe","value":1,"args":"` + digest(0) + `"}],"pending":{"type":"tool","name":"probe","args":"` + digest(1) + `"}}`
	original := state
	_, err, elapsed := decideBlocked(t, script, 10*time.Second, state, `{"type":"tool","name":"probe","value":2}`)
	if ScriptErrorReason(err) != ScriptAwaitedOutside || steps.Load() != 2 || elapsed > 3*time.Second {
		t.Fatalf("decided with %v after %d steps and %s", err, steps.Load(), elapsed)
	}
	if state != original {
		t.Fatal("the state changed")
	}
}

func TestZeroLimitDisables(t *testing.T) {
	release := make(chan struct{})
	t.Cleanup(func() { close(release) })
	script := Script(func(ctx *ScriptContext) (Outcome, error) {
		<-release
		return ctx.Success(nil)
	})
	if script.BlockedLimit() != DefaultBlockedLimit {
		t.Fatalf("the default limit is %s", script.BlockedLimit())
	}
	for given, want := range map[time.Duration]time.Duration{0: 0, -time.Second: 0, time.Nanosecond: MinBlockedLimit, time.Hour: MaxBlockedLimit, 2 * time.Second: 2 * time.Second} {
		if got := script.WithBlockedLimit(given).BlockedLimit(); got != want {
			t.Errorf("WithBlockedLimit(%s) is %s, want %s", given, got, want)
		}
	}
	_, err, _ := decideBlocked(t, script.WithBlockedLimit(0), 300*time.Millisecond, `{}`, `{"type":"start"}`)
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("decided with %v", err)
	}
}

func TestDumpParser(t *testing.T) {
	dump, err := os.ReadFile(filepath.Join("testdata", "goroutines-states.txt"))
	if err != nil {
		t.Fatal(err)
	}
	goroutines := parseGoroutines(dump)
	want := map[int64]goroutineState{
		7:  {state: "running"},
		18: {state: "chan receive, 2 minutes", parent: 7},
		19: {state: "running, locked to thread", parent: 18},
		20: {state: "select (no cases)", parent: 19},
		21: {state: "sync.Mutex.Lock, 3 minutes, locked to thread"},
		22: {state: "GC worker (idle)", parent: 1},
		23: {state: "IO wait", parent: 18},
		24: {state: "chan send (nil chan)", parent: 18},
	}
	if len(goroutines) != len(want) {
		t.Fatalf("parsed %v", goroutines)
	}
	for id, entry := range want {
		if goroutines[id] != entry {
			t.Errorf("goroutine %d: %+v, want %+v", id, goroutines[id], entry)
		}
	}
	// 18 waits, but its child 19 runs.
	if state, blocked := blockedIn(goroutines, 18); blocked {
		t.Fatalf("18 is blocked in %s", state)
	}
	// Once 19 sleeps, 18 and all its descendants wait.
	goroutines[19] = goroutineState{state: "sleep", parent: 18}
	if state, blocked := blockedIn(goroutines, 18); !blocked || state != "chan receive" {
		t.Fatalf("18: %q, %v", state, blocked)
	}
	if state, blocked := blockedIn(goroutines, 21); !blocked || state != "sync.Mutex.Lock" {
		t.Fatalf("21: %q, %v", state, blocked)
	}
	for _, id := range []int64{7, 22, 99} {
		if state, blocked := blockedIn(goroutines, id); blocked {
			t.Errorf("%d is blocked in %s", id, state)
		}
	}
	for state, want := range map[string]bool{
		"chan receive": true, "chan send": true, "select": true, "sleep": true, "IO wait": true, "semacquire": true,
		"sync.RWMutex.RLock": true, "sync.Cond.Wait": true, "syscall": true, "select, 5 minutes": true,
		"running": false, "runnable": false, "GC assist wait": false, "preempted": false, "": false, "copystack": false,
	} {
		if parked(state) != want {
			t.Errorf("parked(%q) is %v", state, !want)
		}
	}
	if _, _, ok := goroutineHeader([]byte("goroutine x [running]:")); ok {
		t.Error("a header without an ID")
	}
	if _, _, ok := goroutineHeader([]byte("goroutine 5 running:")); ok {
		t.Error("a header without a state")
	}
}

// TestDumpFormatOfThisToolchain is a canary: goroutines in each parked state, and one that
// computes, are classified from a real dump. When a Go release changes the format of
// runtime.Stack, it fails, and the parser needs an update.
func TestDumpFormatOfThisToolchain(t *testing.T) {
	if currentGoroutineID() == 0 {
		t.Fatal("the ID of this goroutine cannot be read")
	}
	release := make(chan struct{})
	var held sync.Mutex
	held.Lock()
	var group sync.WaitGroup
	group.Add(1)
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	var stop sync.WaitGroup
	defer func() {
		close(release)
		held.Unlock()
		group.Done()
		_ = listener.Close()
		stop.Wait()
	}()
	type started struct {
		id   int64
		want string
	}
	ids := make(chan started)
	launch := func(want string, wait func()) {
		stop.Add(1)
		go func() {
			defer stop.Done()
			ids <- started{currentGoroutineID(), want}
			wait()
		}()
	}
	launch("chan receive", func() { <-release })
	launch("select", func() {
		select {
		case <-release:
		case <-time.After(time.Hour):
		}
	})
	launch("sleep", func() {
		for {
			select {
			case <-release:
				return
			default:
				time.Sleep(20 * time.Millisecond)
			}
		}
	})
	launch("sync.Mutex.Lock", func() { held.Lock(); held.Unlock() })
	launch("sync.WaitGroup.Wait", func() { group.Wait() })
	launch("IO wait", func() {
		if conn, err := listener.Accept(); err == nil {
			_ = conn.Close()
		}
	})
	launch("", func() {
		for {
			select {
			case <-release:
				return
			default:
				busy(time.Millisecond)
			}
		}
	})
	expected := map[int64]string{}
	for range 7 {
		s := <-ids
		if s.id == 0 {
			t.Fatal("a goroutine ID cannot be read")
		}
		expected[s.id] = s.want
	}
	deadline := time.Now().Add(5 * time.Second)
	for {
		goroutines := parseGoroutines(goroutineDump())
		wrong := []string{}
		for id, want := range expected {
			state, blocked := blockedIn(goroutines, id)
			if (want == "") == blocked || (blocked && state != want) {
				wrong = append(wrong, goroutines[id].state+" (want "+want+")")
			}
		}
		if len(wrong) == 0 {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("misclassified: %v", wrong)
		}
		time.Sleep(10 * time.Millisecond)
	}
}
