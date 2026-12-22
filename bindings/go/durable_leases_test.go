package reins_test

// Leases of a client that serves over HTTP while the runtime does not answer: replies, renewals and deltas
// are sent again, in order and within bounds, and the handler keeps its work.

import (
	"context"
	"encoding/json"
	"fmt"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/httpruntime"
)

// durableServer is a lease endpoint whose reply and renewal steps fail at the transport level
// (the connection closes without an answer) a set number of times, as while the runtime
// restarts.
type durableServer struct {
	*rawServer
	mu            sync.Mutex
	announcements []map[string]any
	leased        bool
	failReplies   int
	failRenewals  int
	replies       []time.Time
	renewals      []time.Time
	replied       chan string
}

func newDurableServer(t *testing.T, failReplies, failRenewals int, expiresMS int, request string) *durableServer {
	s := &durableServer{failReplies: failReplies, failRenewals: failRenewals, replied: make(chan string, 1)}
	s.rawServer = newRawServer(t, func(r *rawRequest, conn *rawConn) {
		s.mu.Lock()
		defer s.mu.Unlock()
		switch {
		case strings.HasSuffix(r.Target, "/hello"):
			var announcement map[string]any
			_ = json.Unmarshal(r.Body, &announcement)
			s.announcements = append(s.announcements, announcement)
			conn.write(jsonAnswer(200, `{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail","durable_leases"]}`))
		case strings.HasSuffix(r.Target, "/lease"):
			if s.leased {
				s.mu.Unlock()
				time.Sleep(50 * time.Millisecond)
				s.mu.Lock()
				conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
				return
			}
			s.leased = true
			conn.write(jsonAnswer(200, `{"lease":"l-1","expires_in_ms":`+itoa(expiresMS)+`,"request":`+request+`}`))
		case strings.HasSuffix(r.Target, "/renew"):
			s.renewals = append(s.renewals, time.Now())
			if len(s.renewals) <= s.failRenewals {
				return // closed without an answer
			}
			conn.write(jsonAnswer(200, `{"expires_in_ms":`+itoa(expiresMS)+`}`))
		case strings.HasSuffix(r.Target, "/reply"):
			s.replies = append(s.replies, time.Now())
			if len(s.replies) <= s.failReplies {
				return // closed without an answer
			}
			conn.write(jsonAnswer(200, `{}`))
			select {
			case s.replied <- string(r.Body):
			default:
			}
		default:
			conn.write(jsonAnswer(200, `{}`))
		}
	})
	return s
}

func itoa(n int) string {
	text, _ := json.Marshal(n)
	return string(text)
}

// gaps are the times between consecutive attempts.
func gaps(times []time.Time) []time.Duration {
	var out []time.Duration
	for i := 1; i < len(times); i++ {
		out = append(out, times[i].Sub(times[i-1]))
	}
	return out
}

// TestHTTPWorkerAnnouncesDurableLeases: a client that serves over HTTP lists the worker
// capability durable_leases in its announcement (revision 1.4), but the capability is the
// runtime's and the worker's only: it is never part of the client's Capabilities.
func TestHTTPWorkerAnnouncesDurableLeases(t *testing.T) {
	server := newDurableServer(t, 0, 0, 30000, invokeRequest("c1", "once", "{}"))
	tool := reins.NewTool(reins.ToolSpec{Name: "once", Description: "Answers."},
		func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{Value: "done"}, nil
		})
	client, err := reins.ConnectHTTP(timeout(t), server.URL, httpruntime.NewToken(), reins.HTTPOptions{
		Worker: "w", Tools: []reins.Tool{tool}, Capabilities: []string{"tool", "finish", "fail"},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	server.mu.Lock()
	announcement := server.announcements[0]
	server.mu.Unlock()
	announced, _ := announcement["capabilities"].([]any)
	if !slices.Contains(announced, any(reins.CapDurableLeases)) || len(announced) != 4 {
		t.Fatalf("the announcement lists %v", announced)
	}
	if client.HasCapability(reins.CapDurableLeases) || slices.Contains(client.Capabilities(), reins.CapDurableLeases) {
		t.Fatalf("the client's capabilities hold durable_leases: %v", client.Capabilities())
	}
	if slices.Contains(reins.AllCapabilities, reins.CapDurableLeases) {
		t.Fatal("durable_leases is a capability of runs")
	}
}

// TestHTTPLeaseRepliesSurviveTransportFailures: a reply whose post fails at the transport level
// (the runtime restarting) is posted again with a growing delay, 50 ms doubling, until it is
// taken; the tool of a call that is not idempotent ran once.
func TestHTTPLeaseRepliesSurviveTransportFailures(t *testing.T) {
	server := newDurableServer(t, 4, 0, 30000, invokeRequest("c1", "charge", "{}"))
	var calls atomic.Int32
	tool := reins.NewTool(reins.ToolSpec{Name: "charge", Description: "Not idempotent."},
		func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			calls.Add(1)
			return reins.ToolResult{Value: "charged"}, nil
		})
	client, err := reins.ConnectHTTP(timeout(t), server.URL, httpruntime.NewToken(), reins.HTTPOptions{
		Worker: "w", Tools: []reins.Tool{tool}, Leases: 1,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	select {
	case body := <-server.replied:
		if !strings.Contains(body, `"charged"`) {
			t.Fatalf("the reply: %s", body)
		}
	case <-time.After(20 * time.Second):
		t.Fatal("the reply was not posted again")
	}
	server.mu.Lock()
	between := gaps(server.replies)
	server.mu.Unlock()
	if calls.Load() != 1 || len(between) != 4 {
		t.Fatalf("%d calls, %d attempts", calls.Load(), len(between)+1)
	}
	// 50, 100, 200 and 400 ms: the delay grows (a fixed delay would keep the gaps alike).
	if between[0] > 400*time.Millisecond || between[3] < 2*between[0] {
		t.Fatalf("the gaps between the attempts are %v, want a delay doubling from 50 ms", between)
	}
}

// TestHTTPLeaseRenewalsSurviveTransportFailures: a renewal that fails at the transport level
// keeps the work: the handler is not cancelled, the renewal is tried again with a growing delay
// and the reply is posted once the runtime answers again.
func TestHTTPLeaseRenewalsSurviveTransportFailures(t *testing.T) {
	server := newDurableServer(t, 0, 3, 2000, invokeRequest("c1", "slow", "{}"))
	cancelled := make(chan error, 1)
	tool := reins.NewTool(reins.ToolSpec{Name: "slow", Description: "Takes longer than half its lease."},
		func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			select {
			case <-time.After(2500 * time.Millisecond):
				return reins.ToolResult{Value: "slow"}, nil
			case <-ctx.Done():
				cancelled <- ctx.Err()
				return reins.ToolResult{}, ctx.Err()
			}
		})
	client, err := reins.ConnectHTTP(timeout(t), server.URL, httpruntime.NewToken(), reins.HTTPOptions{
		Worker: "w", Tools: []reins.Tool{tool}, Leases: 1,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	select {
	case body := <-server.replied:
		if !strings.Contains(body, `"slow"`) {
			t.Fatalf("the reply: %s", body)
		}
	case err := <-cancelled:
		t.Fatalf("the handler was cancelled: %v", err)
	case <-time.After(20 * time.Second):
		t.Fatal("no reply")
	}
	server.mu.Lock()
	between := gaps(server.renewals)
	server.mu.Unlock()
	if len(between) < 3 || between[0] > 400*time.Millisecond || between[2] < 2*between[0] {
		t.Fatalf("the gaps between the renewals are %v, want a delay doubling from 50 ms after a failure", between)
	}
}

// stepServer is a lease endpoint that hands out the leases offered to it, one at a time, and
// whose steps fail at the transport level (the connection closes without an answer) as many
// times as fail says for "<lease>/<step>", as while the runtime restarts.
type stepServer struct {
	*rawServer
	mu       sync.Mutex
	offers   []string
	fail     map[string]int
	attempts map[string]int
	posts    map[string][]string
}

func newStepServer(t *testing.T) *stepServer {
	s := &stepServer{fail: map[string]int{}, attempts: map[string]int{}, posts: map[string][]string{}}
	s.rawServer = newRawServer(t, func(r *rawRequest, conn *rawConn) {
		s.mu.Lock()
		switch {
		case strings.HasSuffix(r.Target, "/hello"):
			s.mu.Unlock()
			conn.write(jsonAnswer(200, `{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail"]}`))
		case strings.HasSuffix(r.Target, "/lease"):
			if len(s.offers) == 0 {
				s.mu.Unlock()
				time.Sleep(50 * time.Millisecond)
				conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
				return
			}
			next := s.offers[0]
			s.offers = s.offers[1:]
			s.mu.Unlock()
			conn.write(jsonAnswer(200, next))
		default:
			parts := strings.Split(r.Target, "/")
			key := parts[5] + "/" + parts[6]
			s.attempts[key]++
			if s.fail[key] > 0 {
				s.fail[key]--
				s.mu.Unlock()
				return // closed without an answer
			}
			if parts[6] == "renew" {
				s.mu.Unlock()
				conn.write(jsonAnswer(200, `{"expires_in_ms":30000}`))
				return
			}
			s.posts[key] = append(s.posts[key], string(r.Body))
			s.mu.Unlock()
			conn.write(jsonAnswer(200, `{}`))
		}
	})
	return s
}

func (s *stepServer) offer(lease, request string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.offers = append(s.offers, `{"lease":"`+lease+`","expires_in_ms":30000,"request":`+request+`}`)
}

// await waits until done holds, under the server's lock.
func (s *stepServer) await(t *testing.T, what string, done func() bool) {
	t.Helper()
	deadline := time.Now().Add(30 * time.Second)
	for {
		s.mu.Lock()
		ok := done()
		s.mu.Unlock()
		if ok {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

// TestHTTPLeaseDeltasSurviveTransportFailures: a delta whose post fails at the transport level
// is posted again with a growing delay until it is taken, as a renewal and a reply are, and the
// deltas stay in order before the reply.
func TestHTTPLeaseDeltasSurviveTransportFailures(t *testing.T) {
	server := newStepServer(t)
	server.fail["l-d/delta"] = 2
	tool := reins.NewTool(reins.ToolSpec{Name: "durable", Description: "Reports and answers."},
		func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			progress(map[string]any{"step": 1})
			progress(map[string]any{"step": 2})
			return reins.ToolResult{Value: "kept"}, nil
		})
	client, err := reins.ConnectHTTP(timeout(t), server.URL, httpruntime.NewToken(), reins.HTTPOptions{
		Worker: "w", Tools: []reins.Tool{tool}, Leases: 1,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	server.offer("l-d", invokeRequest("c1", "durable", "{}"))
	server.await(t, "the reply of l-d", func() bool { return len(server.posts["l-d/reply"]) > 0 })
	server.mu.Lock()
	deltas, attempts, reply := server.posts["l-d/delta"], server.attempts["l-d/delta"], server.posts["l-d/reply"][0]
	server.mu.Unlock()
	if len(deltas) != 2 || !strings.Contains(deltas[0], `"step":1`) || !strings.Contains(deltas[1], `"step":2`) || attempts != 4 {
		t.Fatalf("%d attempts posted the deltas %v", attempts, deltas)
	}
	if !strings.Contains(reply, `"kept"`) || !strings.Contains(reply, `"id":"c1"`) {
		t.Fatalf("the reply: %s", reply)
	}
}

// TestHTTPLeaseDeltaBacklogIsBounded: while the runtime does not take a lease's deltas (a
// transport failure: it is restarting), the deltas the handler writes wait behind the one being
// sent again, but at most 64 of them: the oldest are dropped to make room for a new one (a delta
// is progress), the dropping is logged once, the newest arrive in order once the runtime answers
// again, and the reply is never dropped. TestLeaseRouteBoundsWaitingDeltas checks the byte bound.
func TestHTTPLeaseDeltaBacklogIsBounded(t *testing.T) {
	const count, most = 500, 64
	server := newStepServer(t)
	emitted, release := make(chan struct{}), make(chan struct{})
	tool := reins.NewTool(reins.ToolSpec{Name: "chatty", Description: "Reports often."},
		func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			for step := range count {
				progress(map[string]any{"step": step})
			}
			close(emitted)
			select {
			case <-release:
				return reins.ToolResult{Value: "done"}, nil
			case <-ctx.Done():
				return reins.ToolResult{}, ctx.Err()
			}
		})
	var logMu sync.Mutex
	var logs []string
	client, err := reins.ConnectHTTP(timeout(t), server.URL, httpruntime.NewToken(), reins.HTTPOptions{
		Worker: "w", Tools: []reins.Tool{tool}, Leases: 1, ShutdownTimeout: 500 * time.Millisecond,
		Logf: func(format string, args ...any) {
			logMu.Lock()
			defer logMu.Unlock()
			logs = append(logs, fmt.Sprintf(format, args...))
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	server.mu.Lock()
	server.fail["l-n/delta"] = 1 << 30
	server.mu.Unlock()
	server.offer("l-n", invokeRequest("c-n", "chatty", "{}"))
	select {
	case <-emitted:
	case <-time.After(30 * time.Second):
		t.Fatal("the handler did not write its deltas")
	}
	server.await(t, "three attempts of a delta", func() bool { return server.attempts["l-n/delta"] >= 3 })
	// The outbox hands the last deltas to the lease right after the handler wrote them; 200 ms
	// more is a margin for a slow machine (the race detector).
	time.Sleep(200 * time.Millisecond)
	server.mu.Lock()
	server.fail["l-n/delta"] = 0
	server.mu.Unlock()
	close(release)
	server.await(t, "the reply", func() bool { return len(server.posts["l-n/reply"]) > 0 })
	server.mu.Lock()
	bodies, reply := server.posts["l-n/delta"], server.posts["l-n/reply"][0]
	server.mu.Unlock()
	if !strings.Contains(reply, `"done"`) || !strings.Contains(reply, `"id":"c-n"`) {
		t.Fatalf("the reply %s", reply)
	}
	steps := make([]int, 0, len(bodies))
	for _, body := range bodies {
		var delta struct {
			Delta struct{ Step int } `json:"delta"`
		}
		if err := json.Unmarshal([]byte(body), &delta); err != nil {
			t.Fatal(err)
		}
		steps = append(steps, delta.Delta.Step)
	}
	// The one being sent again when the backlog filled arrives too.
	if len(steps) < most || len(steps) > most+1 {
		t.Fatalf("%d deltas arrived", len(steps))
	}
	for i, step := range steps {
		if i > 0 && step <= steps[i-1] {
			t.Fatalf("the deltas arrived out of order: %v", steps)
		}
	}
	if last := steps[len(steps)-most:]; last[0] != count-most || last[most-1] != count-1 {
		t.Fatalf("the newest deltas did not arrive: %v", steps)
	}
	logMu.Lock()
	defer logMu.Unlock()
	dropped := 0
	for _, line := range logs {
		if strings.Contains(line, "the oldest waiting deltas are dropped") {
			dropped++
		}
	}
	if dropped != 1 {
		t.Fatalf("the dropping was logged %d times: %q", dropped, logs)
	}
}

// TestHTTPLeaseTimeCountsFromItsAnswer: a lease's expires_in_ms counts from the response
// (section 11.6), so the first renewal is due half a lease after the head of the lease's answer
// arrived, however long the rest of the answer takes to arrive and be read. Here the body of a
// 2 s lease arrives 1.5 s after its head, as a large request does on a slow link or a loaded
// machine: the renewal still comes before the lease expires, and the handler, which takes as
// long again, keeps its lease and replies. Counted from when the answer had been read, the
// renewal would come 2.5 s into the lease, after it expired.
func TestHTTPLeaseTimeCountsFromItsAnswer(t *testing.T) {
	const lease, slow = 2 * time.Second, 1500 * time.Millisecond
	var mu sync.Mutex
	var leased bool
	var granted time.Time        // when the lease was granted or last renewed, by the server's clock
	var renewals []time.Duration // the time since then, at each renewal
	replied, late := make(chan string, 1), make(chan string, 4)
	server := newRawServer(t, func(r *rawRequest, conn *rawConn) {
		switch {
		case strings.HasSuffix(r.Target, "/hello"):
			conn.write(jsonAnswer(200, `{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail","durable_leases"]}`))
		case strings.HasSuffix(r.Target, "/lease"):
			mu.Lock()
			if leased {
				mu.Unlock()
				time.Sleep(50 * time.Millisecond)
				conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
				return
			}
			leased, granted = true, time.Now()
			mu.Unlock()
			answer := jsonAnswer(200, `{"lease":"l-slow","expires_in_ms":`+itoa(int(lease/time.Millisecond))+`,"request":`+invokeRequest("c1", "steady", "{}")+`}`)
			head := strings.Index(answer, "\r\n\r\n") + 4
			conn.write(answer[:head+10])
			time.Sleep(slow)
			conn.write(answer[head+10:])
		case strings.HasSuffix(r.Target, "/renew"):
			mu.Lock()
			since := time.Since(granted)
			renewals = append(renewals, since)
			if since >= lease {
				mu.Unlock()
				late <- "renewal"
				conn.write(jsonAnswer(410, `{"error":{"code":"lease_expired","message":"the lease expired","data":{"reason":"expired","lease":"l-slow"}}}`))
				return
			}
			granted = time.Now()
			mu.Unlock()
			conn.write(jsonAnswer(200, `{"expires_in_ms":`+itoa(int(lease/time.Millisecond))+`}`))
		case strings.HasSuffix(r.Target, "/reply"):
			mu.Lock()
			since := time.Since(granted)
			mu.Unlock()
			if since >= lease {
				late <- "reply"
				conn.write(jsonAnswer(410, `{"error":{"code":"lease_expired","message":"the lease expired","data":{"reason":"expired","lease":"l-slow"}}}`))
				return
			}
			conn.write(jsonAnswer(200, `{}`))
			replied <- string(r.Body)
		default:
			conn.write(jsonAnswer(200, `{}`))
		}
	})
	tool := reins.NewTool(reins.ToolSpec{Name: "steady", Description: "Takes a while."},
		func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			select {
			case <-time.After(slow):
				return reins.ToolResult{Value: "kept"}, nil
			case <-ctx.Done():
				return reins.ToolResult{}, ctx.Err()
			}
		})
	client, err := reins.ConnectHTTP(timeout(t), server.URL, httpruntime.NewToken(), reins.HTTPOptions{
		Worker: "w", Tools: []reins.Tool{tool}, Leases: 1,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	select {
	case body := <-replied:
		if !strings.Contains(body, `"kept"`) || !strings.Contains(body, `"id":"c1"`) {
			t.Fatalf("the reply: %s", body)
		}
	case what := <-late:
		mu.Lock()
		defer mu.Unlock()
		t.Fatalf("the %s came after the lease expired; the renewals came %v after the grant or the renewal before", what, renewals)
	case <-time.After(20 * time.Second):
		t.Fatal("no reply")
	}
}
