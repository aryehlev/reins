package reins

// How many deltas wait behind one that is sent again under a lease: at most 64 and 1 MiB. The oldest are
// dropped, the reply never.

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"
)

// newRouteLease is a lease of a leaser without a connection: route hands it what the served
// half writes, and nothing is posted.
func newRouteLease(logs *[]string) (*leaser, *heldLease) {
	h := &httpConn{opts: HTTPOptions{Logf: func(format string, args ...any) {
		*logs = append(*logs, fmt.Sprintf(format, args...))
	}}}
	l := &leaser{h: h, leases: map[string]*heldLease{}, requests: map[requestKey]*heldLease{}}
	held := &heldLease{l: l, lease: "l1", request: "c1", wake: make(chan struct{}, 1)}
	l.leases[held.lease] = held
	return l, held
}

// queuedSteps are the steps of the deltas waiting in held's queue, and whether the last item is
// the reply.
func queuedSteps(t *testing.T, held *heldLease) (steps []int, reply bool, bytes int) {
	t.Helper()
	for i, item := range held.queue {
		if !item.delta {
			if i != len(held.queue)-1 {
				t.Fatalf("the reply is not last: item %d of %d", i, len(held.queue))
			}
			reply = true
			continue
		}
		var message struct {
			Delta struct{ Step int } `json:"delta"`
		}
		if err := json.Unmarshal(item.line, &message); err != nil {
			t.Fatal(err)
		}
		steps = append(steps, message.Delta.Step)
		bytes += len(item.line)
	}
	return steps, reply, bytes
}

func dropLogs(logs []string) int {
	n := 0
	for _, line := range logs {
		if strings.Contains(line, "the oldest waiting deltas are dropped") {
			n++
		}
	}
	return n
}

func deltaLine(step, pad int) []byte {
	return []byte(fmt.Sprintf(`{"v":1,"id":"l1","delta":{"step":%d,"pad":%q}}`, step, strings.Repeat("x", pad)))
}

// TestLeaseRouteBoundsWaitingDeltas: while nothing is posted (the runtime does not take the
// deltas), at most maxWaitingDeltas deltas of at most maxWaitingDeltaBytes together wait for a
// lease; the oldest make room for a new one, the dropping is logged once until a delta is taken
// again, a delta larger than the byte bound waits alone, and the reply is never dropped.
func TestLeaseRouteBoundsWaitingDeltas(t *testing.T) {
	t.Run("count", func(t *testing.T) {
		var logs []string
		l, held := newRouteLease(&logs)
		for step := range 500 {
			l.route(deltaLine(step, 0))
		}
		steps, _, bytes := queuedSteps(t, held)
		if len(steps) != maxWaitingDeltas || steps[0] != 500-maxWaitingDeltas || steps[len(steps)-1] != 499 {
			t.Fatalf("%d deltas wait: %v", len(steps), steps)
		}
		if held.deltaBytes != bytes || dropLogs(logs) != 1 {
			t.Fatalf("deltaBytes %d for %d bytes, %d drop logs: %q", held.deltaBytes, bytes, dropLogs(logs), logs)
		}
		// The reply joins a full backlog and is kept; nothing is routed after it.
		l.route([]byte(`{"v":1,"id":"l1","value":"done"}`))
		l.route(deltaLine(500, 0))
		steps, reply, _ := queuedSteps(t, held)
		if !reply || len(steps) != maxWaitingDeltas || steps[len(steps)-1] != 499 {
			t.Fatalf("after the reply: %d deltas wait, reply %v", len(steps), reply)
		}
	})
	t.Run("bytes", func(t *testing.T) {
		var logs []string
		l, held := newRouteLease(&logs)
		for step := range 40 {
			l.route(deltaLine(step, 100_000))
		}
		steps, _, bytes := queuedSteps(t, held)
		if len(steps) != 10 || steps[0] != 30 || steps[9] != 39 || bytes > maxWaitingDeltaBytes || held.deltaBytes != bytes {
			t.Fatalf("%d deltas of %d bytes wait (deltaBytes %d): %v", len(steps), bytes, held.deltaBytes, steps)
		}
		// A delta larger than the bound waits alone, and the next one replaces it.
		l.route(deltaLine(40, maxWaitingDeltaBytes))
		if steps, _, _ := queuedSteps(t, held); len(steps) != 1 || steps[0] != 40 {
			t.Fatalf("after a large delta: %v", steps)
		}
		l.route(deltaLine(41, 0))
		if steps, _, bytes := queuedSteps(t, held); len(steps) != 1 || steps[0] != 41 || held.deltaBytes != bytes {
			t.Fatalf("after a small delta: %v (deltaBytes %d)", steps, held.deltaBytes)
		}
		if dropLogs(logs) != 1 {
			t.Fatalf("%d drop logs: %q", dropLogs(logs), logs)
		}
		// Once a delta is taken (send clears dropping), a later outage is logged again.
		held.mu.Lock()
		held.dropping = false
		held.mu.Unlock()
		for step := range maxWaitingDeltas + 1 {
			l.route(deltaLine(100+step, 0))
		}
		if dropLogs(logs) != 2 {
			t.Fatalf("%d drop logs: %q", dropLogs(logs), logs)
		}
	})
}
