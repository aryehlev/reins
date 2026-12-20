package reins

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"regexp"
	"slices"
	"time"

	"github.com/aryehlev/reins/bindings/go/internal/schema"
	"github.com/aryehlev/reins/bindings/go/internal/workerlink"
)

// The worker role of the connection, which package worker uses through internal/workerlink:
// a process the runtime starts from config.workers answers hello, decide and invoke on its
// pipes (protocol sections 7 and 13).
func init() {
	workerlink.Serve = serveWorker
	workerlink.HandlersRunning = handlersRunning
}

// capabilityName is the pattern of common.schema.json#/$defs/CapabilityName.
var capabilityName = regexp.MustCompile(`^[a-z][a-z0-9_]{0,63}$`)

// workerSide is what a client in the worker role answers hello with.
type workerSide struct {
	info         PeerInfo
	capabilities []string
}

// workerHelloReply is the answer to a worker's hello (WorkerHelloReply).
type workerHelloReply struct {
	V      int               `json:"v"`
	ID     string            `json:"id"`
	Result workerHelloResult `json:"result"`
}

type workerHelloResult struct {
	Protocol     int            `json:"protocol"`
	Worker       PeerInfo       `json:"worker"`
	Capabilities []string       `json:"capabilities"`
	Provides     map[string]any `json:"provides"`
}

// workerHello answers the runtime's hello (section 7.1): invalid_message for a message that is
// not a hello, unsupported_version when version 1 is outside the offered range, otherwise the
// worker, its capabilities and what it provides. A worker that serves policies lists the worker
// capability policies and its policies only when the runtime's hello offered the capability
// (sections 7.2 and 13, revision 1.4); otherwise it does not provide them on this connection and
// a policy query is answered unsupported_capability. Every hello is answered that way.
func (c *Client) workerHello(message map[string]any, id string) {
	if err := c.validator.Validate(schema.Def("adapter.schema.json", "WorkerHelloRequest"), message); err != nil {
		c.sendError(id, invalid(err))
		return
	}
	offered, _ := message["protocol"].(map[string]any)
	low, lowOK := offered["min"].(json.Number)
	high, highOK := offered["max"].(json.Number)
	lowest, lowErr := low.Int64()
	highest, highErr := high.Int64()
	if !lowOK || !highOK || lowErr != nil || highErr != nil || lowest > ProtocolVersion || highest < ProtocolVersion {
		c.sendError(id, &Error{
			Code:    CodeUnsupportedVersion,
			Message: fmt.Sprintf("this worker speaks protocol %d, not %v to %v", ProtocolVersion, offered["min"], offered["max"]),
			Data: map[string]any{
				"received":  offered,
				"supported": map[string]int{"min": ProtocolVersion, "max": ProtocolVersion},
			},
		})
		return
	}
	capabilities := append([]string{}, c.worker.capabilities...)
	listed := false
	if len(c.policies) > 0 {
		runtime, _ := message["capabilities"].([]any)
		listed = slices.Contains(runtime, any(CapPolicies))
	}
	if listed {
		capabilities = append(capabilities, CapPolicies)
	}
	reply := workerHelloReply{V: ProtocolVersion, ID: id, Result: workerHelloResult{
		Protocol:     ProtocolVersion,
		Worker:       c.worker.info,
		Capabilities: capabilities,
		Provides:     c.provides(listed),
	}}
	line, err := encodeLine(reply)
	if err == nil {
		err = c.validator.ValidateJSON(schema.Def("adapter.schema.json", "WorkerHelloReply"), line)
	}
	if err != nil {
		// What this worker serves cannot be described (a bug of the binding): the runtime
		// gets an internal error rather than a hello it would refuse.
		c.logf("reins: the answer to hello does not validate: %v", err)
		c.sendError(id, &Error{Code: CodeInternal, Message: "the worker cannot describe what it serves: " + err.Error()})
		return
	}
	c.policiesListed.Store(listed)
	c.out.push(line)
}

// serveWorker serves handlers (an Options) in the worker role on r and w until r ends, the
// connection fails or ctx is done. Then the handlers' contexts are cancelled and they get
// cfg.Grace to return.
func serveWorker(ctx context.Context, r io.Reader, w io.Writer, handlers any, cfg workerlink.Config) error {
	opts, ok := handlers.(Options)
	if !ok {
		return fmt.Errorf("reins: a worker serves an Options, not %T", handlers)
	}
	capabilities := cfg.Capabilities
	if capabilities == nil {
		capabilities = servedCapabilities(opts.Controllers)
	}
	for _, name := range capabilities {
		if !capabilityName.MatchString(name) {
			return fmt.Errorf("reins: %q is not a capability name", name)
		}
	}
	// The worker capability policies is listed by workerHello, and only when the runtime offers
	// it and the worker serves policies.
	capabilities = slices.DeleteFunc(slices.Clone(capabilities), func(name string) bool { return name == CapPolicies })
	if cfg.Name == "" || cfg.Version == "" {
		return errors.New("reins: a worker needs a name and a version")
	}
	if cfg.Grace <= 0 {
		return errors.New("reins: a worker's grace period must be positive")
	}
	opts.Logf = cfg.Logf
	worker := &workerSide{info: PeerInfo{Name: cfg.Name, Version: cfg.Version}, capabilities: capabilities}
	client, err := newClientAs(r, w, opts, nil, worker, true)
	if err != nil {
		return err
	}
	select {
	case <-client.done:
	case <-ctx.Done():
		// A fault or the end of the input that came first stays what ended the connection.
		client.fail(fmt.Errorf("%w: %w: %w", ErrClosed, errWorkerStopped, ctx.Err()))
	}
	// The contexts of the handlers are cancelled (fail cancels the connection's context); they
	// get the grace period.
	stopped := make(chan struct{})
	go func() {
		client.handlers.Wait()
		close(stopped)
	}()
	deadline := time.Now().Add(cfg.Grace)
	waitUntil(client.out.done, deadline)
	if !waitUntil(stopped, deadline) {
		return workerlink.ErrHandlersRunning
	}
	if cause := client.Err(); !errors.Is(cause, errPeerEnded) && !errors.Is(cause, errWorkerStopped) {
		return cause
	}
	return nil
}

// errWorkerStopped is why a worker's connection ended when the context of Serve ended.
var errWorkerStopped = errors.New("the worker was stopped")

// handlersRunning reports whether a handler of the client, or of the remote worker it serves
// (ConnectHTTP), has not returned.
func handlersRunning(client any) bool {
	c, ok := client.(*Client)
	if !ok || c == nil {
		return false
	}
	if c.running.Load() > 0 {
		return true
	}
	if c.http != nil && c.http.lease != nil && c.http.lease.served != nil {
		return c.http.lease.served.running.Load() > 0
	}
	return false
}
