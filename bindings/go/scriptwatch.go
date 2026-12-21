package reins

import (
	"bytes"
	"runtime"
	"strconv"
	"strings"
	"sync/atomic"
	"time"
)

// DefaultBlockedLimit is how long a script may stay blocked on something other than its context
// before its decide call fails (ScriptController.WithBlockedLimit).
const DefaultBlockedLimit = time.Second

// MinBlockedLimit and MaxBlockedLimit are the bounds WithBlockedLimit clamps a limit other than 0
// into.
const (
	MinBlockedLimit = 10 * time.Millisecond
	MaxBlockedLimit = 10 * time.Minute
)

const (
	// watchFirstSample is how long the watcher waits before its first sample: nearly every
	// decision ends sooner, and then nothing is sampled.
	watchFirstSample = 10 * time.Millisecond
	// watchMaxInterval is the longest interval between two samples.
	watchMaxInterval = 100 * time.Millisecond
	// watchFirstDump and watchMaxDump bound the buffer of a goroutine dump; a dump that does not
	// fit in watchMaxDump is not classified.
	watchFirstDump = 64 << 10
	watchMaxDump   = 16 << 20
)

// goroutineState is what a goroutine dump says of one goroutine: its state and the goroutine
// that created it (0 when the dump does not say).
type goroutineState struct {
	state  string
	parent int64
}

// currentGoroutineID is the ID of the calling goroutine, or 0 when its stack header cannot be
// read. The header of runtime.Stack is "goroutine <id> [<state>]:".
func currentGoroutineID() int64 {
	var buf [64]byte
	n := runtime.Stack(buf[:], false)
	id, _, ok := goroutineHeader(buf[:n])
	if !ok {
		return 0
	}
	return id
}

// goroutineHeader reads a line "goroutine <id> ... [<state>]:" of a dump.
func goroutineHeader(line []byte) (id int64, state string, ok bool) {
	rest, found := bytes.CutPrefix(line, []byte("goroutine "))
	if !found {
		return 0, "", false
	}
	end := 0
	for end < len(rest) && rest[end] >= '0' && rest[end] <= '9' {
		end++
	}
	id, err := strconv.ParseInt(string(rest[:end]), 10, 64)
	if err != nil || id <= 0 {
		return 0, "", false
	}
	open := bytes.IndexByte(rest[end:], '[')
	if open < 0 {
		return 0, "", false
	}
	text := rest[end+open+1:]
	closing := bytes.IndexByte(text, ']')
	if closing < 0 {
		return 0, "", false
	}
	return id, string(text[:closing]), true
}

// parseGoroutines reads a dump of runtime.Stack(buf, true): each goroutine's state and creator,
// from the lines "goroutine N [state]:" and "created by ... in goroutine P".
func parseGoroutines(dump []byte) map[int64]goroutineState {
	goroutines := map[int64]goroutineState{}
	var current int64
	for _, line := range bytes.Split(dump, []byte("\n")) {
		if id, state, ok := goroutineHeader(line); ok {
			current = id
			goroutines[id] = goroutineState{state: state}
			continue
		}
		if current == 0 || !bytes.HasPrefix(line, []byte("created by ")) {
			continue
		}
		at := bytes.LastIndex(line, []byte(" in goroutine "))
		if at < 0 {
			continue
		}
		parent, err := strconv.ParseInt(strings.TrimSpace(string(line[at+len(" in goroutine "):])), 10, 64)
		if err != nil {
			continue
		}
		entry := goroutines[current]
		entry.parent = parent
		goroutines[current] = entry
	}
	return goroutines
}

// parkedStates are the beginnings of the states of a goroutine that waits for something: a
// channel, a select, a sleep, the network, a semaphore, a sync primitive or a system call.
var parkedStates = []string{"chan receive", "chan send", "select", "sleep", "IO wait", "semacquire", "sync.", "syscall"}

// baseState is a state without the suffixes ", locked to thread" and ", N minutes".
func baseState(state string) string {
	state = strings.TrimSuffix(state, ", locked to thread")
	if at := strings.LastIndex(state, ", "); at >= 0 && strings.HasSuffix(state, " minutes") {
		state = state[:at]
	}
	return state
}

// parked reports whether a goroutine in state waits; running, runnable, the GC states and any
// state this list does not know do not.
func parked(state string) bool {
	state = baseState(state)
	for _, prefix := range parkedStates {
		if strings.HasPrefix(state, prefix) {
			return true
		}
	}
	return false
}

// blockedIn is the state of the script goroutine when it and every live goroutine it created,
// directly or not, wait; ok is false when one of them may make progress or the script goroutine
// is not in the dump.
func blockedIn(goroutines map[int64]goroutineState, script int64) (state string, ok bool) {
	own, found := goroutines[script]
	if !found || !parked(own.state) {
		return "", false
	}
	// Descendants: walk each goroutine's creators up to the script goroutine.
	for id, entry := range goroutines {
		if id == script {
			continue
		}
		for parent, hops := entry.parent, 0; parent != 0 && hops < len(goroutines); hops++ {
			if parent == script {
				if !parked(entry.state) {
					return "", false
				}
				break
			}
			parent = goroutines[parent].parent
		}
	}
	return baseState(own.state), true
}

// goroutineDump is runtime.Stack of every goroutine, or nil when it does not fit in watchMaxDump.
func goroutineDump() []byte {
	for size := watchFirstDump; size <= watchMaxDump; size *= 2 {
		buf := make([]byte, size)
		if n := runtime.Stack(buf, true); n < size {
			return buf[:n]
		}
	}
	return nil
}

// scriptWatch watches the goroutine of one decision's script. fired is closed when the script
// stayed blocked for the limit; state is then the state it was blocked in.
type scriptWatch struct {
	fired chan struct{}
	stop  chan struct{}
	state string
}

// watchScript starts watching the script goroutine whose ID the script stores into id (0 until
// then, or when the ID cannot be read: the watcher then never fires). Stop it with close(stop).
func watchScript(limit time.Duration, id *atomic.Int64) *scriptWatch {
	watch := &scriptWatch{fired: make(chan struct{}), stop: make(chan struct{})}
	interval := min(limit/4, watchMaxInterval)
	go func() {
		timer := time.NewTimer(watchFirstSample)
		defer timer.Stop()
		var since time.Time
		for {
			select {
			case <-watch.stop:
				return
			case <-timer.C:
			}
			state, blocked := "", false
			if script := id.Load(); script != 0 {
				if dump := goroutineDump(); dump != nil {
					state, blocked = blockedIn(parseGoroutines(dump), script)
				}
			}
			now := time.Now()
			switch {
			case !blocked:
				since = time.Time{}
			case since.IsZero():
				since = now
			case now.Sub(since) >= limit:
				watch.state = state
				close(watch.fired)
				return
			}
			timer.Reset(interval)
		}
	}()
	return watch
}
