package reins_test

// Fault injection for the HTTP client and the remote-worker lease transport (protocol sections
// 11.3 to 11.7): a server that writes raw bytes breaks bodies, event streams, statuses and leases
// in the ways a network or a broken server can, and the client must answer each with a protocol
// error or a transport failure, never hang, leak a connection or a goroutine, lose or repeat a
// durable event, or show its token.

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/httpruntime"
)

// rawRequest is one request a rawServer read.
type rawRequest struct {
	Method string
	Target string
	Header http.Header
	Body   []byte
}

// rawConn is the connection of one request: the handler writes raw bytes to it.
type rawConn struct {
	net.Conn
	reader *bufio.Reader
}

// write writes text and reports whether the client still reads.
func (c *rawConn) write(text string) bool {
	_ = c.SetWriteDeadline(time.Now().Add(10 * time.Second))
	_, err := io.WriteString(c.Conn, text)
	return err == nil
}

// hold blocks until the client closes the connection.
func (c *rawConn) hold() {
	_ = c.SetReadDeadline(time.Time{})
	_, _ = io.Copy(io.Discard, c.reader)
}

// rawServer answers every request with handle, one request per connection. It counts the
// connections that are still open, to check that a client closes what it opened.
type rawServer struct {
	URL      string
	listener net.Listener
	handle   func(*rawRequest, *rawConn)
	mu       sync.Mutex
	requests []*rawRequest
	open     atomic.Int64
	arrived  chan *rawRequest
	done     sync.WaitGroup
}

func newRawServer(t *testing.T, handle func(*rawRequest, *rawConn)) *rawServer {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	server := &rawServer{URL: "http://" + listener.Addr().String(), listener: listener, handle: handle, arrived: make(chan *rawRequest, 1024)}
	server.done.Add(1)
	go func() {
		defer server.done.Done()
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			server.open.Add(1)
			server.done.Add(1)
			go server.serve(conn)
		}
	}()
	t.Cleanup(func() {
		listener.Close()
		server.done.Wait()
	})
	return server
}

func (s *rawServer) serve(conn net.Conn) {
	defer s.done.Done()
	defer s.open.Add(-1)
	defer conn.Close()
	reader := bufio.NewReader(conn)
	_ = conn.SetReadDeadline(time.Now().Add(30 * time.Second))
	request, err := http.ReadRequest(reader)
	if err != nil {
		return
	}
	body, _ := io.ReadAll(request.Body)
	raw := &rawRequest{Method: request.Method, Target: request.RequestURI, Header: request.Header, Body: body}
	s.mu.Lock()
	s.requests = append(s.requests, raw)
	s.mu.Unlock()
	select {
	case s.arrived <- raw:
	default:
	}
	s.handle(raw, &rawConn{Conn: conn, reader: reader})
}

func (s *rawServer) all() []*rawRequest {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]*rawRequest(nil), s.requests...)
}

// waitOpen waits until at most n connections are open.
func (s *rawServer) waitOpen(t *testing.T, n int64) {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	for s.open.Load() > n {
		if time.Now().After(deadline) {
			t.Fatalf("%d connections are still open, want at most %d", s.open.Load(), n)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

func jsonAnswer(status int, body string, extra ...string) string {
	head := fmt.Sprintf("HTTP/1.1 %d X\r\nContent-Type: application/json\r\nConnection: close\r\n", status)
	for _, line := range extra {
		head += line + "\r\n"
	}
	return head + fmt.Sprintf("Content-Length: %d\r\n\r\n", len(body)) + body
}

const runningResult = `{"run":"r","status":"running","diffs":[],"evidence":[],"pending":[],"usage":{"steps":0,"input_tokens":0,"output_tokens":0,"cost_usd":0,"elapsed_ms":0}}`

const zeroUsage = `{"steps":0,"input_tokens":0,"output_tokens":0,"cost_usd":0,"elapsed_ms":0}`

// sseHead is the head of an event stream that ends when the connection closes.
const sseHead = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"

func note(seq int) string {
	return fmt.Sprintf("id: %d\nevent: test.note\ndata: {\"type\":\"test.note\",\"run\":\"r\",\"seq\":%d}\n\n", seq, seq)
}

func cancelled(seq int) string {
	return fmt.Sprintf("id: %d\nevent: run.cancelled\ndata: {\"type\":\"run.cancelled\",\"run\":\"r\",\"seq\":%d,\"usage\":%s}\n\n", seq, seq, zeroUsage)
}

func dialHTTP(t *testing.T, url, token string, opts reins.HTTPOptions) *reins.Client {
	t.Helper()
	client, err := reins.ConnectHTTP(timeout(t), url, token, opts)
	if err != nil {
		t.Fatal(err)
	}
	return client
}

// Bodies that break or never end, statuses and media types the protocol does not use: each is a
// transport failure, bounded in time and memory, and the client stays usable.
func TestHTTPFaultsBodiesThatBreakOrNeverEnd(t *testing.T) {
	var written atomic.Int64
	var mu sync.Mutex
	var answer func(*rawConn)
	server := newRawServer(t, func(_ *rawRequest, conn *rawConn) {
		mu.Lock()
		respond := answer
		mu.Unlock()
		respond(conn)
	})
	set := func(respond func(*rawConn)) {
		mu.Lock()
		answer = respond
		mu.Unlock()
	}
	client := dialHTTP(t, server.URL, httpruntime.NewToken(), reins.HTTPOptions{})
	defer client.Close()
	ctx := timeout(t)
	good := func(name string) {
		t.Helper()
		set(func(conn *rawConn) { conn.write(jsonAnswer(200, runningResult)) })
		if _, err := client.Result(ctx, "r"); err != nil {
			t.Fatalf("after %s: %v", name, err)
		}
	}
	cases := map[string]func(*rawConn){
		"closed mid-body": func(conn *rawConn) {
			conn.write("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\n\r\n{\"run\":")
		},
		"closed inside a chunk": func(conn *rawConn) {
			conn.write("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n40\r\n{\"run\":")
		},
		"closed inside the head": func(conn *rawConn) { conn.write("HTTP/1.1 200 OK\r\nContent-Ty") },
		"not HTTP":               func(conn *rawConn) { conn.write("SSH-2.0-OpenSSH_9.6\r\n") },
		"a chunked body that never ends": func(conn *rawConn) {
			conn.write("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n")
			chunk := fmt.Sprintf("%x\r\n%s\r\n", 64<<10, strings.Repeat(" ", 64<<10))
			for conn.write(chunk) {
				written.Add(int64(len(chunk)))
			}
		},
		"200 text/plain": func(conn *rawConn) {
			conn.write(strings.Replace(jsonAnswer(200, runningResult), "application/json", "text/plain", 1))
		},
		"200 JSON in latin-1": func(conn *rawConn) {
			conn.write(strings.Replace(jsonAnswer(200, runningResult), "application/json", "application/json; charset=iso-8859-1", 1))
		},
		"409 text/html": func(conn *rawConn) {
			conn.write(strings.Replace(jsonAnswer(409, "<p>no</p>"), "application/json", "text/html", 1))
		},
		"502 from a proxy": func(conn *rawConn) {
			conn.write(jsonAnswer(502, `{"error":{"code":"internal","message":"bad gateway"}}`))
		},
		"503 from a proxy": func(conn *rawConn) {
			conn.write(jsonAnswer(503, `{"error":{"code":"internal","message":"unavailable"}}`, "Retry-After: 1"))
		},
		"204 to a result":           func(conn *rawConn) { conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n") },
		"an error body of an array": func(conn *rawConn) { conn.write(jsonAnswer(404, `[1]`)) },
	}
	for name, respond := range cases {
		set(respond)
		began := time.Now()
		_, err := client.Result(ctx, "r")
		if !errors.Is(err, reins.ErrTransport) {
			t.Errorf("%s: %v", name, err)
		}
		if took := time.Since(began); took > 20*time.Second {
			t.Errorf("%s took %s", name, took)
		}
		good(name)
	}
	// The body that never ends was read up to the limit of an answer and no further.
	if n := written.Load(); n > 24<<20 {
		t.Errorf("the client read %d bytes of a body that never ends", n)
	}
	server.waitOpen(t, 0)
}

// The token goes with every request, so a redirect is never followed, also with an http.Client
// the caller gives that would follow it.
func TestHTTPFaultsRedirectsNeverCarryTheToken(t *testing.T) {
	var elsewhere atomic.Int64
	var leaked atomic.Value
	other := newRawServer(t, func(request *rawRequest, conn *rawConn) {
		elsewhere.Add(1)
		if auth := request.Header.Get("Authorization"); auth != "" {
			leaked.Store(auth)
		}
		conn.write(jsonAnswer(200, runningResult))
	})
	_, port, _ := net.SplitHostPort(strings.TrimPrefix(other.URL, "http://"))
	var status atomic.Int64
	var location atomic.Value
	server := newRawServer(t, func(_ *rawRequest, conn *rawConn) {
		conn.write(fmt.Sprintf("HTTP/1.1 %d Moved\r\nLocation: %s\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", status.Load(), location.Load()))
	})
	token := httpruntime.NewToken()
	clients := map[string]*http.Client{"its own": nil, "the default": {}, "one that follows": {CheckRedirect: func(_ *http.Request, via []*http.Request) error {
		if len(via) > 3 {
			return http.ErrUseLastResponse
		}
		return nil
	}}}
	for name, httpClient := range clients {
		client := dialHTTP(t, server.URL, token, reins.HTTPOptions{HTTPClient: httpClient})
		for _, code := range []int64{301, 302, 303, 307, 308} {
			for _, target := range []string{other.URL + "/v1/runs/r/result", "http://localhost:" + port + "/v1/runs/r/result", "/elsewhere"} {
				status.Store(code)
				location.Store(target)
				if _, err := client.Result(timeout(t), "r"); !errors.Is(err, reins.ErrTransport) {
					t.Errorf("%s client, %d to %s: %v", name, code, target, err)
				}
			}
		}
		client.Close()
	}
	if n := elsewhere.Load(); n != 0 {
		t.Errorf("%d requests followed a redirect (token sent: %v)", n, leaked.Load() != nil)
	}
	for _, request := range server.all() {
		if request.Target != "/v1/runs/r/result" {
			t.Errorf("a redirect was followed to %s", request.Target)
		}
	}
}

// 401, 410 and 500 answers keep their codes; Retry-After is honoured and bounded by the call's
// context; a server that echoes the token in an error does not put it into the client's error.
func TestHTTPFaultsStatusesRetryAfterAndTheToken(t *testing.T) {
	token := httpruntime.NewToken()
	answers := make(chan string, 16)
	server := newRawServer(t, func(_ *rawRequest, conn *rawConn) {
		select {
		case answer := <-answers:
			conn.write(answer)
		case <-time.After(10 * time.Second):
		}
	})
	logs := &logBuffer{}
	client := dialHTTP(t, server.URL, token, reins.HTTPOptions{Logf: logs.logf})
	defer client.Close()
	ctx := timeout(t)

	answers <- jsonAnswer(401, `{"error":{"code":"unauthorized","message":"the token Bearer `+token+` is not known","data":{"reason":"token_invalid","token":"`+token+`"}}}`, `WWW-Authenticate: Bearer error="invalid_token"`)
	_, err := client.Result(ctx, "r")
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeUnauthorized || failure.Data["reason"] != "token_invalid" {
		t.Fatalf("401: %v", err)
	}
	if shown := fmt.Sprintf("%v %+v %#v", err, failure, failure.Data); strings.Contains(shown, token) {
		t.Errorf("the token is in an error: %s", shown)
	}

	answers <- jsonAnswer(410, `{"error":{"code":"lease_expired","message":"the lease expired","data":{"reason":"expired","lease":"l1"}}}`)
	if _, err := client.Cancel(ctx, "r"); !reins.IsCode(err, reins.CodeLeaseExpired) || errors.Is(err, reins.ErrTransport) {
		t.Errorf("410: %v", err)
	}
	busy := jsonAnswer(500, `{"error":{"code":"internal","message":"busy","retryable":true,"data":{"reason":"too_many_requests"}}}`, "Retry-After: 1")
	answers <- busy
	answers <- jsonAnswer(200, runningResult)
	began := time.Now()
	if _, err := client.Result(ctx, "r"); err != nil || time.Since(began) < 900*time.Millisecond {
		t.Errorf("a refused request is sent again after its Retry-After: %v after %s", err, time.Since(began))
	}
	// A Retry-After far in the future does not outlast the caller's deadline.
	answers <- strings.Replace(busy, "Retry-After: 1", "Retry-After: 2147483647", 1)
	short, cancel := context.WithTimeout(ctx, 500*time.Millisecond)
	began = time.Now()
	_, err = client.Result(short, "r")
	cancel()
	if err == nil || time.Since(began) > 5*time.Second {
		t.Errorf("a Retry-After of 68 years: %v after %s", err, time.Since(began))
	}
	// One longer than RequestTimeout is not waited for, even within a long deadline: the refusal
	// is the answer.
	answers <- strings.Replace(busy, "Retry-After: 1", "Retry-After: 121", 1)
	began = time.Now()
	_, err = client.Result(ctx, "r")
	var refused *reins.Error
	if !errors.As(err, &refused) || refused.Code != reins.CodeInternal || refused.Data["reason"] != "too_many_requests" || time.Since(began) > 5*time.Second {
		t.Errorf("a Retry-After longer than RequestTimeout: %v after %s", err, time.Since(began))
	}
	// Retry-After values that are not a number of seconds are ignored.
	for _, value := range []string{"Wed, 21 Oct 2037 07:28:00 GMT", "-1", "1e9", "99999999999999999999999999999999"} {
		answers <- strings.Replace(busy, "Retry-After: 1", "Retry-After: "+value, 1)
		answers <- jsonAnswer(200, runningResult)
		if _, err := client.Result(ctx, "r"); err != nil {
			t.Errorf("Retry-After %q: %v", value, err)
		}
	}
	if strings.Contains(logs.text(), token) {
		t.Errorf("the token is in the client's diagnostics")
	}
	if shown := fmt.Sprintf("%v %+v %#v", client, client, client); strings.Contains(shown, token) {
		t.Errorf("the token is in the client's description")
	}
}

// Every operation, cancelled while its request waits for an answer, returns at once and closes
// its connection; Close afterwards leaves no goroutine and no connection behind.
func TestHTTPFaultsCancellationLeaksNothing(t *testing.T) {
	server := newRawServer(t, func(_ *rawRequest, conn *rawConn) { conn.hold() })
	baseline := goroutineBaseline()
	client := dialHTTP(t, server.URL, httpruntime.NewToken(), reins.HTTPOptions{})
	calls := map[string]func(context.Context) error{
		"start": func(ctx context.Context) error {
			_, err := client.Start(ctx, reins.StartParams{Run: "r", Config: reins.RunConfig{Controller: reins.Builtin("one-pass", nil)}})
			return err
		},
		"events": func(ctx context.Context) error {
			_, _, err := client.Events(ctx, "r", 0, reins.Wait(20*time.Second))
			return err
		},
		"subscribe": func(ctx context.Context) error {
			_, err := client.Subscribe(ctx, "r", 0)
			return err
		},
		"signal": func(ctx context.Context) error {
			_, err := client.Signal(ctx, "r", map[string]any{"x": 1})
			return err
		},
		"resolve": func(ctx context.Context) error {
			_, err := client.Resolve(ctx, "r", "q", reins.Allow())
			return err
		},
		"cancel": func(ctx context.Context) error {
			_, err := client.Cancel(ctx, "r")
			return err
		},
		"resume": func(ctx context.Context) error {
			_, err := client.Resume(ctx, "r")
			return err
		},
		"result": func(ctx context.Context) error {
			_, err := client.Result(ctx, "r", reins.Wait(20*time.Second))
			return err
		},
		"artifact": func(ctx context.Context) error {
			_, err := client.Artifact(ctx, "r", "a")
			return err
		},
	}
	for name, call := range calls {
		ctx, cancel := context.WithCancel(context.Background())
		done := make(chan error, 1)
		go func() { done <- call(ctx) }()
		select {
		case <-server.arrived:
		case <-time.After(10 * time.Second):
			t.Fatalf("%s: no request", name)
		}
		cancel()
		select {
		case err := <-done:
			if !errors.Is(err, context.Canceled) {
				t.Errorf("%s: %v", name, err)
			}
		case <-time.After(5 * time.Second):
			t.Fatalf("%s: the cancelled call did not return", name)
		}
		server.waitOpen(t, 0)
	}
	// A deadline is a transport failure (the outcome is unknown) and closes the request too.
	ctx, cancel := context.WithTimeout(context.Background(), 200*time.Millisecond)
	_, err := client.Cancel(ctx, "r")
	cancel()
	if !errors.Is(err, reins.ErrTransport) || !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("a deadline: %v", err)
	}
	<-server.arrived
	server.waitOpen(t, 0)
	if err := client.Close(); err != nil {
		t.Fatal(err)
	}
	if n := goroutinesSettle(baseline, 10*time.Second); n > baseline {
		t.Fatalf("%d goroutines, %d before:\n%s", n, baseline, goroutineDump())
	}
}

// An event stream that breaks in the middle of a message is reconnected with Last-Event-ID; the
// events it sends again are dropped and none is lost. A stream that skips a durable event, sends
// an event of another run, or one that is not JSON, ends the subscription with invalid_message.
func TestHTTPFaultsEventStreamsLoseAndRepeatNothing(t *testing.T) {
	var mu sync.Mutex
	var streams []func(*rawRequest, *rawConn)
	var lastEventIDs []string
	server := newRawServer(t, func(request *rawRequest, conn *rawConn) {
		mu.Lock()
		lastEventIDs = append(lastEventIDs, request.Header.Get("Last-Event-ID"))
		if len(streams) == 0 {
			mu.Unlock()
			conn.write(jsonAnswer(404, `{"error":{"code":"not_found","message":"no more"}}`))
			return
		}
		next := streams[0]
		streams = streams[1:]
		mu.Unlock()
		next(request, conn)
	})
	client := dialHTTP(t, server.URL, httpruntime.NewToken(), reins.HTTPOptions{StreamIdleTimeout: 2 * time.Second})
	defer client.Close()
	collect := func(sub *reins.Subscription) []int64 {
		t.Helper()
		var seqs []int64
		deadline := time.After(30 * time.Second)
		for {
			select {
			case event, ok := <-sub.Events():
				if !ok {
					return seqs
				}
				if !event.Ephemeral {
					seqs = append(seqs, event.Seq)
				}
			case <-deadline:
				t.Fatal("the subscription did not end")
			}
		}
	}
	set := func(handlers ...func(*rawRequest, *rawConn)) {
		mu.Lock()
		streams = handlers
		lastEventIDs = nil
		mu.Unlock()
	}

	set(
		func(_ *rawRequest, conn *rawConn) {
			// Two events, then a message cut off before its empty line, then the connection drops.
			conn.write(sseHead + note(1) + ": heartbeat\n\n" + note(2) + strings.TrimSuffix(note(3), "\n"))
		},
		func(_ *rawRequest, conn *rawConn) {
			// Sent again from an earlier cursor (at least once), and a retry delay.
			conn.write(sseHead + "retry: 10\nretry: " + strings.Repeat("9", 400) + "\n\n" + note(2) + note(3) + "event: x.progress\ndata: {\"type\":\"x.progress\",\"run\":\"r\",\"seq\":3,\"ephemeral\":true}\n\n")
		},
		func(_ *rawRequest, conn *rawConn) {
			conn.write(sseHead + note(4) + cancelled(5))
		},
	)
	sub, err := client.Subscribe(timeout(t), "r", 0)
	if err != nil {
		t.Fatal(err)
	}
	seqs := collect(sub)
	if fmt.Sprint(seqs) != "[1 2 3 4 5]" || sub.Err() != nil || !sub.Ended() {
		t.Fatalf("events %v, err %v, ended %v", seqs, sub.Err(), sub.Ended())
	}
	mu.Lock()
	if fmt.Sprint(lastEventIDs) != "[ 2 3]" {
		t.Errorf("Last-Event-ID of the requests: %q", lastEventIDs)
	}
	mu.Unlock()

	broken := map[string]string{
		"a skipped durable event":   note(1) + note(3),
		"an event of another run":   note(1) + "id: 2\nevent: test.note\ndata: {\"type\":\"test.note\",\"run\":\"other\",\"seq\":2}\n\n",
		"data that is not JSON":     note(1) + "id: 2\nevent: test.note\ndata: {\"type\":\n\n",
		"an id that is not the seq": note(1) + "id: 7\nevent: test.note\ndata: {\"type\":\"test.note\",\"run\":\"r\",\"seq\":2}\n\n",
	}
	for name, stream := range broken {
		set(func(_ *rawRequest, conn *rawConn) { conn.write(sseHead + stream); conn.hold() })
		sub, err := client.Subscribe(timeout(t), "r", 0)
		if err != nil {
			t.Fatal(err)
		}
		seqs := collect(sub)
		if fmt.Sprint(seqs) != "[1]" || !reins.IsCode(sub.Err(), reins.CodeInvalidMessage) {
			t.Errorf("%s: events %v, err %v", name, seqs, sub.Err())
		}
	}
	server.waitOpen(t, 0)
}

// An event whose data lines add up to more than 16 MiB, or a line that never ends, does not grow
// the client's memory without bound: the subscription fails, and the server sees it stop reading.
func TestHTTPFaultsOversizedEventStreams(t *testing.T) {
	var written atomic.Int64
	var mu sync.Mutex
	var stream func(*rawConn)
	server := newRawServer(t, func(_ *rawRequest, conn *rawConn) {
		mu.Lock()
		respond := stream
		mu.Unlock()
		respond(conn)
	})
	client := dialHTTP(t, server.URL, httpruntime.NewToken(), reins.HTTPOptions{ReconnectTimeout: time.Second})
	defer client.Close()
	cases := map[string]string{
		"data lines without an end": "data: " + strings.Repeat("x", 1<<20) + "\n",
		"a line without an end":     strings.Repeat("y", 1<<20),
	}
	for name, part := range cases {
		written.Store(0)
		mu.Lock()
		stream = func(conn *rawConn) {
			if !conn.write(sseHead + note(1)) {
				return
			}
			for i := 0; i < 256 && conn.write(part); i++ {
				written.Add(int64(len(part)))
			}
			conn.hold()
		}
		mu.Unlock()
		sub, err := client.Subscribe(timeout(t), "r", 0)
		if err != nil {
			t.Fatal(err)
		}
		deadline := time.After(60 * time.Second)
	drain:
		for {
			select {
			case _, ok := <-sub.Events():
				if !ok {
					break drain
				}
			case <-deadline:
				t.Fatalf("%s: the subscription did not end", name)
			}
		}
		if sub.Err() == nil {
			t.Errorf("%s: the subscription ended without an error", name)
		}
		if n := written.Load(); n > 40<<20 {
			t.Errorf("%s: the client read %d bytes of one message", name, n)
		}
	}
	server.waitOpen(t, 0)
}

// leaseServer is a runtime's lease endpoint that hands out requests one at a time and records
// what the worker posts.
type leaseServer struct {
	*rawServer
	mu       sync.Mutex
	queue    []string                             // Lease bodies still to hand out
	renew    func(lease string, count int) string // "" holds the renewal unanswered
	renewals map[string]int
	posts    map[string][]string // by lease and step: "lease/reply"
	posted   chan string
}

func newLeaseServer(t *testing.T) *leaseServer {
	s := &leaseServer{renewals: map[string]int{}, posts: map[string][]string{}, posted: make(chan string, 64)}
	s.renew = func(lease string, _ int) string {
		if lease == "l-slow" {
			return jsonAnswer(200, `{"expires_in_ms":400}`)
		}
		return jsonAnswer(200, `{"expires_in_ms":30000}`)
	}
	s.rawServer = newRawServer(t, func(request *rawRequest, conn *rawConn) {
		path := request.Target
		switch {
		case strings.HasSuffix(path, "/hello"):
			conn.write(jsonAnswer(200, `{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail"]}`))
		case strings.HasSuffix(path, "/lease"):
			s.mu.Lock()
			if len(s.queue) == 0 {
				s.mu.Unlock()
				time.Sleep(50 * time.Millisecond)
				conn.write("HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
				return
			}
			next := s.queue[0]
			s.queue = s.queue[1:]
			s.mu.Unlock()
			conn.write(jsonAnswer(200, next))
		case strings.HasSuffix(path, "/renew"):
			lease := strings.Split(path, "/")[5]
			s.mu.Lock()
			s.renewals[lease]++
			count := s.renewals[lease]
			renew := s.renew
			s.mu.Unlock()
			answer := renew(lease, count)
			if answer == "" {
				// No answer: the renewal is held until the client gives up on it.
				conn.hold()
				return
			}
			conn.write(answer)
		default:
			parts := strings.Split(path, "/")
			key := parts[5] + "/" + parts[6]
			s.mu.Lock()
			s.posts[key] = append(s.posts[key], string(request.Body))
			s.mu.Unlock()
			conn.write(jsonAnswer(200, `{}`))
			s.posted <- key
		}
	})
	return s
}

func (s *leaseServer) offer(lease string, expiresMS int, request string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.queue = append(s.queue, fmt.Sprintf(`{"lease":%q,"expires_in_ms":%d,"request":%s}`, lease, expiresMS, request))
}

func (s *leaseServer) got(key string) []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]string(nil), s.posts[key]...)
}

func invokeRequest(id, tool, args string) string {
	return fmt.Sprintf(`{"v":1,"op":"invoke","id":%q,"capability":"tool:%s","run":"r","args":%s,"deadline_ms":600000,"effect":"r/%s"}`, id, tool, args, id)
}

func waitPost(t *testing.T, s *leaseServer, key string) {
	t.Helper()
	deadline := time.After(30 * time.Second)
	for {
		select {
		case got := <-s.posted:
			if got == key {
				return
			}
		case <-deadline:
			t.Fatalf("nothing was posted to %s", key)
		}
	}
}

// A handler slower than its lease keeps it by renewing at half its time; a renewal that says the
// lease expired stops the handler and its late reply is never posted; a handler that never
// returns does not keep the worker from leasing more, and Close does not wait for it beyond its
// ShutdownTimeout. Unicode and a value too large for a body reach the runtime as a value and as
// an error reply.
func TestHTTPFaultsLeases(t *testing.T) {
	server := newLeaseServer(t)
	stuck := make(chan struct{})
	defer close(stuck)
	lateDone := make(chan error, 1)
	unicode := "é😀\u2028\u0000\"\\</script>" + strings.Repeat("ß", 1000)
	tools := []reins.Tool{
		reins.NewTool(reins.ToolSpec{Name: "slow", Description: "Slow.", Idempotent: true}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			select {
			case <-time.After(1500 * time.Millisecond):
				return reins.ToolResult{Value: map[string]any{"slow": true}}, nil
			case <-ctx.Done():
				return reins.ToolResult{}, ctx.Err()
			}
		}),
		reins.NewTool(reins.ToolSpec{Name: "late", Description: "Late."}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			<-ctx.Done()
			lateDone <- ctx.Err()
			return reins.ToolResult{Value: "too late"}, nil
		}),
		reins.NewTool(reins.ToolSpec{Name: "stuck", Description: "Never returns."}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			<-stuck
			return reins.ToolResult{}, nil
		}),
		reins.NewTool(reins.ToolSpec{Name: "unicode", Description: "Unicode."}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{Value: map[string]any{"text": unicode, "args": json.RawMessage(call.Args)}}, nil
		}),
		reins.NewTool(reins.ToolSpec{Name: "huge", Description: "Too large."}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{Value: strings.Repeat("€", 6<<20)}, nil
		}),
	}
	logs := &logBuffer{}
	client, err := reins.ConnectHTTP(timeout(t), server.URL, httpruntime.NewToken(), reins.HTTPOptions{
		Worker: "w", Tools: tools, Leases: 1, ShutdownTimeout: 500 * time.Millisecond, Logf: logs.logf,
	})
	if err != nil {
		t.Fatal(err)
	}

	// Slow: a lease of 400 ms is renewed while the handler takes 1.5 s, then the reply is posted.
	server.offer("l-slow", 400, invokeRequest("c1", "slow", "{}"))
	waitPost(t, server, "l-slow/reply")
	server.mu.Lock()
	renewals := server.renewals["l-slow"]
	server.mu.Unlock()
	if renewals < 2 || !strings.Contains(server.got("l-slow/reply")[0], `"slow":true`) {
		t.Errorf("slow: %d renewals, reply %v", renewals, server.got("l-slow/reply"))
	}

	// Late: the renewal says the lease expired; the handler is cancelled and its reply dropped.
	server.mu.Lock()
	server.renew = func(lease string, _ int) string {
		if lease == "l-late" {
			return jsonAnswer(410, `{"error":{"code":"lease_expired","message":"the lease expired","data":{"reason":"expired","lease":"l-late"}}}`)
		}
		if lease == "l-stuck" {
			return jsonAnswer(409, `{"error":{"code":"cancelled","message":"run r was cancelled","data":{"lease":"l-stuck"}}}`)
		}
		return jsonAnswer(200, `{"expires_in_ms":400}`)
	}
	server.mu.Unlock()
	server.offer("l-late", 200, invokeRequest("c2", "late", "{}"))
	select {
	case err := <-lateDone:
		if !errors.Is(err, context.Canceled) {
			t.Errorf("late: the handler's context ended with %v", err)
		}
	case <-time.After(30 * time.Second):
		t.Fatal("late: the handler was not cancelled")
	}

	// Stuck: cancelled at its first renewal; it never returns, yet the only lease slot is free
	// again and the next requests are leased and answered.
	server.offer("l-stuck", 200, invokeRequest("c3", "stuck", "{}"))
	server.offer("l-unicode", 30000, invokeRequest("c4", "unicode", `{"q":"\u00e9\ud83d\ude00"}`))
	waitPost(t, server, "l-unicode/reply")
	var reply struct {
		ID    string `json:"id"`
		Value struct {
			Text string          `json:"text"`
			Args json.RawMessage `json:"args"`
		} `json:"value"`
	}
	if err := json.Unmarshal([]byte(server.got("l-unicode/reply")[0]), &reply); err != nil || reply.ID != "c4" || reply.Value.Text != unicode {
		t.Errorf("unicode: %v %+v", err, reply)
	}
	if args := string(reply.Value.Args); args != `{"q":"é😀"}` && args != `{"q":"\u00e9\ud83d\ude00"}` {
		t.Errorf("unicode args: %s", args)
	}

	// Huge: a value that cannot be a body is answered with an error reply, not left to expire.
	server.offer("l-huge", 30000, invokeRequest("c5", "huge", "{}"))
	waitPost(t, server, "l-huge/reply")
	if body := server.got("l-huge/reply")[0]; !strings.Contains(body, `"error"`) || len(body) > 1<<20 {
		t.Errorf("huge: a reply of %d bytes: %.200s", len(body), body)
	}
	if posted := server.got("l-late/reply"); len(posted) != 0 {
		t.Errorf("late: a reply was posted after the lease expired: %v", posted)
	}

	began := time.Now()
	client.Close()
	if took := time.Since(began); took > 5*time.Second {
		t.Errorf("Close waited %s for a handler that never returns", took)
	}
	server.waitOpen(t, 0)
}

// A runtime that answers renewals with a tiny expires_in_ms does not make the worker renew in a
// tight loop: renewals are at least 100 ms apart. A renewal that gets no answer is bounded by the
// lease's expiry (at least a second), not by RequestTimeout: the handler stops once the lease is
// over.
func TestHTTPFaultsRenewalsAreBounded(t *testing.T) {
	server := newLeaseServer(t)
	server.renew = func(lease string, _ int) string {
		if lease == "l-hung" {
			return ""
		}
		return jsonAnswer(200, `{"expires_in_ms":1}`)
	}
	stopped := make(chan struct{}, 1)
	tools := []reins.Tool{
		reins.NewTool(reins.ToolSpec{Name: "second", Description: "Takes a second.", Idempotent: true}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			select {
			case <-time.After(time.Second):
				return reins.ToolResult{Value: "done"}, nil
			case <-ctx.Done():
				return reins.ToolResult{}, ctx.Err()
			}
		}),
		reins.NewTool(reins.ToolSpec{Name: "hung", Description: "Runs until its lease is over."}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			<-ctx.Done()
			stopped <- struct{}{}
			return reins.ToolResult{}, ctx.Err()
		}),
	}
	logs := &logBuffer{}
	client, err := reins.ConnectHTTP(timeout(t), server.URL, httpruntime.NewToken(), reins.HTTPOptions{
		Worker: "w", Tools: tools, Leases: 1, ShutdownTimeout: 500 * time.Millisecond, Logf: logs.logf,
	})
	if err != nil {
		t.Fatal(err)
	}

	// Tiny: every renewal says the lease expires in 1 ms, while the handler takes a second.
	server.offer("l-tiny", 1, invokeRequest("c1", "second", "{}"))
	waitPost(t, server, "l-tiny/reply")
	server.mu.Lock()
	renewals := server.renewals["l-tiny"]
	server.mu.Unlock()
	if renewals < 2 || renewals > 20 {
		t.Errorf("tiny: %d renewals in a second, want 2 to 20", renewals)
	}
	if reply := server.got("l-tiny/reply"); !strings.Contains(reply[0], `"done"`) {
		t.Errorf("tiny: reply %v", reply)
	}

	// Hung: the renewal of a 400 ms lease is never answered (RequestTimeout is 2 minutes).
	server.offer("l-hung", 400, invokeRequest("c2", "hung", "{}"))
	select {
	case <-stopped:
	case <-time.After(15 * time.Second):
		t.Fatal("hung: the handler was not stopped when its lease expired")
	}
	if posted := server.got("l-hung/reply"); len(posted) != 0 {
		t.Errorf("hung: a reply was posted after the lease expired: %v", posted)
	}
	client.Close()
	server.waitOpen(t, 0)
}

// The request line carries the path in origin form (RFC 9112 section 3.2.1), percent-encoded as
// section 11.3 requires, after the endpoint's own path.
func TestHTTPFaultsRequestsUseOriginForm(t *testing.T) {
	server := newRawServer(t, func(_ *rawRequest, conn *rawConn) { conn.write(jsonAnswer(200, runningResult)) })
	client := dialHTTP(t, server.URL+"/base%20x/", httpruntime.NewToken(), reins.HTTPOptions{})
	defer client.Close()
	for _, run := range []string{"..", "r/1 é", "a.b"} {
		// Only the request line matters here, not the answer.
		_, _ = client.Result(timeout(t), run, reins.Wait(time.Second))
	}
	var targets []string
	for _, request := range server.all() {
		targets = append(targets, request.Target)
	}
	want := "[/base%20x/v1/runs/%2E%2E/result?wait_ms=1000 /base%20x/v1/runs/r%2F1%20%C3%A9/result?wait_ms=1000 /base%20x/v1/runs/a.b/result?wait_ms=1000]"
	if fmt.Sprint(targets) != want {
		t.Errorf("request targets %v, want %s", targets, want)
	}
}
