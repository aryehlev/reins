package conformance

// The HTTP transport of the Go runner (conformance/README.md, "Transports"): the runtime serves
// its HTTP endpoint only; the scenario's host is a client of reins.ConnectHTTP that serves the
// host's controllers, tools and models as the remote worker "conformance-host"; other
// principals' steps go through clients of their own.

import (
	"bufio"
	"bytes"
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"sort"
	"strings"
	"sync"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/httpruntime"
)

// hostWorker is the remote worker name the runner's host announces.
const hostWorker = "conformance-host"

// principalNames are the endpoint's principals other than the host, by the scenario's name for
// them ("unknown" has no principal: its token is in no settings).
var principalNames = map[string]string{
	"restricted": "conformance-restricted",
	"limited":    "conformance-limited",
	"tenant":     "conformance-tenant",
	"unknown":    "",
}

func (r *runner) connectHTTP() (*reins.Client, error) {
	if r.server == nil {
		if err := r.startServer(); err != nil {
			return nil, err
		}
	}
	opts, err := r.host.options()
	if err != nil {
		return nil, err
	}
	// The remote worker lists the worker capability provide when the host has what the provide
	// that follows hello would send, and artifacts when a tool of the host puts artifacts
	// (conformance/README.md, "The HTTP transport").
	capabilities := opts.Capabilities
	if r.host.hasProvideItems() && !slices.Contains(capabilities, reins.CapProvide) {
		capabilities = append(capabilities, reins.CapProvide)
	}
	if r.host.hasPuts() && !slices.Contains(capabilities, reins.CapArtifacts) {
		capabilities = append(capabilities, reins.CapArtifacts)
	}
	ctx, cancel := context.WithTimeout(context.Background(), callTimeout)
	defer cancel()
	return reins.ConnectHTTP(ctx, r.server.Endpoint, r.server.Tokens["conformance-host"], reins.HTTPOptions{
		Capabilities: capabilities,
		Controllers:  opts.Controllers,
		Tools:        opts.Tools,
		Models:       opts.Models,
		// The remote worker serves the host's policies too: it announces them a second time once
		// the response lists the worker capability policies (protocol section 11.6, revision 1.4).
		Policies: opts.Policies,
		// It serves context builders and observers once the response lists the worker capability
		// provide, in the same second announcement.
		ContextBuilders: opts.ContextBuilders,
		Observers:       opts.Observers,
		Worker:          hostWorker,
	})
}

// httpSettings is the settings' http object, without the principals, for the scenario's member
// runtime. The runner sets no lease of its own (conformance/README.md, "Leases").
func httpSettings(spec map[string]any) map[string]any {
	settings := map[string]any{"heartbeat_ms": 1000}
	if lease, ok := spec["http_lease_ms"]; ok {
		settings["lease_ms"] = lease
	}
	return settings
}

// startServer starts the runtime with the runner's principals and the remote workers of the
// scenario.
func (r *runner) startServer() error {
	var remote []string
	for name := range r.remote {
		remote = append(remote, name)
	}
	sort.Strings(remote)
	principals := []httpruntime.Principal{
		{Name: "conformance-host", Host: true, Workers: []string{hostWorker}, ActForOthers: true, ProcessWorkers: true},
		{Name: "conformance-restricted", Workers: []string{"conformance-nobody"}},
		{Name: "conformance-limited", Host: true},
		{Name: "conformance-tenant", Host: true, Runs: "own"},
	}
	if len(remote) > 0 {
		principals = append(principals, httpruntime.Principal{Name: "conformance-workers", Workers: remote})
	}
	dir := filepath.Join(r.tmp, ".http")
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	server, err := httpruntime.Start(httpruntime.Options{
		Runtime:    r.runtime,
		Dir:        dir,
		Principals: principals,
		HTTP:       r.httpSettings,
		Args:       r.args,
	})
	if err != nil {
		return err
	}
	r.server = server
	for _, name := range remote {
		spec := r.remote[name].(map[string]any)
		worker, err := startRemoteWorker(name, spec, server, dir)
		if err != nil {
			return fmt.Errorf("the remote worker %s: %v", name, err)
		}
		r.workers = append(r.workers, worker)
	}
	return nil
}

// principalClient is the client of another principal of the endpoint.
func (r *runner) principalClient(principal string) (*reins.Client, error) {
	if !r.http {
		return nil, fmt.Errorf("the step names the principal %q, which exists only over HTTP", principal)
	}
	if client := r.principals[principal]; client != nil {
		return client, nil
	}
	name, known := principalNames[principal]
	if !known {
		return nil, fmt.Errorf("unknown principal %q", principal)
	}
	token := httpruntime.NewToken()
	if name != "" {
		token = r.server.Tokens[name]
	}
	ctx, cancel := callContext()
	defer cancel()
	client, err := reins.ConnectHTTP(ctx, r.server.Endpoint, token, reins.HTTPOptions{})
	if err != nil {
		return nil, err
	}
	r.principals[principal] = client
	return client, nil
}

// restartHTTP stops the runtime (kill: SIGKILL; close: SIGTERM, which must end it with status 0)
// and starts it again on the same address, store and arguments. The clients stay: they
// reconnect, and the host's remote worker announces itself again.
func (r *runner) restartHTTP(mode string) error {
	if r.server == nil {
		return errors.New("there is no runtime to restart")
	}
	if mode == "kill" {
		r.server.Kill()
	} else if err := r.server.Stop(); err != nil {
		return fmt.Errorf("stopping the runtime: %v", err)
	}
	return r.server.Restart()
}

func (r *runner) finishHTTP() error {
	var first error
	for name, sub := range r.background {
		sub.close()
		delete(r.background, name)
	}
	for _, client := range r.principals {
		_ = client.Close()
	}
	for _, worker := range r.workers {
		worker.stop()
	}
	if r.client != nil {
		if err := r.client.Close(); err != nil {
			first = fmt.Errorf("closing the client: %v", err)
		}
		r.client = nil
	}
	if r.server != nil {
		if err := r.server.Stop(); err != nil && first == nil {
			first = fmt.Errorf("stopping the runtime: %v", err)
		}
	}
	return first
}

// collector holds the events of a background subscription.
type collector struct {
	sub       *reins.Subscription
	mu        sync.Mutex
	durable   []any
	ephemeral []any
	ended     bool
	err       error
	done      chan struct{}
	changed   chan struct{}
}

func (r *runner) subscribeBackground(run, name string, step map[string]any) (outcome, error) {
	if _, taken := r.background[name]; taken {
		return outcome{}, fmt.Errorf("a background subscription %q is open already", name)
	}
	ctx, cancel := callContext()
	defer cancel()
	after, _ := asInt(step["after"])
	sub, err := r.client.Subscribe(ctx, run, after)
	if err != nil {
		return result(nil, err)
	}
	c := &collector{sub: sub, done: make(chan struct{}), changed: make(chan struct{}, 1)}
	go c.run()
	r.background[name] = c
	return outcome{value: map[string]any{}}, nil
}

func (c *collector) run() {
	defer close(c.done)
	for event := range c.sub.Events() {
		raw, err := decodeJSON(event.Raw)
		c.mu.Lock()
		if err != nil {
			c.err = err
		} else if event.Ephemeral {
			c.ephemeral = append(c.ephemeral, raw)
		} else {
			c.durable = append(c.durable, raw)
		}
		c.mu.Unlock()
		c.signal()
	}
	c.mu.Lock()
	c.ended = c.sub.Ended()
	if !c.ended && c.err == nil {
		c.err = c.sub.Err()
	}
	c.mu.Unlock()
	c.signal()
}

func (c *collector) signal() {
	select {
	case c.changed <- struct{}{}:
	default:
	}
}

func (c *collector) close() {
	_ = c.sub.Close()
	<-c.done
}

func (r *runner) collect(step map[string]any) (outcome, error) {
	name := stringOf(step, "subscription")
	c := r.background[name]
	if c == nil {
		return outcome{}, fmt.Errorf("no background subscription %q", name)
	}
	count := int64(-1)
	if value, ok := step["count"]; ok {
		count, _ = asInt(value)
	}
	timer := time.NewTimer(timeoutOf(step))
	defer timer.Stop()
	for {
		c.mu.Lock()
		durable := len(c.durable)
		finished := c.ended || c.err != nil
		c.mu.Unlock()
		select {
		case <-c.done:
			finished = true
		default:
		}
		if finished || (count >= 0 && int64(durable) >= count) {
			break
		}
		select {
		case <-c.changed:
		case <-c.done:
		case <-timer.C:
			return outcome{}, fmt.Errorf("the subscription %s delivered %d durable events and no end within %s", name, durable, timeoutOf(step))
		}
	}
	ended := false
	select {
	case <-c.done:
		c.mu.Lock()
		ended = c.ended
		failure := c.err
		c.mu.Unlock()
		if !ended && failure != nil {
			if protocol, ok := protocolErrorOf(failure); ok {
				return outcome{failure: protocol}, nil
			}
			return outcome{}, fmt.Errorf("the subscription %s closed without an end: %v", name, failure)
		}
	default:
		c.close()
	}
	delete(r.background, name)
	c.mu.Lock()
	defer c.mu.Unlock()
	return outcome{value: map[string]any{"events": append([]any{}, c.durable...), "ephemeral": append([]any{}, c.ephemeral...), "ended": ended}}, nil
}

// remoteWorker is a remote worker process of a scenario.
type remoteWorker struct {
	cmd    *exec.Cmd
	stderr *bytes.Buffer
	exited chan struct{}
}

func startRemoteWorker(name string, spec map[string]any, server *httpruntime.Server, dir string) (*remoteWorker, error) {
	var command []string
	for _, item := range spec["command"].([]any) {
		command = append(command, item.(string))
	}
	tokenFile := filepath.Join(dir, "worker-"+name+".token")
	if err := os.WriteFile(tokenFile, []byte(server.Tokens["conformance-workers"]+"\n"), 0o600); err != nil {
		return nil, err
	}
	cmd := exec.Command(command[0], command[1:]...)
	cmd.Env = append(os.Environ(), "REINS_URL="+server.Endpoint, "REINS_TOKEN_FILE="+tokenFile, "REINS_WORKER="+name)
	env, _ := spec["env"].(map[string]any)
	for key, value := range env {
		cmd.Env = append(cmd.Env, key+"="+fmt.Sprint(value))
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, err
	}
	worker := &remoteWorker{cmd: cmd, stderr: &bytes.Buffer{}, exited: make(chan struct{})}
	cmd.Stderr = &lockedWriter{buffer: worker.stderr}
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	ready := make(chan error, 1)
	go func() {
		lines := bufio.NewScanner(stdout)
		announced := false
		for lines.Scan() {
			if !announced && strings.TrimSpace(lines.Text()) == "ready" {
				announced = true
				ready <- nil
			}
		}
		if !announced {
			ready <- errors.New("it ended its output without printing ready")
		}
	}()
	go func() {
		_ = cmd.Wait()
		close(worker.exited)
	}()
	select {
	case err := <-ready:
		if err != nil {
			worker.stop()
			return nil, fmt.Errorf("%v\n%s", err, worker.stderr.String())
		}
	case <-time.After(30 * time.Second):
		worker.stop()
		return nil, fmt.Errorf("it did not print ready within 30s\n%s", worker.stderr.String())
	}
	return worker, nil
}

// stop kills the worker by its process ID.
func (w *remoteWorker) stop() {
	_ = w.cmd.Process.Kill()
	<-w.exited
}
