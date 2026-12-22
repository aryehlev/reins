package reins_test

// ConnectHTTP against the real runtime: served handlers, event streams, long polls, refusals and a runtime
// that restarts; and against small servers whose answers are outside the protocol.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/httpruntime"
)

// logBuffer collects a client's diagnostics, to check that no token is ever in them.
type logBuffer struct {
	mu    sync.Mutex
	lines []string
}

func (b *logBuffer) logf(format string, args ...any) {
	b.mu.Lock()
	defer b.mu.Unlock()
	b.lines = append(b.lines, fmt.Sprintf(format, args...))
}

func (b *logBuffer) text() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return strings.Join(b.lines, "\n")
}

// startHTTP starts a runtime that serves HTTP with a host principal "host" that may serve the
// remote worker "go-host", and an unprivileged principal "reader" that may serve nothing.
func startHTTP(t *testing.T, httpSettings map[string]any, args ...string) *httpruntime.Server {
	t.Helper()
	needRuntime(t)
	server, err := httpruntime.Start(httpruntime.Options{
		Runtime: runtimePath,
		Dir:     t.TempDir(),
		Principals: []httpruntime.Principal{
			{Name: "host", Host: true, Workers: []string{"go-host"}},
			{Name: "reader", Workers: []string{"elsewhere"}},
		},
		HTTP: httpSettings,
		Args: args,
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(server.Close)
	return server
}

func connectHTTP(t *testing.T, server *httpruntime.Server, opts reins.HTTPOptions) (*reins.Client, *logBuffer) {
	t.Helper()
	logs := &logBuffer{}
	opts.Logf = logs.logf
	client, err := reins.ConnectHTTP(timeout(t), server.Endpoint, server.Tokens["host"], opts)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := client.Close(); err != nil {
			t.Errorf("close: %v", err)
		}
		for _, token := range server.Tokens {
			if strings.Contains(logs.text(), token) {
				t.Errorf("a token is in the client's diagnostics")
			}
		}
	})
	return client, logs
}

func TestHTTPServedControllerToolAndModel(t *testing.T) {
	server := startHTTP(t, nil)
	echo := reins.NewTool(reins.ToolSpec{
		Name: "echo", Description: "Echoes.", InputSchema: map[string]any{"type": "object"}, Idempotent: true,
	}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		progress(map[string]any{"step": 1})
		return reins.ToolResult{Value: map[string]any{"echo": json.RawMessage(call.Args)}}, nil
	})
	model := reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
		delta(map[string]any{"text": "hi"})
		return reins.ChatOutput{Text: "hi", Stop: reins.StopEnd}, nil
	})
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		echoed, err := ctx.Tool("echo", map[string]any{"word": "dot/../segment"})
		if err != nil {
			return reins.Outcome{}, err
		}
		reply, err := ctx.Model("chat", reins.ChatRequest{Messages: []reins.Message{reins.UserText("hello")}, MaxTokens: 8})
		if err != nil {
			return reins.Outcome{}, err
		}
		var chat reins.ChatOutput
		if err := json.Unmarshal(reply, &chat); err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(map[string]any{"tool": echoed.Value, "model": chat.Text})
	})
	client, _ := connectHTTP(t, server, reins.HTTPOptions{
		Controllers: map[string]reins.Controller{"script": script},
		Tools:       []reins.Tool{echo},
		Models:      map[string]reins.Model{"talker": model},
		Worker:      "go-host",
	})
	if hello := client.Hello(); hello.Protocol != 1 || hello.Runtime.Name != "reins" {
		t.Fatalf("the announcement's answer: %+v", hello)
	}
	if !client.HasCapability("model") {
		t.Fatalf("negotiated: %v", client.Capabilities())
	}
	ctx := timeout(t)
	// A run ID that a URL would normalize: the binding encodes it so that it reaches the runtime.
	snapshot, err := client.Start(ctx, reins.StartParams{
		Run: "..",
		Config: reins.RunConfig{
			Controller: reins.Hosted("script"),
			Tools:      []string{"echo"},
			Models:     map[string]reins.ModelBinding{"chat": {Provider: "talker"}},
			Policy:     reins.StaticPolicy(reins.DecisionAllow),
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if snapshot.Run != ".." {
		t.Fatalf("the run ID: %q", snapshot.Run)
	}
	sub, err := client.Subscribe(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	events := collect(t, ctx, client, sub, nil)
	if !sub.Ended() || sub.Err() != nil {
		t.Fatalf("the subscription: ended %v, err %v", sub.Ended(), sub.Err())
	}
	if last := events[len(events)-1]; last.Type != reins.EventRunCompleted {
		t.Fatalf("events %v", types(events))
	}
	if count(events, "tool.progress") != 1 || count(events, "model.delta") != 1 {
		t.Fatalf("the ephemeral events: %v", types(events))
	}
	result, err := client.Wait(ctx, snapshot.Run)
	if err != nil || result.Status != reins.StatusCompleted {
		t.Fatalf("result: %+v %v", result, err)
	}
	var output map[string]any
	if err := json.Unmarshal(result.Output, &output); err != nil {
		t.Fatal(err)
	}
	if output["model"] != "hi" || fmt.Sprint(output["tool"]) != "map[echo:map[word:dot/../segment]]" {
		t.Fatalf("output %s", result.Output)
	}
	// The events long poll, a page at a time, and the subscription agree.
	durable := 0
	for _, event := range events {
		if !event.Ephemeral {
			durable++
		}
	}
	page, err := client.EventsPage(ctx, snapshot.Run, 0, reins.Limit(1000), reins.Wait(time.Second))
	if err != nil || len(page.Events) != durable || !page.Done {
		t.Fatalf("events: %d of %d, done %v, %v", len(page.Events), durable, page.Done, err)
	}
	// After the final event a subscription ends at once, as on a pipe.
	again, err := client.Subscribe(ctx, snapshot.Run, page.Next)
	if err != nil {
		t.Fatal(err)
	}
	if rest := collect(t, ctx, client, again, nil); len(rest) != 0 || !again.Ended() {
		t.Fatalf("a subscription after the end: %v, ended %v", types(rest), again.Ended())
	}
	// Unsubscribing a subscription that ended succeeds and sends nothing, also a second time, as on
	// a pipe (section 8.5); a subscription this client never had is not_found.
	for _, id := range []string{sub.ID(), again.ID(), again.ID()} {
		if err := client.Unsubscribe(ctx, id); err != nil {
			t.Fatalf("unsubscribe %q after its end: %v", id, err)
		}
	}
	if err := client.Unsubscribe(ctx, "sse-never"); !reins.IsCode(err, reins.CodeNotFound) {
		t.Fatalf("unsubscribe of an unknown subscription: %v", err)
	}
}

func TestHTTPErrorsKeepTheirCodesAndNeverShowTheToken(t *testing.T) {
	server := startHTTP(t, nil)
	ctx := timeout(t)
	wrong := httpruntime.NewToken()
	bad, err := reins.ConnectHTTP(ctx, server.Endpoint, wrong, reins.HTTPOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer bad.Close()
	_, err = bad.Start(ctx, reins.StartParams{Config: reins.RunConfig{Controller: reins.Builtin("one-pass", nil)}})
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeUnauthorized || failure.Data["reason"] != "token_invalid" {
		t.Fatalf("a wrong token: %v", err)
	}
	if strings.Contains(err.Error(), wrong) {
		t.Fatal("the error shows the token")
	}

	client, _ := connectHTTP(t, server, reins.HTTPOptions{})
	if _, _, err := client.Events(ctx, "no-such-run", 0); !reins.IsCode(err, reins.CodeNotFound) {
		t.Fatalf("events of an unknown run: %v", err)
	}
	if _, err := client.Subscribe(ctx, "no-such-run", 0); !reins.IsCode(err, reins.CodeNotFound) {
		t.Fatalf("subscribe to an unknown run: %v", err)
	}
	if _, err := client.Resolve(ctx, "no-such-run", "no-such-run/1", reins.Allow()); !reins.IsCode(err, reins.CodeNotFound) {
		t.Fatalf("resolve in an unknown run: %v", err)
	}
	// A client that serves nothing cannot name a host controller or a host policy: there is no
	// way for the runtime to call it.
	_, err = client.Start(ctx, reins.StartParams{Config: reins.RunConfig{Controller: reins.Hosted("mine")}})
	if !errors.As(err, &failure) || failure.Code != reins.CodeValidationFailed || failure.Data["path"] != "/config/controller/kind" {
		t.Fatalf("a host controller over HTTP: %v", err)
	}
	_, err = client.Start(ctx, reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Builtin("one-pass", nil), Policy: reins.HostPolicy("gate"),
	}})
	if !errors.As(err, &failure) || failure.Code != reins.CodeValidationFailed || failure.Data["path"] != "/config/policy/kind" {
		t.Fatalf("a host policy over HTTP: %v", err)
	}
	// Serving a worker name the principal may not serve is refused when connecting.
	_, err = reins.ConnectHTTP(ctx, server.Endpoint, server.Tokens["host"], reins.HTTPOptions{
		Controllers: map[string]reins.Controller{"c": toolThenFinish}, Worker: "elsewhere",
	})
	if !errors.As(err, &failure) || failure.Code != reins.CodeUnauthorized || failure.Data["reason"] != "not_permitted" {
		t.Fatalf("announcing a worker the principal may not serve: %v", err)
	}
	if _, err := reins.ConnectHTTP(ctx, server.Endpoint, server.Tokens["host"], reins.HTTPOptions{
		Controllers: map[string]reins.Controller{"c": toolThenFinish},
	}); err == nil || !strings.Contains(err.Error(), "HTTPOptions.Worker") {
		t.Fatalf("serving without a worker name: %v", err)
	}
	// The reader principal may not call host operations.
	reader, err := reins.ConnectHTTP(ctx, server.Endpoint, server.Tokens["reader"], reins.HTTPOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	if _, err := reader.Result(ctx, "any"); !errors.As(err, &failure) || failure.Data["reason"] != "not_permitted" {
		t.Fatalf("a host operation of a worker principal: %v", err)
	}
}

func TestConnectHTTPChecksTheEndpointAndTheToken(t *testing.T) {
	ctx := timeout(t)
	token := httpruntime.NewToken()
	for _, endpoint := range []string{
		"http://example.com:8411", "ftp://127.0.0.1", "http://user@127.0.0.1:1", "http://127.0.0.1:1/?q=1", "not a url",
	} {
		if _, err := reins.ConnectHTTP(ctx, endpoint, token, reins.HTTPOptions{}); err == nil {
			t.Errorf("the endpoint %q was accepted", endpoint)
		}
	}
	for _, bad := range []string{"", "short", strings.Repeat("a", 1025), strings.Repeat("a", 40) + " b"} {
		_, err := reins.ConnectHTTP(ctx, "http://127.0.0.1:1", bad, reins.HTTPOptions{})
		if err == nil {
			t.Errorf("the token %q was accepted", bad)
		} else if bad != "" && strings.Contains(err.Error(), bad) {
			t.Errorf("the error shows the token: %v", err)
		}
	}
	// A port nobody listens on: the outcome is unknown, a transport failure.
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := listener.Addr().String()
	listener.Close()
	client, err := reins.ConnectHTTP(ctx, "http://"+address, token, reins.HTTPOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	if _, err := client.Result(ctx, "run"); !errors.Is(err, reins.ErrTransport) {
		t.Fatalf("no server: %v", err)
	}
}

// TestHTTPAnswersOutsideTheProtocolAreTransportFailures serves answers the protocol does not
// define: each is a transport failure (outcome unknown), never a protocol error.
func TestHTTPAnswersOutsideTheProtocolAreTransportFailures(t *testing.T) {
	var mu sync.Mutex
	var answer func(http.ResponseWriter)
	var paths []string
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		paths = append(paths, r.URL.EscapedPath()+" "+r.URL.RawQuery+" "+r.Header.Get("Authorization")[:7])
		respond := answer
		mu.Unlock()
		respond(w)
	}))
	defer server.Close()
	ctx := timeout(t)
	client, err := reins.ConnectHTTP(ctx, server.URL+"/base/", httpruntime.NewToken(), reins.HTTPOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	cases := map[string]func(http.ResponseWriter){
		"html 500": func(w http.ResponseWriter) {
			w.Header().Set("Content-Type", "text/html")
			w.WriteHeader(500)
			_, _ = w.Write([]byte("<h1>oops</h1>"))
		},
		"418": func(w http.ResponseWriter) {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(418)
			_, _ = w.Write([]byte(`{"error":{"code":"internal","message":"x"}}`))
		},
		"code of another status": func(w http.ResponseWriter) {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(404)
			_, _ = w.Write([]byte(`{"error":{"code":"conflict","message":"x"}}`))
		},
		"414 without a body": func(w http.ResponseWriter) { w.WriteHeader(414) },
		"redirect": func(w http.ResponseWriter) {
			w.Header().Set("Location", "http://127.0.0.1:1/")
			w.WriteHeader(307)
		},
	}
	for name, respond := range cases {
		mu.Lock()
		answer = respond
		mu.Unlock()
		if _, err := client.Result(ctx, "r/1"); !errors.Is(err, reins.ErrTransport) {
			t.Errorf("%s: %v", name, err)
		}
	}
	mu.Lock()
	answer = func(w http.ResponseWriter) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(409)
		_, _ = w.Write([]byte(`{"error":{"code":"stale_revision","message":"x","retryable":true}}`))
	}
	mu.Unlock()
	var failure *reins.Error
	if _, err := client.Cancel(ctx, "r/1"); !errors.As(err, &failure) || failure.Code != reins.CodeStaleRevision || !failure.Retryable {
		t.Errorf("a protocol error: %v", err)
	}
	// Version mismatch over HTTP: a runtime that serves another major version answers 400
	// unsupported_version with the versions it supports (section 11.3); that is a protocol
	// error with its data, not a transport failure.
	mu.Lock()
	answer = func(w http.ResponseWriter) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(400)
		_, _ = w.Write([]byte(`{"error":{"code":"unsupported_version","message":"this runtime serves version 2","data":{"supported":{"min":2,"max":2},"received":1}}}`))
	}
	mu.Unlock()
	failure = nil
	if _, err := client.Result(ctx, "r/1"); !errors.As(err, &failure) || failure.Code != reins.CodeUnsupportedVersion ||
		errors.Is(err, reins.ErrTransport) || fmt.Sprint(failure.Data["received"]) != "1" {
		t.Errorf("a version mismatch: %v", err)
	}
	mu.Lock()
	defer mu.Unlock()
	for _, path := range paths {
		if !strings.HasPrefix(path, "/base/v1/runs/r%2F1/") || !strings.HasSuffix(path, "Bearer ") {
			t.Errorf("a request: %q", path)
		}
	}
}

func TestHTTPCancellationReachesLeasedHandlersAndAbandonsWaits(t *testing.T) {
	server := startHTTP(t, map[string]any{"lease_ms": 600})
	block := newBlocker()
	client, _ := connectHTTP(t, server, reins.HTTPOptions{
		Controllers: map[string]reins.Controller{"tool-then-finish": toolThenFinish},
		Tools:       []reins.Tool{block},
		Worker:      "go-host",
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
	// The lease is renewed while the tool works: after several lease periods it still runs.
	time.Sleep(1500 * time.Millisecond)
	select {
	case err := <-block.ended:
		t.Fatalf("the tool ended while its lease was renewed: %v", err)
	default:
	}
	// A wait that the context abandons returns at once, and the run goes on.
	abandon, stop := context.WithCancel(ctx)
	go func() {
		time.Sleep(100 * time.Millisecond)
		stop()
	}()
	began := time.Now()
	if _, err := client.Result(abandon, snapshot.Run, reins.Wait(30*time.Second)); !errors.Is(err, context.Canceled) || time.Since(began) > 5*time.Second {
		t.Fatalf("an abandoned wait: %v after %v", err, time.Since(began))
	}
	short, cancelShort := context.WithTimeout(ctx, 400*time.Millisecond)
	defer cancelShort()
	if running, err := client.Result(short, snapshot.Run, reins.Wait(30*time.Second)); err != nil || running.Status != reins.StatusRunning {
		t.Fatalf("a wait capped at the deadline: %+v %v", running, err)
	}
	// Cancel closes the lease; the worker learns it from its next renewal.
	if _, err := client.Cancel(ctx, snapshot.Run, reins.Reason("stop")); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-block.ended:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("the tool's context ended with %v", err)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("the tool's context was not cancelled")
	}
	result, err := client.Wait(ctx, snapshot.Run)
	if err != nil || result.Status != reins.StatusCancelled {
		t.Fatalf("after cancel: %+v %v", result, err)
	}
}

// TestHTTPSubscriptionResumesAcrossARestart kills the runtime while a run waits for approval and
// starts it again on the same SQLite file and address: the subscription reconnects with
// Last-Event-ID and delivers every durable event exactly once, and the served controller and
// tool are announced again and finish the run.
func TestHTTPSubscriptionResumesAcrossARestart(t *testing.T) {
	dir := t.TempDir()
	server := startHTTP(t, map[string]any{"lease_ms": 1000, "heartbeat_ms": 200},
		"--store", "sqlite:"+filepath.Join(dir, "runs.db"), "--state-dir", filepath.Join(dir, "state"),
		"--lease-ms", "500")
	wrote := make(chan string, 4)
	write := reins.NewTool(reins.ToolSpec{
		Name: "write", Description: "Writes.", InputSchema: map[string]any{"type": "object"}, Idempotent: true,
	}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		wrote <- string(call.Args)
		return reins.ToolResult{Value: map[string]any{"ok": true}}, nil
	})
	controller := reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		if call.Event.Type == reins.EventTypeStart {
			return reins.Decision{Action: reins.CallTool("write", map[string]any{"path": "a"})}, nil
		}
		return reins.Decision{Action: reins.Finish(map[string]any{"after": call.Event.Type})}, nil
	})
	client, _ := connectHTTP(t, server, reins.HTTPOptions{
		Controllers: map[string]reins.Controller{"writer": controller},
		Tools:       []reins.Tool{write},
		Worker:      "go-host",
		// Reconnections wait for the runtime to come back.
		ReconnectTimeout: 30 * time.Second,
	})
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Hosted("writer"),
		Tools:      []string{"write"},
		Policy:     reins.StaticPolicy(reins.DecisionDeny, reins.PolicyRule{Tool: "write", Decision: "defer"}),
	}})
	if err != nil {
		t.Fatal(err)
	}
	sub, err := client.Subscribe(ctx, snapshot.Run, 0)
	if err != nil {
		t.Fatal(err)
	}
	var events []reins.Event
	var request string
	for request == "" {
		select {
		case event, open := <-sub.Events():
			if !open {
				t.Fatalf("the subscription ended: %v after %v", sub.Err(), types(events))
			}
			events = append(events, event)
			if event.Type == reins.EventApprovalRequested {
				decoded, err := event.Decode()
				if err != nil {
					t.Fatal(err)
				}
				request = decoded.(*reins.ApprovalRequested).ID
			}
		case <-ctx.Done():
			t.Fatalf("no approval request: %v", types(events))
		}
	}
	server.Kill()
	if err := server.Restart("--recover"); err != nil {
		t.Fatal(err)
	}
	if _, err := client.Resolve(ctx, snapshot.Run, request, reins.Allow()); err != nil {
		t.Fatal(err)
	}
	events = append(events, collect(t, ctx, client, sub, nil)...)
	if !sub.Ended() {
		t.Fatalf("the subscription: %v", sub.Err())
	}
	select {
	case args := <-wrote:
		if args != `{"path":"a"}` {
			t.Fatalf("the tool's args %s", args)
		}
	default:
		t.Fatal("the tool did not run")
	}
	stored, _, err := client.Events(ctx, snapshot.Run, 0, reins.Limit(1000))
	if err != nil {
		t.Fatal(err)
	}
	var seen []int64
	for _, event := range events {
		if !event.Ephemeral {
			seen = append(seen, event.Seq)
		}
	}
	var want []int64
	for _, event := range stored {
		want = append(want, event.Seq)
	}
	if fmt.Sprint(seen) != fmt.Sprint(want) {
		t.Fatalf("the subscription delivered %v; the log holds %v", seen, want)
	}
	if last := stored[len(stored)-1]; last.Type != reins.EventRunCompleted {
		t.Fatalf("the run ended with %s", last.Type)
	}
}

func TestHTTPCloseCancelsInFlightRequests(t *testing.T) {
	arrived := make(chan struct{}, 1)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		arrived <- struct{}{}
		<-r.Context().Done()
	}))
	defer server.Close()
	ctx := timeout(t)
	client, err := reins.ConnectHTTP(ctx, server.URL, httpruntime.NewToken(), reins.HTTPOptions{})
	if err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() {
		_, err := client.Result(ctx, "run", reins.Wait(30*time.Second))
		done <- err
	}()
	<-arrived
	if err := client.Close(); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-done:
		if !errors.Is(err, reins.ErrClosed) {
			t.Fatalf("a request in flight at Close: %v", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("Close did not cancel the request in flight")
	}
	if _, err := client.Result(ctx, "run"); !errors.Is(err, reins.ErrClosed) {
		t.Fatalf("after Close: %v", err)
	}
}

// Two runs call the same served tool at the same time. Call IDs are unique within a run only,
// so both leased requests have the same id; the binding keeps them apart by their leases, each
// run gets its own value, and a handler sees the call ID of its run's events (section 11.6).
func TestHTTPLeasesOfTwoRunsWithTheSameCallIDStayApart(t *testing.T) {
	server := startHTTP(t, nil)
	var mu sync.Mutex
	seen := map[string]string{} // run -> the call's ID
	both := make(chan struct{})
	var once sync.Once
	gate := reins.NewTool(reins.ToolSpec{
		Name: "gate", Description: "Waits for the other run's call.", InputSchema: map[string]any{"type": "object"}, Idempotent: true,
	}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		mu.Lock()
		seen[call.Run] = call.ID
		if len(seen) == 2 {
			once.Do(func() { close(both) })
		}
		mu.Unlock()
		select {
		case <-both:
		case <-ctx.Done():
			return reins.ToolResult{}, ctx.Err()
		}
		return reins.ToolResult{Value: map[string]any{"run": call.Run}}, nil
	})
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		result, err := ctx.Tool("gate", map[string]any{})
		if err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(result.Value)
	})
	client, _ := connectHTTP(t, server, reins.HTTPOptions{
		Controllers: map[string]reins.Controller{"script": script},
		Tools:       []reins.Tool{gate},
		Worker:      "go-host",
	})
	ctx := timeout(t)
	for _, run := range []string{"first", "second"} {
		if _, err := client.Start(ctx, reins.StartParams{
			Run: run,
			Config: reins.RunConfig{
				Controller: reins.Hosted("script"),
				Tools:      []string{"gate"},
				Policy:     reins.StaticPolicy(reins.DecisionAllow),
			},
		}); err != nil {
			t.Fatal(err)
		}
	}
	for _, run := range []string{"first", "second"} {
		result, err := client.Wait(ctx, run)
		if err != nil || result.Status != reins.StatusCompleted {
			t.Fatalf("%s: %+v %v", run, result, err)
		}
		if want := fmt.Sprintf(`{"run":%q}`, run); string(result.Output) != want {
			t.Fatalf("%s: output %s, want %s", run, result.Output, want)
		}
		page, err := client.EventsPage(ctx, run, 0, reins.Limit(1000))
		if err != nil {
			t.Fatal(err)
		}
		var started struct {
			Call string `json:"call"`
		}
		for _, event := range page.Events {
			if event.Type == "tool.started" {
				if err := event.Into(&started); err != nil {
					t.Fatal(err)
				}
			}
		}
		mu.Lock()
		id := seen[run]
		mu.Unlock()
		if started.Call == "" || id != started.Call {
			t.Fatalf("%s: the handler saw the ID %q, the events say %q", run, id, started.Call)
		}
	}
	mu.Lock()
	defer mu.Unlock()
	if seen["first"] != seen["second"] {
		t.Fatalf("the call IDs of the two runs differ (%v): the test needs equal ones", seen)
	}
}
