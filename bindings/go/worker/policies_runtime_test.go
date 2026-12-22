package worker_test

// Policies that a worker serves, under the real runtime, over a pipe and over HTTP: allow, deny, defer, no
// answer in time, and a run that is cancelled meanwhile.

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/httpruntime"
)

// The tests in this file run policies served by workers under a real runtime (protocol sections
// 7.8, 9 and 11.6, revision 1.4): the Go policy worker internal/testworkers/policies as a process
// worker over pipes and as a remote worker over HTTP, and the host's own remote worker of
// reins.ConnectHTTP. Each run names its policy with reins.WorkerPolicy.

// policyTools are the tools the runs call, served by the host; none has an effect.
func policyTools() []reins.Tool {
	var tools []reins.Tool
	for _, name := range []string{"note", "erase", "ask"} {
		served := name
		tools = append(tools, reins.NewTool(reins.ToolSpec{Name: name, Description: "The tool " + name + ".", Effects: []string{}, Idempotent: true},
			func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
				return reins.ToolResult{Value: map[string]any{"done": served}}, nil
			}))
	}
	return tools
}

// callEach is a host controller that calls each tool in turn and finishes with what became of
// each: "done", or the code of the error the call failed with.
func callEach(tools ...string) reins.Controller {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		outcome := map[string]any{}
		for _, name := range tools {
			_, err := ctx.Tool(name, map[string]any{})
			var failure *reins.Error
			switch {
			case err == nil:
				outcome[name] = "done"
			case errors.As(err, &failure):
				outcome[name] = string(failure.Code)
			default:
				return reins.Outcome{}, err
			}
		}
		return ctx.Success(outcome)
	})
}

// policyDecisions are the tool, decision and reason of the run's policy.decided events.
func policyDecisions(t *testing.T, client *reins.Client, run string) [][3]string {
	t.Helper()
	events, _, err := client.Events(deadline(t), run, 0, reins.Limit(1000))
	if err != nil {
		t.Fatal(err)
	}
	var decisions [][3]string
	for _, event := range events {
		if event.Type != "policy.decided" {
			continue
		}
		var decided struct {
			Tool     string `json:"tool"`
			Decision string `json:"decision"`
			Reason   string `json:"reason"`
		}
		if err := json.Unmarshal(event.Raw, &decided); err != nil {
			t.Fatal(err)
		}
		decisions = append(decisions, [3]string{decided.Tool, decided.Decision, decided.Reason})
	}
	return decisions
}

// waitForFile waits until the policy worker has written the file of its directory.
func waitForFile(t *testing.T, dir, name string, want ...string) string {
	t.Helper()
	// The worker creates the file before it writes the line, so a read can see it empty or
	// partly written: wait for one of the wanted contents, and return what is there at the limit.
	limit := time.Now().Add(20 * time.Second)
	for {
		data, err := os.ReadFile(filepath.Join(dir, name))
		if err == nil && slices.Contains(want, string(data)) {
			return string(data)
		}
		if time.Now().After(limit) {
			if err != nil {
				t.Fatalf("the policy worker did not write %s within 20s", name)
			}
			return string(data)
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// playReview starts a run whose policy is review: note is allowed, erase denied, and ask
// deferred to a person, who allows it. It checks what the run and the policy saw.
func playReview(t *testing.T, client *reins.Client, config reins.RunConfig, dir string) {
	t.Helper()
	ctx := deadline(t)
	config.Controller = reins.Hosted("each")
	config.Tools = []string{"note", "erase", "ask"}
	snapshot, err := client.Start(ctx, reins.StartParams{Config: config})
	if err != nil {
		t.Fatalf("Start: %v", err)
	}
	var pending reins.RunResult
	for {
		pending, err = client.Result(ctx, snapshot.Run, reins.Wait(time.Second))
		if err != nil {
			t.Fatal(err)
		}
		if pending.Status == reins.StatusAwaitingApproval || pending.Status.Final() {
			break
		}
	}
	if pending.Status != reins.StatusAwaitingApproval || len(pending.Pending) != 1 || pending.Pending[0].Tool != "ask" {
		t.Fatalf("the run did not wait for an approval of ask: %+v", pending)
	}
	if _, err := client.Resolve(ctx, snapshot.Run, pending.Pending[0].ID, reins.Allow()); err != nil {
		t.Fatal(err)
	}
	finishedWith(t, client, snapshot.Run, map[string]any{"note": "done", "erase": string(reins.CodeDenied), "ask": "done"})
	want := [][3]string{{"note", "allow", "reviewed"}, {"erase", "deny", "erasing needs a person"}, {"ask", "defer", "a person decides"}}
	if got := policyDecisions(t, client, snapshot.Run); !reflect.DeepEqual(got, want) {
		t.Fatalf("policy.decided %v, want %v", got, want)
	}
	if dir != "" {
		if got := waitForFile(t, dir, "review.log", "note\nerase\nask\n"); got != "note\nerase\nask\n" {
			t.Fatalf("the policy saw %q", got)
		}
	}
}

// playDeadline starts a run whose policy never answers, with a decide deadline of 1.5 s: the
// query denies at its deadline, and the policy's handler stops. It learns it from its own
// deadline or from the runtime, which cancels a query it stopped waiting for (over HTTP: refuses
// the renewal of its lease), whichever comes first.
func playDeadline(t *testing.T, client *reins.Client, config reins.RunConfig, dir string) {
	t.Helper()
	config.Controller = reins.Hosted("note")
	config.Tools = []string{"note"}
	config.Deadlines = &reins.Deadlines{DecideMS: 1500}
	snapshot, err := client.Start(deadline(t), reins.StartParams{Config: config})
	if err != nil {
		t.Fatalf("Start: %v", err)
	}
	finishedWith(t, client, snapshot.Run, map[string]any{"note": string(reins.CodeDenied)})
	decisions := policyDecisions(t, client, snapshot.Run)
	if len(decisions) != 1 || decisions[0][0] != "note" || decisions[0][1] != "deny" {
		t.Fatalf("policy.decided %v, want one deny of note", decisions)
	}
	if dir != "" {
		if ended := waitForFile(t, dir, "slow.ended", "deadline\n", "cancelled\n"); ended != "deadline\n" && ended != "cancelled\n" {
			t.Fatalf("slow.ended %q", ended)
		}
	}
}

// playCancel starts a run whose policy never answers and cancels it while the query waits: the
// runtime cancels the query, which the policy's handler sees, and the tool never runs.
func playCancel(t *testing.T, client *reins.Client, config reins.RunConfig, dir string, invoked func() bool) {
	t.Helper()
	ctx := deadline(t)
	config.Controller = reins.Hosted("note")
	config.Tools = []string{"note"}
	snapshot, err := client.Start(ctx, reins.StartParams{Config: config})
	if err != nil {
		t.Fatalf("Start: %v", err)
	}
	limit := time.Now().Add(20 * time.Second)
	for !invoked() {
		if time.Now().After(limit) {
			t.Fatal("the policy was not asked within 20s")
		}
		time.Sleep(20 * time.Millisecond)
	}
	cancelled, err := client.Cancel(ctx, snapshot.Run)
	if err != nil || cancelled.Status != reins.StatusCancelled {
		t.Fatalf("Cancel: %+v, %v", cancelled, err)
	}
	if dir != "" {
		if ended := waitForFile(t, dir, "slow.ended", "cancelled\n"); ended != "cancelled\n" {
			t.Fatalf("the query of the cancelled run ended with %q", ended)
		}
	}
	events, _, err := client.Events(ctx, snapshot.Run, 0, reins.Limit(1000))
	if err != nil {
		t.Fatal(err)
	}
	var types []string
	for _, event := range events {
		types = append(types, event.Type)
	}
	if want := []string{"run.started", "step.decided", "run.cancelled"}; !reflect.DeepEqual(types, want) {
		t.Fatalf("events %v, want %v", types, want)
	}
}

func fileExists(dir, name string) func() bool {
	return func() bool {
		_, err := os.Stat(filepath.Join(dir, name))
		return err == nil
	}
}

// policyHost are the options of a host that serves the controllers and tools of the runs.
func policyHost() reins.Options {
	return reins.Options{
		Controllers: map[string]reins.Controller{"each": callEach("note", "erase", "ask"), "note": callEach("note")},
		Tools:       policyTools(),
	}
}

// TestAProcessWorkerServesThePolicyOfARun: the runtime starts the policy worker from
// config.workers, offers it the worker capability policies, and asks its policy review about each
// tool call of the run: allow, deny (the tool never runs) and defer (a person allows it).
func TestAProcessWorkerServesThePolicyOfARun(t *testing.T) {
	bin, dir := testWorker(t, "policies"), t.TempDir()
	client := connectPipes(t, policyHost())
	if !client.HasCapability(reins.CapWorkerPolicies) {
		t.Fatal("the host did not negotiate worker_policies")
	}
	playReview(t, client, reins.RunConfig{
		Workers: map[string]reins.Worker{"guard": {Command: []string{bin, dir}}},
		Policy:  reins.WorkerPolicy("guard", "review"),
	}, dir)
}

// TestAProcessWorkerPolicyThatDoesNotAnswerDenies: a policy query ends at the run's decide
// deadline with deny, and the worker's handler sees its context reach the deadline.
func TestAProcessWorkerPolicyThatDoesNotAnswerDenies(t *testing.T) {
	bin, dir := testWorker(t, "policies"), t.TempDir()
	client := connectPipes(t, policyHost())
	playDeadline(t, client, reins.RunConfig{
		Workers: map[string]reins.Worker{"guard": {Command: []string{bin, dir}}},
		Policy:  reins.WorkerPolicy("guard", "slow"),
	}, dir)
}

// TestCancellingARunCancelsTheProcessWorkerPolicyQuery: the runtime sends the worker cancel for
// the query of a run that is cancelled, and the handler's context ends with context.Canceled.
func TestCancellingARunCancelsTheProcessWorkerPolicyQuery(t *testing.T) {
	bin, dir := testWorker(t, "policies"), t.TempDir()
	client := connectPipes(t, policyHost())
	playCancel(t, client, reins.RunConfig{
		Workers: map[string]reins.Worker{"guard": {Command: []string{bin, dir}}},
		Policy:  reins.WorkerPolicy("guard", "slow"),
	}, dir, fileExists(dir, "slow.log"))
}

// TestAPipeHostWithoutWorkerPoliciesCannotNameAWorkerPolicy: a host whose hello does not offer
// worker_policies (an explicit capability set without it) gets unsupported_capability, and a
// policy the worker does not serve fails the start at /config/policy/name.
func TestAPipeHostWithoutWorkerPoliciesCannotNameAWorkerPolicy(t *testing.T) {
	bin, dir := testWorker(t, "policies"), t.TempDir()
	workers := map[string]reins.Worker{"guard": {Command: []string{bin, dir}}}
	opts := policyHost()
	opts.Capabilities = reins.ScriptCapabilities
	client := connectPipes(t, opts)
	if client.HasCapability(reins.CapWorkerPolicies) {
		t.Fatal("worker_policies was negotiated without being offered")
	}
	_, err := client.Start(deadline(t), reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Hosted("note"), Tools: []string{"note"}, Workers: workers, Policy: reins.WorkerPolicy("guard", "review"),
	}})
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeUnsupportedCapability || failure.DataString("capability") != reins.CapWorkerPolicies {
		t.Fatalf("Start without worker_policies: %v", err)
	}

	offering := connectPipes(t, policyHost())
	_, err = offering.Start(deadline(t), reins.StartParams{Config: reins.RunConfig{
		Controller: reins.Hosted("note"), Tools: []string{"note"}, Workers: workers, Policy: reins.WorkerPolicy("guard", "absent"),
	}})
	if !errors.As(err, &failure) || failure.Code != reins.CodeValidationFailed || failure.DataString("path") != "/config/policy/name" {
		t.Fatalf("Start with a policy the worker does not serve: %v", err)
	}
}

// policyRuntime starts a runtime that serves HTTP, with the principal host (whose remote worker
// is go-host) and the principal workers (whose remote worker is go-guard). Short leases make a
// leased query learn of a cancellation within a second.
func policyRuntime(t *testing.T) (*httpruntime.Server, string) {
	t.Helper()
	dir := t.TempDir()
	server, err := httpruntime.Start(httpruntime.Options{
		Runtime: runtimeBinary(t),
		Dir:     dir,
		Principals: []httpruntime.Principal{
			{Name: "host", Host: true, Workers: []string{"go-host"}},
			{Name: "workers", Workers: []string{"go-guard"}},
		},
		HTTP: map[string]any{"lease_ms": 1000, "heartbeat_ms": 1000},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(server.Close)
	return server, dir
}

// startRemotePolicies starts the policy worker as the remote worker go-guard and waits for its
// line "ready", which it prints once the runtime accepted both of its announcements.
func startRemotePolicies(t *testing.T, server *httpruntime.Server, tokens, dir string) {
	t.Helper()
	worker := exec.Command(testWorker(t, "policies"), dir)
	worker.Env = append(os.Environ(),
		"REINS_URL="+server.Endpoint,
		"REINS_TOKEN_FILE="+filepath.Join(tokens, "workers.token"),
		"REINS_WORKER=go-guard",
	)
	stdout, err := worker.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	var stderr strings.Builder
	worker.Stderr = &stderr
	if err := worker.Start(); err != nil {
		t.Fatal(err)
	}
	done := make(chan struct{})
	ready := make(chan string, 1)
	go func() {
		lines := bufio.NewScanner(stdout)
		if lines.Scan() {
			ready <- lines.Text()
		}
		close(ready)
		for lines.Scan() {
		}
		_ = worker.Wait()
		close(done)
	}()
	t.Cleanup(func() {
		_ = worker.Process.Kill()
		<-done
	})
	select {
	case line := <-ready:
		if line != "ready" {
			t.Fatalf("the worker printed %q (stderr: %s)", line, stderr.String())
		}
	case <-time.After(30 * time.Second):
		t.Fatalf("the worker was not ready (stderr: %s)", stderr.String())
	}
}

// TestARemoteWorkerServesThePolicyOfARun: worker.ServeHTTP announces the policy worker twice
// (the second time with provides.policies, once the answer listed the worker capability
// policies), and the runtime leases each policy query to it: allow, deny and defer, a query that
// reaches its deadline, and a query whose run is cancelled, which the worker learns when the
// renewal of its lease is refused.
func TestARemoteWorkerServesThePolicyOfARun(t *testing.T) {
	server, tokens := policyRuntime(t)
	dir := t.TempDir()
	startRemotePolicies(t, server, tokens, dir)
	opts := policyHost()
	client, err := reins.ConnectHTTP(deadline(t), server.Endpoint, server.Tokens["host"], reins.HTTPOptions{
		Controllers: opts.Controllers, Tools: opts.Tools, Worker: "go-host", Logf: t.Logf,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	workers := map[string]reins.Worker{"go-guard": reins.RemoteWorker()}
	t.Run("review", func(t *testing.T) {
		playReview(t, client, reins.RunConfig{Workers: workers, Policy: reins.WorkerPolicy("go-guard", "review")}, dir)
	})
	t.Run("deadline", func(t *testing.T) {
		playDeadline(t, client, reins.RunConfig{Workers: workers, Policy: reins.WorkerPolicy("go-guard", "slow")}, dir)
	})
	t.Run("cancel", func(t *testing.T) {
		for _, name := range []string{"slow.log", "slow.ended"} {
			_ = os.Remove(filepath.Join(dir, name))
		}
		playCancel(t, client, reins.RunConfig{Workers: workers, Policy: reins.WorkerPolicy("go-guard", "slow")}, dir, fileExists(dir, "slow.log"))
	})
}

// TestConnectHTTPServesItsPoliciesAsItsRemoteWorker: a host over HTTP serves its policies through
// its own remote worker (HTTPOptions.Policies), and its runs name them with reins.WorkerPolicy.
func TestConnectHTTPServesItsPoliciesAsItsRemoteWorker(t *testing.T) {
	server, _ := policyRuntime(t)
	var asked []string
	queries := make(chan string, 16)
	ended := make(chan error, 4)
	opts := policyHost()
	client, err := reins.ConnectHTTP(deadline(t), server.Endpoint, server.Tokens["host"], reins.HTTPOptions{
		Controllers: opts.Controllers,
		Tools:       opts.Tools,
		Worker:      "go-host",
		Logf:        t.Logf,
		Policies: map[string]reins.Policy{
			"review": reins.PolicyFunc(func(_ context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
				queries <- query.Tool
				switch query.Tool {
				case "erase":
					return reins.PolicyDeny("erasing needs a person"), nil
				case "ask":
					return reins.PolicyDefer("a person decides", 0), nil
				}
				return reins.PolicyAllow("reviewed"), nil
			}),
			"slow": reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
				queries <- "slow:" + query.Tool
				<-ctx.Done()
				ended <- ctx.Err()
				return reins.PolicyDecision{}, ctx.Err()
			}),
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Close()
	// The answer to the announcements lists the worker capability policies; the host capability
	// worker_policies is in effect over HTTP.
	if hello := client.Hello(); !slices.Contains(hello.Capabilities, reins.CapPolicies) {
		t.Fatalf("the announcement's answer lists %v, without policies", hello.Capabilities)
	}
	if !client.HasCapability(reins.CapWorkerPolicies) {
		t.Fatal("worker_policies is not in effect over HTTP")
	}
	workers := map[string]reins.Worker{"go-host": reins.RemoteWorker()}
	t.Run("review", func(t *testing.T) {
		playReview(t, client, reins.RunConfig{Workers: workers, Policy: reins.WorkerPolicy("go-host", "review")}, "")
		for range 3 {
			asked = append(asked, <-queries)
		}
		if want := []string{"note", "erase", "ask"}; !reflect.DeepEqual(asked, want) {
			t.Fatalf("the policy saw %v, want %v", asked, want)
		}
	})
	t.Run("deadline", func(t *testing.T) {
		playDeadline(t, client, reins.RunConfig{Workers: workers, Policy: reins.WorkerPolicy("go-host", "slow")}, "")
		if got := <-queries; got != "slow:note" {
			t.Fatalf("the policy saw %q", got)
		}
		select {
		case err := <-ended:
			// Its own deadline, or the refused renewal of the lease the runtime stopped waiting for.
			if !errors.Is(err, context.DeadlineExceeded) && !errors.Is(err, context.Canceled) {
				t.Fatalf("the handler's context ended with %v", err)
			}
		case <-time.After(20 * time.Second):
			t.Fatal("the handler's context did not end")
		}
	})
	t.Run("cancel", func(t *testing.T) {
		asked := make(chan struct{})
		go func() {
			if got := <-queries; got == "slow:note" {
				close(asked)
			}
		}()
		playCancel(t, client, reins.RunConfig{Workers: workers, Policy: reins.WorkerPolicy("go-host", "slow")}, "", func() bool {
			select {
			case <-asked:
				return true
			default:
				return false
			}
		})
		select {
		case err := <-ended:
			if !errors.Is(err, context.Canceled) {
				t.Fatalf("the handler's context ended with %v, want a cancellation", err)
			}
		case <-time.After(20 * time.Second):
			t.Fatal("the handler's context did not end after the run was cancelled")
		}
	})
}
