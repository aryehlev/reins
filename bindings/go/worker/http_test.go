package worker_test

// worker.ServeHTTP against a small server: where the endpoint, the token and the name come from,
// announcements, policies, context builders, and how it stops. No error shows the token.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/httpruntime"
	"github.com/aryehlev/reins/bindings/go/worker"
)

// fakeEndpoint is a runtime's HTTP endpoint for remote workers: it accepts announcements,
// hands out the leases queued with offer, and records what arrives.
type fakeEndpoint struct {
	*httptest.Server
	mu     sync.Mutex
	refuse bool
	// capabilities answer an announcement; nil means tool, finish, fail and durable_leases.
	capabilities  []string
	tokens        []string
	announcements []map[string]any
	paths         []string
	queue         []string
	replies       chan string
	// cancelled leases have their renewal answered 409 cancelled, as when the run was cancelled.
	cancelled map[string]bool
	// refuseMembers answers an announcement that lists context builders 400 invalid_message at
	// /provides/context_builders, as a runtime that lists provide but does not take them.
	refuseMembers bool
}

func newFakeEndpoint(t *testing.T) *fakeEndpoint {
	f := &fakeEndpoint{replies: make(chan string, 16)}
	f.Server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		f.mu.Lock()
		f.tokens = append(f.tokens, strings.TrimPrefix(r.Header.Get("Authorization"), "Bearer "))
		f.paths = append(f.paths, r.URL.Path)
		refuse := f.refuse
		f.mu.Unlock()
		w.Header().Set("Content-Type", "application/json")
		switch {
		case strings.HasSuffix(r.URL.Path, "/hello"):
			if refuse {
				w.Header().Set("WWW-Authenticate", `Bearer realm="reins", error="insufficient_scope"`)
				w.WriteHeader(http.StatusUnauthorized)
				_, _ = w.Write([]byte(`{"error":{"code":"unauthorized","message":"the principal may not serve the worker","data":{"reason":"not_permitted"}}}`))
				return
			}
			var announcement map[string]any
			_ = json.Unmarshal(body, &announcement)
			f.mu.Lock()
			f.announcements = append(f.announcements, announcement)
			capabilities := f.capabilities
			refuseMembers := f.refuseMembers
			f.mu.Unlock()
			if provides, _ := announcement["provides"].(map[string]any); refuseMembers && provides["context_builders"] != nil {
				w.WriteHeader(http.StatusBadRequest)
				_, _ = w.Write([]byte(`{"error":{"code":"invalid_message","message":"context builders are not taken","data":{"path":"/provides/context_builders"}}}`))
				return
			}
			if capabilities == nil {
				capabilities = []string{"tool", "finish", "fail", "durable_leases"}
			}
			answer, _ := json.Marshal(map[string]any{"protocol": 1, "runtime": map[string]any{"name": "fake", "version": "0"}, "capabilities": capabilities})
			_, _ = w.Write(answer)
		case strings.HasSuffix(r.URL.Path, "/lease"):
			f.mu.Lock()
			if len(f.queue) > 0 {
				next := f.queue[0]
				f.queue = f.queue[1:]
				f.mu.Unlock()
				if next == helloRequired {
					w.WriteHeader(http.StatusConflict)
					_, _ = w.Write([]byte(`{"error":{"code":"conflict","message":"announce first","data":{"reason":"hello_required"}}}`))
					return
				}
				_, _ = w.Write([]byte(next))
				return
			}
			f.mu.Unlock()
			select {
			case <-time.After(50 * time.Millisecond):
			case <-r.Context().Done():
			}
			w.WriteHeader(http.StatusNoContent)
		case strings.HasSuffix(r.URL.Path, "/renew"):
			parts := strings.Split(r.URL.Path, "/")
			f.mu.Lock()
			cancelled := f.cancelled[parts[len(parts)-2]]
			f.mu.Unlock()
			if cancelled {
				w.WriteHeader(http.StatusConflict)
				_, _ = w.Write([]byte(`{"error":{"code":"cancelled","message":"the run was cancelled"}}`))
				return
			}
			_, _ = w.Write([]byte(`{"expires_in_ms":30000}`))
		default:
			_, _ = w.Write([]byte(`{}`))
			if strings.HasSuffix(r.URL.Path, "/reply") {
				f.replies <- string(body)
			}
		}
	}))
	t.Cleanup(f.Server.Close)
	return f
}

func (f *fakeEndpoint) offer(lease, tool string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.queue = append(f.queue, fmt.Sprintf(`{"lease":%q,"expires_in_ms":30000,"request":{"v":1,"op":"invoke","id":"c-%s","capability":"tool:%s","run":"r","args":{"text":"a b"},"deadline_ms":600000,"effect":"r/1"}}`, lease, lease, tool))
}

// helloRequired in the queue answers a lease with 409 conflict, data.reason hello_required.
const helloRequired = "hello_required"

// queueRaw queues a lease answer, or helloRequired.
func (f *fakeEndpoint) queueRaw(answer string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.queue = append(f.queue, answer)
}

// offerPolicyQuery queues the lease of a policy query of the policy name.
func (f *fakeEndpoint) offerPolicyQuery(lease, name string) {
	f.offerPolicyQueryWith(lease, name, 30000, 10000)
}

// offerPolicyQueryWith queues the lease of a policy query with the lease's expiry and the
// query's deadline_ms.
func (f *fakeEndpoint) offerPolicyQueryWith(lease, name string, expiresMS, deadlineMS int) {
	f.queueRaw(fmt.Sprintf(`{"lease":%q,"expires_in_ms":%d,"request":{"v":1,"op":"invoke","id":"run_1/%s/policy","capability":"policy:%s","run":"run_1","args":{"effect":"run_1/3","tool":"fs.write","args":{"path":"a.txt"},"args_hash":"sha256:%s","effects":["fs.write"],"paths":["a.txt"]},"deadline_ms":%d}}`,
		lease, expiresMS, lease, name, strings.Repeat("0", 64), deadlineMS))
}

func (f *fakeEndpoint) seen() (tokens []string, announcements []map[string]any) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]string(nil), f.tokens...), append([]map[string]any(nil), f.announcements...)
}

// clearWorkerEnv removes the worker's variables for the test.
func clearWorkerEnv(t *testing.T) {
	for _, name := range []string{worker.URLEnv, worker.TokenFileEnv, worker.TokenEnv, worker.WorkerEnv} {
		t.Setenv(name, "")
		_ = os.Unsetenv(name)
	}
}

// serveUntilReady runs ServeHTTP until Ready, then ends its context, and returns what it
// returned.
func serveUntilReady(t *testing.T, opts worker.HTTPOptions) (error, bool) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	ready := false
	opts.Ready = func() {
		ready = true
		cancel()
	}
	if opts.Logf == nil {
		opts.Logf = t.Logf
	}
	err := worker.ServeHTTP(ctx, opts)
	return err, ready
}

func writeToken(t *testing.T, content string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "worker.token")
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

// TestServeHTTPTokenSources: the token is HTTPOptions.Token, else the file HTTPOptions.TokenFile
// names, else the file $REINS_TOKEN_FILE names, else $REINS_TOKEN; REINS_TOKEN is removed from
// the environment whichever was used. The endpoint and the name come from REINS_URL and
// REINS_WORKER when the options leave them empty.
func TestServeHTTPTokenSources(t *testing.T) {
	fromOptions, fromFile, fromEnvFile, fromEnv := httpruntime.NewToken(), httpruntime.NewToken(), httpruntime.NewToken(), httpruntime.NewToken()
	cases := []struct {
		name  string
		setup func(t *testing.T, opts *worker.HTTPOptions)
		want  string
	}{
		{"options first", func(t *testing.T, opts *worker.HTTPOptions) {
			opts.Token, opts.TokenFile = fromOptions, writeToken(t, fromFile)
			t.Setenv(worker.TokenFileEnv, writeToken(t, fromEnvFile))
			t.Setenv(worker.TokenEnv, fromEnv)
		}, fromOptions},
		{"the file of the options, trimmed", func(t *testing.T, opts *worker.HTTPOptions) {
			opts.TokenFile = writeToken(t, "\n  "+fromFile+"\r\n")
			t.Setenv(worker.TokenFileEnv, writeToken(t, fromEnvFile))
			t.Setenv(worker.TokenEnv, fromEnv)
		}, fromFile},
		{"the file of the environment over the variable", func(t *testing.T, opts *worker.HTTPOptions) {
			t.Setenv(worker.TokenFileEnv, writeToken(t, fromEnvFile+"\n"))
			t.Setenv(worker.TokenEnv, fromEnv)
		}, fromEnvFile},
		{"the variable", func(t *testing.T, opts *worker.HTTPOptions) {
			t.Setenv(worker.TokenEnv, fromEnv)
		}, fromEnv},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			clearWorkerEnv(t)
			endpoint := newFakeEndpoint(t)
			t.Setenv(worker.URLEnv, endpoint.URL)
			t.Setenv(worker.WorkerEnv, "go-words")
			opts := worker.HTTPOptions{Options: worker.Options{Tools: []reins.Tool{wordsTool()}}}
			c.setup(t, &opts)
			err, ready := serveUntilReady(t, opts)
			if err != nil || !ready {
				t.Fatalf("ServeHTTP: %v (ready %v)", err, ready)
			}
			tokens, announcements := endpoint.seen()
			if len(tokens) == 0 || tokens[0] != c.want {
				t.Fatalf("the first request carried another token")
			}
			for _, token := range tokens {
				if token != c.want {
					t.Fatal("a request carried another token")
				}
			}
			if _, set := os.LookupEnv(worker.TokenEnv); set {
				t.Fatalf("%s is still in the environment", worker.TokenEnv)
			}
			if len(announcements) != 1 {
				t.Fatalf("%d announcements", len(announcements))
			}
			info, _ := announcements[0]["worker"].(map[string]any)
			capabilities, _ := announcements[0]["capabilities"].([]any)
			if info["name"] != worker.DefaultName || !slices.Contains(capabilities, any(reins.CapDurableLeases)) {
				t.Fatalf("the announcement %v", announcements[0])
			}
		})
	}
}

// TestServeHTTPRefusesWhatItCannotUse: no token, no endpoint, no name, a token file that is too
// long, empty, a directory or missing, an out-of-range Leases and policies stop ServeHTTP before
// it sends anything; an error about a token file names the file and never its content.
func TestServeHTTPRefusesWhatItCannotUse(t *testing.T) {
	secret := httpruntime.NewToken()
	long := writeToken(t, secret+strings.Repeat("x", worker.MaxTokenFile))
	empty := writeToken(t, " \n\t")
	directory := t.TempDir()
	missing := filepath.Join(t.TempDir(), "absent.token")
	cases := []struct {
		name  string
		opts  func(endpoint string) worker.HTTPOptions
		names string
	}{
		{"no token", func(endpoint string) worker.HTTPOptions {
			return worker.HTTPOptions{URL: endpoint, Worker: "w"}
		}, "needs a token"},
		{"no endpoint", func(string) worker.HTTPOptions {
			return worker.HTTPOptions{Token: secret, Worker: "w"}
		}, "needs the endpoint"},
		{"no name", func(endpoint string) worker.HTTPOptions {
			return worker.HTTPOptions{URL: endpoint, Token: secret}
		}, "name"},
		{"a token file too long", func(endpoint string) worker.HTTPOptions {
			return worker.HTTPOptions{URL: endpoint, Worker: "w", TokenFile: long}
		}, long},
		{"an empty token file", func(endpoint string) worker.HTTPOptions {
			return worker.HTTPOptions{URL: endpoint, Worker: "w", TokenFile: empty}
		}, empty},
		{"a directory", func(endpoint string) worker.HTTPOptions {
			return worker.HTTPOptions{URL: endpoint, Worker: "w", TokenFile: directory}
		}, directory},
		{"a missing file", func(endpoint string) worker.HTTPOptions {
			return worker.HTTPOptions{URL: endpoint, Worker: "w", TokenFile: missing}
		}, missing},
		{"negative leases", func(endpoint string) worker.HTTPOptions {
			return worker.HTTPOptions{URL: endpoint, Worker: "w", Token: secret, Leases: -1}
		}, "leases"},
		{"too many leases", func(endpoint string) worker.HTTPOptions {
			return worker.HTTPOptions{URL: endpoint, Worker: "w", Token: secret, Leases: worker.MaxLeases + 1}
		}, "leases"},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			clearWorkerEnv(t)
			endpoint := newFakeEndpoint(t)
			opts := c.opts(endpoint.URL)
			opts.Tools = []reins.Tool{wordsTool()}
			err, ready := serveUntilReady(t, opts)
			if err == nil || ready {
				t.Fatalf("ServeHTTP: %v (ready %v)", err, ready)
			}
			if !strings.Contains(err.Error(), c.names) {
				t.Fatalf("the error does not name %q: %v", c.names, err)
			}
			if strings.Contains(err.Error(), secret) || strings.Contains(err.Error(), "xxxx") {
				t.Fatalf("the error shows the token: %v", err)
			}
			if tokens, _ := endpoint.seen(); len(tokens) != 0 {
				t.Fatalf("%d requests were sent", len(tokens))
			}
		})
	}
	// The largest token file that may be read is read.
	t.Run("the largest token file", func(t *testing.T) {
		clearWorkerEnv(t)
		endpoint := newFakeEndpoint(t)
		padded := writeToken(t, secret+strings.Repeat(" ", worker.MaxTokenFile-len(secret)))
		err, ready := serveUntilReady(t, worker.HTTPOptions{URL: endpoint.URL, Worker: "w", TokenFile: padded,
			Options: worker.Options{Tools: []reins.Tool{wordsTool()}}})
		if err != nil || !ready {
			t.Fatalf("ServeHTTP: %v (ready %v)", err, ready)
		}
	})
}

// TestServeHTTPReadyAfterAnnounce: Ready is called once the runtime accepted the announcement,
// never when it refused it; then ServeHTTP returns the refusal.
func TestServeHTTPReadyAfterAnnounce(t *testing.T) {
	clearWorkerEnv(t)
	endpoint := newFakeEndpoint(t)
	var announcedAtReady int
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	err := worker.ServeHTTP(ctx, worker.HTTPOptions{
		URL: endpoint.URL, Worker: "w", Token: httpruntime.NewToken(),
		Options: worker.Options{Tools: []reins.Tool{wordsTool()}, Logf: t.Logf},
		Ready: func() {
			_, announcements := endpoint.seen()
			announcedAtReady = len(announcements)
			cancel()
		},
	})
	if err != nil || announcedAtReady != 1 {
		t.Fatalf("ServeHTTP: %v, %d announcements when ready", err, announcedAtReady)
	}

	endpoint.mu.Lock()
	endpoint.refuse = true
	endpoint.mu.Unlock()
	err, ready := serveUntilReady(t, worker.HTTPOptions{URL: endpoint.URL, Worker: "w", Token: httpruntime.NewToken(),
		Options: worker.Options{Tools: []reins.Tool{wordsTool()}}})
	if !reins.IsCode(err, reins.CodeUnauthorized) || ready {
		t.Fatalf("a refused announcement: %v (ready %v)", err, ready)
	}
}

// TestServeHTTPStopsOnContext: the end of the context cancels the handlers of the leases in
// flight; ServeHTTP returns nil once they returned, and ErrHandlersRunning after Grace when one
// ignores its context.
func TestServeHTTPStopsOnContext(t *testing.T) {
	for _, cooperative := range []bool{true, false} {
		t.Run(fmt.Sprintf("cooperative %v", cooperative), func(t *testing.T) {
			clearWorkerEnv(t)
			endpoint := newFakeEndpoint(t)
			started, release := make(chan struct{}), make(chan struct{})
			defer close(release)
			tool := reins.NewTool(reins.ToolSpec{Name: "waits", Description: "Waits."},
				func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
					close(started)
					if cooperative {
						<-ctx.Done()
					} else {
						<-release
					}
					return reins.ToolResult{}, ctx.Err()
				})
			endpoint.offer("l-1", "waits")
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			returned := make(chan error, 1)
			go func() {
				returned <- worker.ServeHTTP(ctx, worker.HTTPOptions{URL: endpoint.URL, Worker: "w", Token: httpruntime.NewToken(),
					Options: worker.Options{Tools: []reins.Tool{tool}, Grace: 300 * time.Millisecond, Logf: t.Logf}})
			}()
			select {
			case <-started:
			case err := <-returned:
				t.Fatalf("ServeHTTP returned %v before the handler started", err)
			case <-time.After(20 * time.Second):
				t.Fatal("the lease was not served")
			}
			began := time.Now()
			cancel()
			select {
			case err := <-returned:
				took := time.Since(began)
				if cooperative && (err != nil || took > 5*time.Second) {
					t.Fatalf("ServeHTTP returned %v after %v", err, took)
				}
				if !cooperative && (!errors.Is(err, worker.ErrHandlersRunning) || took < 250*time.Millisecond || took > 10*time.Second) {
					t.Fatalf("ServeHTTP returned %v after %v, want ErrHandlersRunning after about 300ms", err, took)
				}
			case <-time.After(20 * time.Second):
				t.Fatal("ServeHTTP did not return after its context ended")
			}
		})
	}
}

// policyServer runs ServeHTTP with a tool and the policy review against the endpoint until
// the test ends.
func policyServer(t *testing.T, endpoint *fakeEndpoint) {
	t.Helper()
	policyServerWith(t, endpoint, map[string]reins.Policy{"review": reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
		return reins.PolicyDecision{Decision: reins.DecisionDeny, Reason: query.Run + " " + query.Tool}, nil
	})})
}

// policyServerWith runs ServeHTTP with a tool and the policies until the test ends.
func policyServerWith(t *testing.T, endpoint *fakeEndpoint, policies map[string]reins.Policy) {
	t.Helper()
	clearWorkerEnv(t)
	ctx, cancel := context.WithCancel(context.Background())
	returned := make(chan error, 1)
	ready := make(chan struct{})
	go func() {
		returned <- worker.ServeHTTP(ctx, worker.HTTPOptions{URL: endpoint.URL, Worker: "w", Token: httpruntime.NewToken(),
			Ready:   func() { close(ready) },
			Options: worker.Options{Tools: []reins.Tool{wordsTool()}, Logf: t.Logf, Policies: policies}})
	}()
	select {
	case <-ready:
	case err := <-returned:
		t.Fatalf("ServeHTTP: %v", err)
	case <-time.After(20 * time.Second):
		t.Fatal("ServeHTTP did not announce")
	}
	t.Cleanup(func() {
		cancel()
		select {
		case err := <-returned:
			if err != nil {
				t.Errorf("ServeHTTP: %v", err)
			}
		case <-time.After(20 * time.Second):
			t.Error("ServeHTTP did not return")
		}
	})
}

// nextReply is the next reply the worker posted, decoded.
func (f *fakeEndpoint) nextReply(t *testing.T) map[string]any {
	t.Helper()
	select {
	case body := <-f.replies:
		var reply map[string]any
		if err := json.Unmarshal([]byte(body), &reply); err != nil {
			t.Fatalf("a reply that is not JSON: %q", body)
		}
		return reply
	case <-time.After(20 * time.Second):
		t.Fatal("the worker posted no reply")
		return nil
	}
}

// announced reports the capabilities and the provided policies of an announcement.
func announced(t *testing.T, announcement map[string]any) (capabilities []string, policies []string, tools int) {
	t.Helper()
	listed, _ := announcement["capabilities"].([]any)
	capabilities = strings_(listed)
	provides := object(t, announcement["provides"], "provides")
	items, _ := provides["policies"].([]any)
	for _, item := range items {
		name, _ := object(t, item, "policy")["name"].(string)
		policies = append(policies, name)
	}
	listedTools, _ := provides["tools"].([]any)
	return capabilities, policies, len(listedTools)
}

// TestServeHTTPAnnouncesPoliciesTwice: a remote worker that serves policies announces first
// with the worker capability policies and without provides.policies, and again with them once
// the response lists policies (section 11.6, revision 1.4); a leased policy query is answered
// with the policy's decision; after a lease answered hello_required both announcements are
// made again.
func TestServeHTTPAnnouncesPoliciesTwice(t *testing.T) {
	endpoint := newFakeEndpoint(t)
	endpoint.capabilities = []string{"tool", "finish", "fail", "durable_leases", "policies"}
	policyServer(t, endpoint)
	check := func(announcements []map[string]any) {
		t.Helper()
		if len(announcements) != 2 {
			t.Fatalf("%d announcements, want 2", len(announcements))
		}
		for index, want := range [][]string{nil, {"review"}} {
			capabilities, policies, tools := announced(t, announcements[index])
			if !slices.Contains(capabilities, reins.CapPolicies) || !slices.Contains(capabilities, reins.CapDurableLeases) ||
				!slices.Equal(policies, want) || tools != 1 {
				t.Fatalf("announcement %d: capabilities %v, policies %v, %d tools", index+1, capabilities, policies, tools)
			}
		}
		first, _ := json.Marshal(announcements[0]["capabilities"])
		second, _ := json.Marshal(announcements[1]["capabilities"])
		if string(first) != string(second) {
			t.Fatalf("the announcements differ in capabilities: %s, %s", first, second)
		}
	}
	_, announcements := endpoint.seen()
	check(announcements)

	endpoint.offerPolicyQuery("l-1", "review")
	reply := endpoint.nextReply(t)
	value := object(t, reply["value"], "the decision")
	if reply["id"] != "run_1/l-1/policy" || value["decision"] != "deny" || value["reason"] != "run_1 fs.write" {
		t.Fatalf("the reply to a leased policy query: %v", reply)
	}

	endpoint.queueRaw(helloRequired)
	endpoint.offerPolicyQuery("l-2", "review")
	reply = endpoint.nextReply(t)
	if reply["id"] != "run_1/l-2/policy" || object(t, reply["value"], "the decision")["decision"] != "deny" {
		t.Fatalf("the reply after announcing again: %v", reply)
	}
	_, announcements = endpoint.seen()
	check(announcements[2:])
}

// TestServeHTTPPolicyQueriesEndAtTheirDeadlineAndOnCancel: a leased policy query's context ends
// at the query's deadline_ms (the reply is then deadline_exceeded, which the runtime counts as
// deny) and when a renewal of its lease answers cancelled.
func TestServeHTTPPolicyQueriesEndAtTheirDeadlineAndOnCancel(t *testing.T) {
	endpoint := newFakeEndpoint(t)
	endpoint.capabilities = []string{"tool", "finish", "fail", "durable_leases", "policies"}
	endpoint.cancelled = map[string]bool{"l-cancel": true}
	ended := make(chan error, 2)
	policyServerWith(t, endpoint, map[string]reins.Policy{"slow": reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
		<-ctx.Done()
		ended <- ctx.Err()
		return reins.PolicyDecision{}, ctx.Err()
	})})
	wait := func(what string) error {
		t.Helper()
		select {
		case err := <-ended:
			return err
		case <-time.After(20 * time.Second):
			t.Fatalf("the policy's context did not end at %s", what)
			return nil
		}
	}

	began := time.Now()
	endpoint.offerPolicyQueryWith("l-deadline", "slow", 30000, 300)
	if err := wait("its deadline"); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("at the deadline the context ended with %v", err)
	}
	reply := endpoint.nextReply(t)
	if failure := errorOf(t, reply); reply["id"] != "run_1/l-deadline/policy" || failure["code"] != string(reins.CodeDeadlineExceeded) {
		t.Fatalf("the reply at the deadline: %v", reply)
	}
	if elapsed := time.Since(began); elapsed > 10*time.Second {
		t.Fatalf("the deadline of 300 ms took %v", elapsed)
	}

	// The renewal (at half of the 400 ms lease) answers cancelled: the context ends.
	endpoint.offerPolicyQueryWith("l-cancel", "slow", 400, 600000)
	if err := wait("the cancellation"); !errors.Is(err, context.Canceled) {
		t.Fatalf("on cancel the context ended with %v", err)
	}
}

// TestServeHTTPWithoutThePoliciesCapability: when the response does not list policies the
// worker announces once, never lists its policies, and answers a leased policy query
// unsupported_capability.
func TestServeHTTPWithoutThePoliciesCapability(t *testing.T) {
	endpoint := newFakeEndpoint(t)
	policyServer(t, endpoint)
	_, announcements := endpoint.seen()
	if len(announcements) != 1 {
		t.Fatalf("%d announcements, want 1", len(announcements))
	}
	if capabilities, policies, _ := announced(t, announcements[0]); !slices.Contains(capabilities, reins.CapPolicies) || policies != nil {
		t.Fatalf("the announcement: capabilities %v, policies %v", capabilities, policies)
	}
	endpoint.offerPolicyQuery("l-1", "review")
	reply := endpoint.nextReply(t)
	if failure := errorOf(t, reply); failure["code"] != string(reins.CodeUnsupportedCapability) {
		t.Fatalf("a policy query the runtime could not have formed: %v", reply)
	}
	endpoint.offer("l-2", "text.words")
	if reply := endpoint.nextReply(t); object(t, reply["value"], "the value")["words"] != float64(2) {
		t.Fatalf("a tool call: %v", reply)
	}
}

// TestServeHTTPFallsBackToAPlainAnnouncement: when the response lists provide the worker
// announces again with its context builders (revision 1.4); a runtime that refuses them with
// invalid_message at /provides gets the plain announcement again, the worker keeps serving its
// tools, and answers a leased context request unsupported_capability (section 11.6).
func TestServeHTTPFallsBackToAPlainAnnouncement(t *testing.T) {
	clearWorkerEnv(t)
	endpoint := newFakeEndpoint(t)
	endpoint.capabilities = []string{"tool", "finish", "fail", "durable_leases", "provide"}
	endpoint.refuseMembers = true
	builder := reins.ContextBuilderFunc(func(ctx context.Context, request reins.ContextRequest) (reins.ContextValue, error) {
		return reins.ContextValue{Args: map[string]any{}, Items: []reins.ContextItem{}}, nil
	})
	ctx, cancel := context.WithCancel(context.Background())
	returned := make(chan error, 1)
	ready := make(chan struct{})
	go func() {
		returned <- worker.ServeHTTP(ctx, worker.HTTPOptions{URL: endpoint.URL, Worker: "w", Token: httpruntime.NewToken(),
			Ready: func() { close(ready) },
			Options: worker.Options{Tools: []reins.Tool{wordsTool()}, Logf: t.Logf,
				ContextBuilders: map[string]reins.ContextBuilder{"notes": builder}}})
	}()
	select {
	case <-ready:
	case err := <-returned:
		t.Fatalf("ServeHTTP: %v", err)
	case <-time.After(20 * time.Second):
		t.Fatal("ServeHTTP did not announce")
	}
	t.Cleanup(func() {
		cancel()
		select {
		case err := <-returned:
			if err != nil {
				t.Errorf("ServeHTTP: %v", err)
			}
		case <-time.After(20 * time.Second):
			t.Error("ServeHTTP did not return")
		}
	})
	_, announcements := endpoint.seen()
	if len(announcements) != 3 {
		t.Fatalf("%d announcements, want 3: %v", len(announcements), announcements)
	}
	for index, members := range []bool{false, true, false} {
		provides := object(t, announcements[index]["provides"], "provides")
		capabilities, _ := announcements[index]["capabilities"].([]any)
		if (provides["context_builders"] != nil) != members || provides["tools"] == nil || !slices.Contains(strings_(capabilities), reins.CapProvide) {
			t.Fatalf("announcement %d: %v", index+1, announcements[index])
		}
	}
	endpoint.queueRaw(`{"lease":"l-1","expires_in_ms":30000,"request":{"v":1,"op":"invoke","id":"r/c1","capability":"context:notes","run":"r","effect":"r/1",` +
		`"args":{"role":"coder","args":{"messages":[]},"max_tokens":1000},"deadline_ms":10000}}`)
	if reply := endpoint.nextReply(t); errorOf(t, reply)["code"] != string(reins.CodeUnsupportedCapability) {
		t.Fatalf("a context request after the plain announcement: %v", reply)
	}
	endpoint.offer("l-2", "text.words")
	if reply := endpoint.nextReply(t); object(t, reply["value"], "the value")["words"] != float64(2) {
		t.Fatalf("a tool call: %v", reply)
	}
}
