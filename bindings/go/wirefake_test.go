package reins_test

// The fake runtime and the helpers of the tests that look at single messages.

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// wireFake is a runtime played by the test over in-memory pipes. It answers hello and records
// every other line the host sends without answering it: the test decides what, if anything,
// comes back. Unlike attachFake it never blocks the host's writer, however many lines arrive,
// and it never closes its output on its own.
type wireFake struct {
	t        *testing.T
	toHost   *io.PipeWriter
	fromHost *io.PipeReader

	mu       sync.Mutex
	received []map[string]any
	// lines are the received lines as they were sent, in the order of received.
	lines  []string
	notify chan struct{}
	logs   []string
	ended  chan struct{}
	// listed are the host capabilities the fake's hello result lists besides AllCapabilities.
	listed []string
}

// attachWire connects a client to a wireFake. The fake answers hello with every capability.
func attachWire(t *testing.T, opts reins.Options) (*reins.Client, *wireFake) {
	t.Helper()
	return attachWireListing(t, opts)
}

// attachWireListing is attachWire with a fake whose hello result also lists the host
// capabilities given (provide, artifacts, ...).
func attachWireListing(t *testing.T, opts reins.Options, listed ...string) (*reins.Client, *wireFake) {
	t.Helper()
	hostReader, toHost := io.Pipe()
	fromHost, hostWriter := io.Pipe()
	fake := &wireFake{t: t, toHost: toHost, fromHost: fromHost, notify: make(chan struct{}, 1), ended: make(chan struct{}), listed: listed}
	go fake.read()
	if opts.Logf == nil {
		opts.Logf = func(format string, args ...any) {
			fake.mu.Lock()
			defer fake.mu.Unlock()
			fake.logs = append(fake.logs, strings.SplitN(fmt.Sprintf(format, args...), "\n", 2)[0])
		}
	}
	tr := newTracer(t)
	if opts.Trace == nil {
		opts.Trace = tr.trace
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	client, err := reins.Attach(ctx, hostReader, hostWriter, opts)
	if err != nil {
		t.Fatalf("Attach: %v", err)
	}
	t.Cleanup(func() {
		client.Close()
		toHost.Close()
		tr.check()
	})
	return client, fake
}

func (f *wireFake) read() {
	defer close(f.ended)
	scanner := bufio.NewScanner(f.fromHost)
	scanner.Buffer(make([]byte, 1<<20), 1<<25)
	for scanner.Scan() {
		var message map[string]any
		if err := json.Unmarshal(scanner.Bytes(), &message); err != nil {
			f.t.Errorf("the host sent a line that is not JSON: %q", scanner.Text())
			continue
		}
		if message["op"] == "hello" {
			f.send(map[string]any{"v": 1, "id": message["id"], "result": map[string]any{
				"protocol":     1,
				"runtime":      map[string]any{"name": "wire-fake", "version": "0"},
				"capabilities": append(append([]string(nil), reins.AllCapabilities...), f.listed...),
			}})
			continue
		}
		f.mu.Lock()
		f.received = append(f.received, message)
		f.lines = append(f.lines, scanner.Text())
		f.mu.Unlock()
		select {
		case f.notify <- struct{}{}:
		default:
		}
	}
}

func (f *wireFake) send(message any) {
	data, err := json.Marshal(message)
	if err != nil {
		f.t.Errorf("encoding a fake message: %v", err)
		return
	}
	f.sendLine(string(data))
}

func (f *wireFake) sendLine(line string) {
	if _, err := io.WriteString(f.toHost, line+"\n"); err != nil {
		f.t.Logf("writing to the host: %v", err)
	}
}

// all is every line received so far.
func (f *wireFake) all() []map[string]any {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]map[string]any(nil), f.received...)
}

// line is the received line at index as it was sent.
func (f *wireFake) line(index int) string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.lines[index]
}

// await returns the first received line, at index from or later, that matches; it fails the
// test after the timeout.
func (f *wireFake) await(from int, within time.Duration, match func(map[string]any) bool) (map[string]any, int) {
	f.t.Helper()
	deadline := time.Now().Add(within)
	for {
		lines := f.all()
		for index := from; index < len(lines); index++ {
			if match(lines[index]) {
				return lines[index], index
			}
		}
		if time.Now().After(deadline) {
			f.t.Fatalf("the host did not send the expected line; it sent %v", lines[from:])
			return nil, -1
		}
		select {
		case <-f.notify:
		case <-time.After(20 * time.Millisecond):
		}
	}
}

// op matches a request with the op.
func op(name string) func(map[string]any) bool {
	return func(message map[string]any) bool { return message["op"] == name }
}

// replyTo matches a reply (no op) to the request id.
func replyTo(id string) func(map[string]any) bool {
	return func(message map[string]any) bool {
		_, hasOp := message["op"]
		return !hasOp && message["id"] == id
	}
}

func (f *wireFake) logged() string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return strings.Join(f.logs, "\n")
}

// goroutines counts the goroutines once the count has settled below a bound, or returns the
// last count after the timeout.
func goroutinesSettle(atMost int, within time.Duration) int {
	deadline := time.Now().Add(within)
	for {
		runtime.GC()
		n := runtime.NumGoroutine()
		if n <= atMost || time.Now().After(deadline) {
			return n
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// baseline is the goroutine count of a quiet process: other tests' leftovers settle first.
func goroutineBaseline() int {
	previous := -1
	for i := 0; i < 50; i++ {
		n := runtime.NumGoroutine()
		if n == previous {
			return n
		}
		previous = n
		time.Sleep(20 * time.Millisecond)
	}
	return runtime.NumGoroutine()
}

// goroutineDump is the stacks of every goroutine, for a failure message.
func goroutineDump() string {
	buffer := make([]byte, 1<<20)
	return string(buffer[:runtime.Stack(buffer, true)])
}
