package worker_test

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
	mu            sync.Mutex
	refuse        bool
	tokens        []string
	announcements []map[string]any
	paths         []string
	queue         []string
	replies       chan string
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
			f.mu.Unlock()
			_, _ = w.Write([]byte(`{"protocol":1,"runtime":{"name":"fake","version":"0"},"capabilities":["tool","finish","fail","durable_leases"]}`))
		case strings.HasSuffix(r.URL.Path, "/lease"):
			f.mu.Lock()
			if len(f.queue) > 0 {
				next := f.queue[0]
				f.queue = f.queue[1:]
				f.mu.Unlock()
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
	policy := reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
		return reins.PolicyDecision{Decision: "allow"}, nil
	})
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
		{"policies", func(endpoint string) worker.HTTPOptions {
			return worker.HTTPOptions{URL: endpoint, Worker: "w", Token: secret,
				Options: worker.Options{Policies: map[string]reins.Policy{"p": policy}}}
		}, "policies"},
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
