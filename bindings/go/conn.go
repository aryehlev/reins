package reins

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"regexp"
	"runtime/debug"
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
	"github.com/aryehlev/reins/bindings/go/internal/schema"
)

// Version is the version of this binding, sent in hello as host.version unless Options.Host
// says otherwise.
const Version = "0.1.0"

// ProtocolVersion is the protocol major version the binding speaks.
const ProtocolVersion = 1

// Options configure a connection to a runtime.
type Options struct {
	// Runtime is the path of the reins-runtime executable. Empty means the environment variable
	// REINS_RUNTIME, then "reins-runtime" in PATH (see FindRuntime). Attach ignores it.
	Runtime string
	// Args are the runtime's arguments, for example "--store", "sqlite:/path/runs.db" or
	// "--settings", "/path/settings.json" (see docs/reference/runtime.md).
	Args []string
	// Env is the runtime's environment, in the form of os.Environ. Nil means the environment of
	// this process. Credentials of model providers belong here (or in the inherited
	// environment), never in a run configuration.
	Env []string
	// Dir is the runtime's working directory. Empty means the current directory.
	Dir string
	// Stderr receives the runtime's diagnostics. Nil discards them; the last few kilobytes are
	// kept either way and reported when the runtime exits unexpectedly.
	Stderr io.Writer
	// ShutdownTimeout bounds Close: how long it waits for the runtime to exit before it kills
	// it, and then for the handlers of served requests to return. Zero means 10 seconds. With
	// Attach it is how long Close waits for the peer to close its output before it closes the
	// reader and the writer itself (when they are io.Closers); zero then means 1 second.
	ShutdownTimeout time.Duration

	// Host names this program in hello. Empty means {"reins-go", Version}.
	Host PeerInfo
	// Capabilities are the protocol capabilities offered in hello. The negotiated set
	// (Client.Capabilities) governs every controller this host serves that does not declare its
	// own (revision 1.4: a controller that declares its capabilities to a runtime that lists
	// provide is governed by its own set, Client.ControllerCapabilities), and every controller
	// on a runtime without provide. Nil means AllCapabilities narrowed to what
	// every served controller that declares its capabilities (CapabilityDeclarer, which Script
	// controllers implement) handles, so that the runtime refuses what such a controller would
	// drop: a host serving only scripts offers ScriptCapabilities, and a signal to one of its
	// runs fails with unsupported_capability, as with the Rust script controller. With nil the
	// host also offers the host capability CapWorkerPolicies, so that its runs may name a
	// WorkerPolicy (host capabilities never govern a run, and Capabilities leaves them out). A
	// set given here is offered as it is: add CapWorkerPolicies (or CapRemoteWorkers) to it when
	// the runs need it.
	Capabilities []string

	// Controllers this host serves, by name; runs select one with Hosted(name).
	Controllers map[string]Controller
	// Tools this host serves; runs list them by name in RunConfig.Tools.
	Tools []Tool
	// Models this host serves, by provider name; runs bind a role to one with
	// ModelBinding{Provider: name}.
	Models map[string]Model
	// Policies this host serves, by name; runs refer to one with HostPolicy(name). A worker
	// (package worker, or ConnectHTTP's remote worker) serves them when the runtime negotiates the
	// worker capability policies; runs then refer to one with WorkerPolicy(worker, name).
	Policies map[string]Policy
	// ContextBuilders this host serves, by name, as the adapter capability context:<name>
	// (section 7.9, revision 1.4); runs name one in RunConfig.Context.Builder. hello never lists
	// them: the runtime learns of them from Provide (host capability provide).
	ContextBuilders map[string]ContextBuilder
	// Observers this host serves, by name, as the adapter capability observer:<name> (section
	// 7.9, revision 1.4). hello never lists them: the runtime learns of them from Provide.
	Observers map[string]Observer

	// Logf receives the binding's diagnostics: late and unknown replies, messages that did not
	// validate, handler panics. Nil discards them.
	Logf func(format string, args ...any)
	// Trace, when set, is called with every line sent ("send") and received ("recv"), without
	// the line feed. It is called from the connection's goroutines and must not block.
	Trace func(direction string, line []byte)
}

// HelloResult is the runtime's answer to hello.
type HelloResult struct {
	// Protocol is the version chosen from the offered range.
	Protocol int `json:"protocol"`
	// Runtime names the runtime implementation.
	Runtime PeerInfo `json:"runtime"`
	// Capabilities are the runtime's protocol capabilities.
	Capabilities []string `json:"capabilities"`
}

// Client is a connection to a runtime: the host side of contract 1 (protocol section 8). Every
// method is safe for concurrent use. Operations are independent requests; none blocks another.
//
// Every method that takes a context returns when the context is done, with the context's
// error: the binding stops waiting, but a request that was sent is not withdrawn, and a run is
// never cancelled because a context was. Only Cancel cancels a run.
type Client struct {
	opts      Options
	validator *schema.Validator
	proc      *process
	reader    io.Reader
	writer    io.Writer
	out       *outbox

	mu      sync.Mutex
	next    uint64
	calls   map[string]*pending
	subs    map[string]*Subscription
	inbound map[string]*inbound
	err     error
	done    chan struct{}

	hello      HelloResult
	negotiated []string
	// hostNegotiated are the host capabilities the hello negotiated (section 3.3).
	hostNegotiated []string

	// updates holds a token while what the client serves changes (lockUpdates).
	updates chan struct{}
	// handlersMu guards the handlers, toolOrder and declared: Update changes them while the read
	// loop looks handlers up.
	handlersMu      sync.RWMutex
	controllers     map[string]Controller
	tools           map[string]Tool
	toolOrder       []string // the tools' names, in the order they were added
	models          map[string]Model
	policies        map[string]Policy
	contextBuilders map[string]ContextBuilder
	observers       map[string]Observer
	// declared are the capabilities each controller declared to the runtime (section 3.2,
	// revision 1.4): with provide on a host connection, in a worker's hello result, or in a
	// remote worker's announcement, once the runtime took them.
	declared map[string][]string

	ctx        context.Context
	cancel     context.CancelFunc
	handlers   sync.WaitGroup
	readerDone chan struct{}
	closeOnce  sync.Once
	closeErr   error

	// http is set for a client of an HTTP endpoint (ConnectHTTP).
	http *httpConn
	// worker is set for the worker role (package worker): the client answers hello, decide
	// and invoke, and asks for nothing.
	worker *workerSide
	// running counts the handlers of served requests that have not returned.
	running atomic.Int64
	// gated is set for a worker, on a pipe (package worker) or leased over HTTP (ConnectHTTP):
	// it serves its policies only once the runtime negotiated the worker capability policies
	// (sections 7.2 and 11.6, revision 1.4), and policiesListed says whether it did. A host
	// serves its policies whenever it has some.
	gated          bool
	policiesListed atomic.Bool
	// provideListed and artifactsListed say whether a worker (gated) negotiated the worker
	// capabilities provide and artifacts (section 3.3, revision 1.4): it serves its context
	// builders and observers only with provide, and creates and reads artifacts only with
	// artifacts.
	provideListed   atomic.Bool
	artifactsListed atomic.Bool
	// leaser is set on the served half of a remote worker (ConnectHTTP): the artifacts of its
	// requests go through the lease steps (section 11.6).
	leaser *leaser
}

// pending is a request this host sent that awaits its reply.
type pending struct {
	op        string
	reply     chan replyOutcome
	abandoned bool
	sub       *Subscription
}

type replyOutcome struct {
	result json.RawMessage
	err    error
}

// inbound is a decide or invoke request the runtime sent to this host.
type inbound struct {
	id       string
	cancel   context.CancelFunc
	mu       sync.Mutex
	finished bool
}

// Attach speaks the protocol over r (what the runtime writes) and w (what it reads) and sends
// hello. Use it for a runtime that was started some other way; Close closes w when it is an
// io.Closer. Connect starts a runtime process and attaches to it.
func Attach(ctx context.Context, r io.Reader, w io.Writer, opts Options) (*Client, error) {
	return attach(ctx, r, w, opts, nil)
}

func attach(ctx context.Context, r io.Reader, w io.Writer, opts Options, proc *process) (*Client, error) {
	client, err := newClient(r, w, opts, proc)
	if err != nil {
		if proc != nil {
			proc.kill()
		}
		return nil, err
	}
	if err := client.handshake(ctx); err != nil {
		if proc != nil {
			// A runtime that failed on its own (bad arguments, a store it cannot open) exits
			// at once; give it a moment so that the error says how it ended.
			select {
			case <-client.done:
				select {
				case <-proc.exited:
				case <-time.After(2 * time.Second):
				}
			default:
			}
			select {
			case <-proc.exited:
				err = proc.describe(err)
			default:
			}
		}
		client.terminate(err, true)
		return nil, err
	}
	return client, nil
}

func newClient(r io.Reader, w io.Writer, opts Options, proc *process) (*Client, error) {
	return newClientAs(r, w, opts, proc, nil, false)
}

// newClientAs is newClient in the worker role when worker is set. A gated client serves its
// policies only while policiesListed is set (Client.gated).
func newClientAs(r io.Reader, w io.Writer, opts Options, proc *process, worker *workerSide, gated bool) (*Client, error) {
	c := &Client{
		worker:      worker,
		gated:       gated,
		opts:        opts,
		validator:   schema.Default(),
		proc:        proc,
		reader:      r,
		writer:      w,
		calls:       map[string]*pending{},
		subs:        map[string]*Subscription{},
		inbound:     map[string]*inbound{},
		done:        make(chan struct{}),
		readerDone:  make(chan struct{}),
		updates:     make(chan struct{}, 1),
		controllers: map[string]Controller{},
		tools:       map[string]Tool{},
		models:      map[string]Model{},
		policies:    map[string]Policy{},

		contextBuilders: map[string]ContextBuilder{},
		observers:       map[string]Observer{},
		declared:        map[string][]string{},
	}
	for name, controller := range opts.Controllers {
		if controller == nil {
			return nil, fmt.Errorf("reins: the controller %q is nil", name)
		}
		c.controllers[name] = controller
	}
	for _, tool := range opts.Tools {
		if tool == nil {
			return nil, errors.New("reins: a tool is nil")
		}
		name := tool.Spec().Name
		if _, twice := c.tools[name]; twice {
			return nil, fmt.Errorf("reins: the tool %q is listed twice", name)
		}
		c.tools[name] = tool
		c.toolOrder = append(c.toolOrder, name)
	}
	for name, model := range opts.Models {
		if model == nil {
			return nil, fmt.Errorf("reins: the model %q is nil", name)
		}
		c.models[name] = model
	}
	for name, policy := range opts.Policies {
		if policy == nil {
			return nil, fmt.Errorf("reins: the policy %q is nil", name)
		}
		c.policies[name] = policy
	}
	for name, builder := range opts.ContextBuilders {
		if builder == nil {
			return nil, fmt.Errorf("reins: the context builder %q is nil", name)
		}
		c.contextBuilders[name] = builder
	}
	for name, observer := range opts.Observers {
		if observer == nil {
			return nil, fmt.Errorf("reins: the observer %q is nil", name)
		}
		c.observers[name] = observer
	}
	c.ctx, c.cancel = context.WithCancel(context.Background())
	c.out = newOutbox()
	go c.out.run(w, opts.Trace, func(err error) {
		c.fail(c.describeEnd(fmt.Errorf("%w: writing to the runtime failed: %w", ErrClosed, err)))
	})
	go c.readLoop()
	if proc != nil {
		go proc.wait(c.readerDone)
	}
	return c, nil
}

func (c *Client) logf(format string, args ...any) {
	if c.opts.Logf != nil {
		c.opts.Logf(format, args...)
	}
}

// handshake sends hello and records the negotiated capability set. When the runtime listed the
// host capability provide, it goes on with the provide that hello cannot carry (sections 3.2 and
// 8.15, revision 1.4): the capabilities of the controllers that declare theirs, the features of
// the models that declare theirs, and the context builders and observers. It is not sent when
// there is none of these; a provide that fails fails the handshake.
func (c *Client) handshake(ctx context.Context) error {
	host := c.opts.Host
	if host.Name == "" {
		host.Name = "reins-go"
	}
	if host.Version == "" {
		host.Version = Version
	}
	offered := c.opts.Capabilities
	if offered == nil {
		offered = append(servedCapabilities(c.opts.Controllers), CapWorkerPolicies, CapProvide, CapArtifacts)
	}
	params := map[string]any{
		"protocol":     map[string]int{"min": ProtocolVersion, "max": ProtocolVersion},
		"host":         host,
		"capabilities": offered,
	}
	if provides := c.provides(true, false); len(provides) > 0 {
		params["provides"] = provides
	}
	var result HelloResult
	if err := c.do(ctx, "hello", params, &result, nil); err != nil {
		return err
	}
	if result.Protocol != ProtocolVersion {
		// The runtime chose a version outside the range this host offered (section 3.2):
		// nothing it sends can be read as version 1, so the connection is not used.
		return &Error{
			Code: CodeUnsupportedVersion,
			Message: fmt.Sprintf("the runtime chose protocol version %d, outside the offered range %d..%d",
				result.Protocol, ProtocolVersion, ProtocolVersion),
			Data: map[string]any{
				"received":  result.Protocol,
				"supported": map[string]int{"min": ProtocolVersion, "max": ProtocolVersion},
			},
		}
	}
	c.mu.Lock()
	c.hello = result
	c.negotiated = negotiate(offered, result.Capabilities)
	c.hostNegotiated = nil
	for _, name := range offered {
		if hostCapability(name) && slices.Contains(result.Capabilities, name) && !slices.Contains(c.hostNegotiated, name) {
			c.hostNegotiated = append(c.hostNegotiated, name)
		}
	}
	provide := slices.Contains(c.hostNegotiated, CapProvide)
	c.mu.Unlock()
	if !provide {
		return nil
	}
	c.handlersMu.RLock()
	provision := servedProvision(c.controllers, c.models, c.contextBuilders, c.observers)
	c.handlersMu.RUnlock()
	if provision.Empty() {
		return nil
	}
	if _, err := c.Provide(ctx, provision, Withdrawal{}); err != nil {
		return fmt.Errorf("reins: the provide that follows hello failed: %w", err)
	}
	return nil
}

// provides is what this client serves, as hello (section 8.1), a worker's hello (section 7)
// and a remote worker's announcement (section 11.6) list it: the controllers, tools, models and,
// with policies, the policies that are served, each list only when it is not empty. A worker
// lists its policies only once the runtime negotiated the worker capability policies. With
// provide (a worker that negotiated the worker capability provide, revision 1.4), the
// controllers that declare their capabilities carry them, the models that declare chat features
// carry them, and the context builders and observers are listed too, each list even when it is
// empty: an announcement that lists them replaces those in effect (section 11.6).
func (c *Client) provides(policies, provide bool) map[string]any {
	c.handlersMu.RLock()
	defer c.handlersMu.RUnlock()
	provides := map[string]any{}
	if provide {
		provision := servedProvision(c.controllers, c.models, c.contextBuilders, c.observers)
		declaring := map[string]ProvidedController{}
		for _, item := range provision.Controllers {
			declaring[item.Name] = item
		}
		featured := map[string]ProvidedModel{}
		for _, item := range provision.Models {
			featured[item.Name] = item
		}
		if items := namedItems(c.controllers); len(items) > 0 {
			controllers := make([]ProvidedController, 0, len(items))
			for _, item := range items {
				if declared, ok := declaring[item.Name]; ok {
					controllers = append(controllers, declared)
				} else {
					controllers = append(controllers, ProvidedController{Name: item.Name, Description: item.Description})
				}
			}
			provides["controllers"] = controllers
		}
		if items := namedItems(c.models); len(items) > 0 {
			models := make([]ProvidedModel, 0, len(items))
			for _, item := range items {
				if model, ok := featured[item.Name]; ok {
					models = append(models, model)
				} else {
					models = append(models, ProvidedModel{Name: item.Name, Description: item.Description})
				}
			}
			provides["models"] = models
		}
		provides["context_builders"] = namedItems(c.contextBuilders)
		provides["observers"] = namedItems(c.observers)
	} else {
		if items := namedItems(c.controllers); len(items) > 0 {
			provides["controllers"] = items
		}
		if items := namedItems(c.models); len(items) > 0 {
			provides["models"] = items
		}
	}
	if len(c.toolOrder) > 0 {
		specs := make([]ToolSpec, 0, len(c.toolOrder))
		for _, name := range c.toolOrder {
			specs = append(specs, c.tools[name].Spec().normalized())
		}
		provides["tools"] = specs
	}
	if items := namedItems(c.policies); policies && len(items) > 0 {
		provides["policies"] = items
	}
	return provides
}

// servedCapabilities is AllCapabilities narrowed to what every controller that declares its
// capabilities handles.
func servedCapabilities(controllers map[string]Controller) []string {
	offered := append([]string(nil), AllCapabilities...)
	for _, controller := range controllers {
		declarer, ok := controller.(CapabilityDeclarer)
		if !ok {
			continue
		}
		handled := map[string]bool{}
		for _, name := range declarer.Capabilities() {
			handled[name] = true
		}
		kept := offered[:0]
		for _, name := range offered {
			if handled[name] {
				kept = append(kept, name)
			}
		}
		offered = kept
	}
	return offered
}

func namedItems[T any](items map[string]T) []NamedItem {
	names := make([]string, 0, len(items))
	for name := range items {
		names = append(names, name)
	}
	sort.Strings(names)
	list := make([]NamedItem, 0, len(names))
	for _, name := range names {
		item := NamedItem{Name: name}
		if describer, ok := any(items[name]).(Describer); ok {
			item.Description = describer.Description()
		}
		list = append(list, item)
	}
	return list
}

// negotiate is base ∪ (offered ∩ answered) (section 3.2), in the order of AllCapabilities and
// then of offered, without the host capabilities: they never govern a run (section 3.3).
func negotiate(offered, answered []string) []string {
	set := map[string]bool{}
	for _, name := range BaseCapabilities {
		set[name] = true
	}
	theirs := map[string]bool{}
	for _, name := range answered {
		theirs[name] = true
	}
	for _, name := range offered {
		if theirs[name] && !hostCapability(name) {
			set[name] = true
		}
	}
	var list []string
	seen := map[string]bool{}
	for _, name := range append(append([]string{}, AllCapabilities...), offered...) {
		if set[name] && !seen[name] {
			seen[name] = true
			list = append(list, name)
		}
	}
	return list
}

// Hello is the runtime's answer to hello.
func (c *Client) Hello() HelloResult {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.hello
}

// Capabilities is the negotiated capability set of the connection: what the controllers this
// host serves may use.
func (c *Client) Capabilities() []string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return append([]string(nil), c.negotiated...)
}

// HasCapability reports whether the capability was negotiated: one of Capabilities, or a host
// capability (CapRemoteWorkers, CapWorkerPolicies) that the hello negotiated. Over HTTP every
// host capability is in effect (section 11.4).
func (c *Client) HasCapability(name string) bool {
	if hostCapability(name) {
		if c.http != nil {
			return true
		}
		c.mu.Lock()
		defer c.mu.Unlock()
		return slices.Contains(c.hostNegotiated, name)
	}
	for _, capability := range c.Capabilities() {
		if capability == name {
			return true
		}
	}
	return false
}

// Done is closed when the connection has ended.
func (c *Client) Done() <-chan struct{} { return c.done }

// Err is why the connection ended (it wraps ErrClosed), or nil while it is open.
func (c *Client) Err() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.err
}

// Close ends the connection: it cancels the contexts of the handlers of served requests,
// closes the runtime's input, which makes the runtime shut down (runs stay in its store), and
// waits for the runtime to exit, killing it after Options.ShutdownTimeout, and then for the
// handlers to return, at most for that timeout again: a handler that ignores its context is
// left running (its reply is never sent). Operations in flight fail at once with ErrClosed.
// Close returns an error when the runtime did not exit cleanly. It is safe to call from
// several goroutines; every call returns the same error.
//
// For a client of an HTTP endpoint (ConnectHTTP), Close cancels the requests in flight, closes
// the event streams, stops leasing, and cancels the handlers of leased requests (their leases
// expire unanswered); the runtime keeps running.
func (c *Client) Close() error {
	c.closeOnce.Do(func() {
		cause := fmt.Errorf("%w: Close was called", ErrClosed)
		if c.http != nil {
			c.fail(cause)
			c.closeErr = c.http.shutdown()
			return
		}
		c.closeErr = c.terminate(cause, false)
	})
	return c.closeErr
}

// Kill ends the connection by killing the runtime process at once, as a crash would. Runs it
// executed stay in its store, as far as it wrote them, for another runtime to recover. Without
// a process (Attach) Kill is Close.
func (c *Client) Kill() error {
	if c.proc == nil {
		return c.Close()
	}
	c.closeOnce.Do(func() {
		c.closeErr = c.terminate(fmt.Errorf("%w: Kill was called", ErrClosed), true)
		if errors.Is(c.closeErr, errKilled) {
			c.closeErr = nil
		}
	})
	return c.closeErr
}

var errKilled = errors.New("reins: the runtime was killed")

// terminate fails the connection with cause and shuts the runtime down. It is bounded: a
// runtime that does not exit is killed, a peer of Attach that does not close its output has
// its reader and writer closed, and handlers of served requests that ignore their cancelled
// context are left to finish on their own (their replies are never sent). With kill, a peer of
// Attach (a handshake that failed) is not waited for: its reader and writer are closed at once,
// as a runtime process would be killed.
func (c *Client) terminate(cause error, kill bool) error {
	c.fail(cause)
	timeout := c.opts.ShutdownTimeout
	if c.proc == nil {
		if timeout <= 0 {
			timeout = time.Second
		}
		deadline := time.Now().Add(timeout)
		if kill {
			deadline = time.Now()
		}
		if !waitUntil(c.readerDone, deadline) {
			if closer, ok := c.reader.(io.Closer); ok {
				_ = closer.Close()
			}
		}
		if !waitUntil(c.out.done, deadline) {
			if closer, ok := c.writer.(io.Closer); ok {
				_ = closer.Close()
			}
		}
		c.waitHandlers(time.Until(deadline))
		return nil
	}
	if kill {
		c.proc.kill()
	}
	if timeout <= 0 {
		timeout = 10 * time.Second
	}
	timer := time.NewTimer(timeout)
	defer timer.Stop()
	select {
	case <-c.proc.exited:
	case <-timer.C:
		c.proc.kill()
		<-c.proc.exited
		c.waitHandlers(time.Second)
		return fmt.Errorf("reins: the runtime did not exit within %s of the end of its input and was killed", timeout)
	}
	c.waitHandlers(timeout)
	if kill {
		return errKilled
	}
	if err := c.proc.exitErr; err != nil {
		return fmt.Errorf("reins: the runtime exited with %v%s", err, c.proc.stderrNote())
	}
	return nil
}

// waitUntil reports whether done was closed before the deadline.
func waitUntil(done <-chan struct{}, deadline time.Time) bool {
	select {
	case <-done:
		return true
	default:
	}
	timer := time.NewTimer(time.Until(deadline))
	defer timer.Stop()
	select {
	case <-done:
		return true
	case <-timer.C:
		return false
	}
}

// waitHandlers waits, at most for limit (and at least briefly), for the handlers of served
// requests to return after their contexts were cancelled. A handler that ignores its context
// keeps running after Close; it is logged.
func (c *Client) waitHandlers(limit time.Duration) {
	if limit < 100*time.Millisecond {
		limit = 100 * time.Millisecond
	}
	done := make(chan struct{})
	go func() {
		c.handlers.Wait()
		close(done)
	}()
	if !waitUntil(done, time.Now().Add(limit)) {
		c.logf("reins: a served handler did not return within %s of the end of the connection; it keeps running, and its reply is not sent", limit)
	}
}

// fail ends the connection. The first cause wins.
func (c *Client) fail(cause error) {
	if !errors.Is(cause, ErrClosed) {
		cause = fmt.Errorf("%w: %w", ErrClosed, cause)
	}
	c.mu.Lock()
	if c.err != nil {
		c.mu.Unlock()
		return
	}
	c.err = cause
	close(c.done)
	subs := c.subs
	c.subs = map[string]*Subscription{}
	c.mu.Unlock()
	c.cancel()
	for _, sub := range subs {
		sub.finish(cause, false)
	}
	if c.out != nil {
		c.out.close()
	}
}

// closedErr is the error of an operation on an ended connection.
func (c *Client) closedErr() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.err != nil {
		return c.err
	}
	return ErrClosed
}

// Outbound messages, with members in the order of the specification.
type requestMessage struct {
	V      int    `json:"v"`
	ID     string `json:"id"`
	Op     string `json:"op"`
	Params any    `json:"params"`
}

type errorReplyMessage struct {
	V     int    `json:"v"`
	ID    string `json:"id"`
	Error *Error `json:"error"`
}

type decideReplyMessage struct {
	V      int             `json:"v"`
	ID     string          `json:"id"`
	State  json.RawMessage `json:"state"`
	Action Action          `json:"action"`
	Emit   []EmitItem      `json:"emit,omitempty"`
}

type invokeReplyMessage struct {
	V        int             `json:"v"`
	ID       string          `json:"id"`
	Value    json.RawMessage `json:"value"`
	Evidence []Evidence      `json:"evidence,omitempty"`
}

type deltaMessage struct {
	V     int             `json:"v"`
	ID    string          `json:"id"`
	Delta json.RawMessage `json:"delta"`
}

// encodeLine encodes one message as a line, line feed included.
func encodeLine(message any) ([]byte, error) {
	var buffer bytes.Buffer
	encoder := json.NewEncoder(&buffer)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(message); err != nil {
		return nil, fmt.Errorf("reins: the message cannot be encoded: %w", err)
	}
	if buffer.Len() > jsonx.MaxLine {
		return nil, &Error{
			Code: CodeInvalidMessage,
			Message: fmt.Sprintf("the message needs %d bytes, more than the %d a line may hold; "+
				"larger content travels as an artifact", buffer.Len(), jsonx.MaxLine),
		}
	}
	return buffer.Bytes(), nil
}

// do sends a host request and waits for its reply; out receives the decoded result.
func (c *Client) do(ctx context.Context, op string, params any, out any, sub *Subscription) error {
	if c.http != nil {
		return c.http.do(ctx, op, params, out, sub)
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	c.mu.Lock()
	if c.err != nil {
		err := c.err
		c.mu.Unlock()
		return err
	}
	c.next++
	id := "h" + strconv.FormatUint(c.next, 10)
	c.mu.Unlock()
	line, err := encodeLine(requestMessage{V: ProtocolVersion, ID: id, Op: op, Params: params})
	if err != nil {
		return err
	}
	call := &pending{op: op, reply: make(chan replyOutcome, 1), sub: sub}
	c.mu.Lock()
	if c.err != nil {
		err := c.err
		c.mu.Unlock()
		return err
	}
	c.calls[id] = call
	c.mu.Unlock()
	// A line that is refused (a write failed) waits like one that was sent: the connection ends
	// within a moment, with the cause.
	c.out.push(line)
	select {
	case outcome := <-call.reply:
		return decodeOutcome(outcome, out)
	case <-ctx.Done():
		c.mu.Lock()
		select {
		case outcome := <-call.reply:
			c.mu.Unlock()
			return decodeOutcome(outcome, out)
		default:
		}
		call.abandoned = true
		c.mu.Unlock()
		return ctx.Err()
	case <-c.done:
		select {
		case outcome := <-call.reply:
			return decodeOutcome(outcome, out)
		default:
		}
		return c.closedErr()
	}
}

func decodeOutcome(outcome replyOutcome, out any) error {
	if outcome.err != nil {
		return outcome.err
	}
	if out == nil {
		return nil
	}
	if err := json.Unmarshal(outcome.result, out); err != nil {
		return &Error{Code: CodeInvalidMessage, Message: "the result cannot be decoded: " + err.Error()}
	}
	return nil
}

// readLoop reads the runtime's lines until the end of its output.
func (c *Client) readLoop() {
	cause := c.readLines()
	close(c.readerDone)
	c.fail(c.describeEnd(cause))
}

// describeEnd adds to why the connection ended how the runtime's process did, when it exits
// within a moment.
func (c *Client) describeEnd(cause error) error {
	if c.proc == nil {
		return cause
	}
	select {
	case <-c.proc.exited:
	case <-time.After(2 * time.Second):
	}
	return c.proc.describe(cause)
}

// readLines handles lines until the input ends, and returns why it ended. After a connection
// fault it keeps reading, and discarding, so that the runtime is never blocked on its output.
func (c *Client) readLines() error {
	reader := bufio.NewReaderSize(c.reader, 64<<10)
	faulted := false
	for {
		line, err := readLine(reader)
		if len(line) > 0 && !faulted {
			if c.opts.Trace != nil {
				c.opts.Trace("recv", line)
			}
			if !jsonx.Blank(line) {
				if fault := c.handleLine(line); fault != nil {
					c.logf("reins: connection fault: %v", fault)
					c.fail(fault)
					faulted = true
				}
			}
		}
		if err != nil {
			if errors.Is(err, errLineTooLong) {
				fault := &Error{Code: CodeInvalidMessage, Message: "the runtime sent a line longer than 16 MiB"}
				c.logf("reins: connection fault: %v", fault)
				c.fail(fault)
				faulted = true
				continue
			}
			if errors.Is(err, io.EOF) {
				return fmt.Errorf("%w: %w", ErrClosed, errPeerEnded)
			}
			return fmt.Errorf("%w: reading from the runtime failed: %w", ErrClosed, err)
		}
	}
}

var errLineTooLong = errors.New("line too long")

// errPeerEnded is why a connection ended when the runtime closed its output: the end of a
// worker's input rather than a fault.
var errPeerEnded = errors.New("the runtime closed its output")

// readLine reads one line without its line feed and a carriage return before it. A line
// longer than the protocol allows is skipped and reported as errLineTooLong.
func readLine(reader *bufio.Reader) ([]byte, error) {
	var line []byte
	tooLong := false
	for {
		chunk, err := reader.ReadSlice('\n')
		if !tooLong {
			if len(line)+len(chunk) > jsonx.MaxLine {
				tooLong = true
				line = nil
			} else {
				line = append(line, chunk...)
			}
		}
		if errors.Is(err, bufio.ErrBufferFull) {
			continue
		}
		if tooLong {
			if err == nil {
				return nil, errLineTooLong
			}
			return nil, err
		}
		line = bytes.TrimSuffix(line, []byte{'\n'})
		line = bytes.TrimSuffix(line, []byte{'\r'})
		return line, err
	}
}

// handleLine classifies and handles one line (section 2.2, as a host). It returns the error of
// a connection fault.
func (c *Client) handleLine(line []byte) error {
	message, err := jsonx.ParseMessage(line)
	if err != nil {
		return &Error{Code: CodeInvalidMessage, Message: "the runtime sent a malformed line: " + err.Error()}
	}
	opValue, hasOp := message["op"]
	op, _ := opValue.(string)
	_, hasEvent := message["event"]
	id, idIsString := message["id"].(string)
	switch {
	case hasOp && (op == "event" || op == "end"):
		c.notification(message, line, op)
		return nil
	case hasOp && op == "cancel":
		if !idIsString {
			return &Error{Code: CodeInvalidMessage, Message: "the runtime sent a cancel notification without a string id"}
		}
		if !versionOK(message["v"]) {
			c.logf("reins: discarded a cancel notification with v %v", message["v"])
			return nil
		}
		c.cancelInbound(id)
		return nil
	case hasOp || hasEvent:
		if !idIsString && c.worker != nil {
			// A worker cannot answer it, but the requests that follow may be fine (section 2.7).
			c.logf("reins: the runtime sent a request without a string id (op %v); it is not answered", opValue)
			return nil
		}
		if !idIsString {
			return &Error{Code: CodeInvalidMessage, Message: "the runtime sent a request without a string id"}
		}
		c.request(message, line, id, op, hasOp)
		return nil
	default:
		if !idIsString {
			return &Error{Code: CodeInvalidMessage, Message: "the runtime sent a reply without a string id"}
		}
		c.reply(message, line, id)
		return nil
	}
}

func versionOK(v any) bool {
	number, ok := v.(json.Number)
	return ok && number.String() == "1"
}

// versionError is the error for a message whose v is not 1 (section 2.7, step 3): another
// integer is unsupported_version; a missing v, or one that is not an integer, is
// invalid_message at /v (a missing member or one of the wrong type, as the runtime reports it).
func versionError(v any) *Error {
	number, isNumber := v.(json.Number)
	if !isNumber || !integerText(number.String()) {
		message := "the member `v` is missing"
		if v != nil {
			message = "the member `v` is not an integer"
		}
		return &Error{Code: CodeInvalidMessage, Message: message, Data: map[string]any{"path": "/v"}}
	}
	return &Error{
		Code:    CodeUnsupportedVersion,
		Message: fmt.Sprintf("protocol version %v is not supported", v),
		Data: map[string]any{
			"received":  v,
			"supported": map[string]int{"min": ProtocolVersion, "max": ProtocolVersion},
		},
	}
}

// integerText reports whether a JSON number is written as an integer.
func integerText(text string) bool {
	text = strings.TrimPrefix(text, "-")
	if text == "" {
		return false
	}
	for _, digit := range text {
		if digit < '0' || digit > '9' {
			return false
		}
	}
	return true
}

func invalid(err error) *Error {
	failure := &Error{Code: CodeInvalidMessage, Message: err.Error()}
	var issues *schema.Error
	if errors.As(err, &issues) {
		failure.Data = map[string]any{"path": issues.Path()}
	}
	return failure
}

var replyDefinitions = map[string]string{
	"hello":       "HostHelloReply",
	"start":       "StartReply",
	"events":      "EventsReply",
	"subscribe":   "SubscribeReply",
	"unsubscribe": "UnsubscribeReply",
	"signal":      "SignalReply",
	"resolve":     "ResolveReply",
	"cancel":      "CancelReply",
	"resume":      "ResumeReply",
	"result":      "ResultReply",
	"artifact":    "ArtifactReply",
	"provide":     "ProvideReply",
	// A worker's put_artifact and artifact replies (WorkerPutArtifactReply, WorkerArtifactReply)
	// have the shapes of the host's.
	"put_artifact": "PutArtifactReply",
}

// reply routes a reply to the request it answers.
func (c *Client) reply(message map[string]any, line []byte, id string) {
	c.mu.Lock()
	call, ok := c.calls[id]
	if ok {
		delete(c.calls, id)
	}
	c.mu.Unlock()
	if !ok {
		c.logf("reins: discarded a reply whose id %q matches no request in flight", id)
		return
	}
	outcome := c.checkReply(message, line, call.op)
	c.mu.Lock()
	defer c.mu.Unlock()
	if call.abandoned {
		if call.sub != nil && outcome.err == nil {
			c.unsubscribeAbandoned(outcome.result)
		}
		return
	}
	if call.sub != nil && outcome.err == nil {
		var result struct {
			Sub string `json:"sub"`
		}
		if err := json.Unmarshal(outcome.result, &result); err != nil {
			outcome = replyOutcome{err: invalid(err)}
		} else {
			call.sub.start(result.Sub)
			if c.err == nil {
				c.subs[result.Sub] = call.sub
			} else {
				call.sub.finish(c.err, false)
			}
		}
	}
	call.reply <- outcome
}

// checkReply validates a reply in the order of section 2.7 and extracts its payload.
func (c *Client) checkReply(message map[string]any, line []byte, op string) replyOutcome {
	if !versionOK(message["v"]) {
		return replyOutcome{err: versionError(message["v"])}
	}
	if _, isError := message["error"]; isError {
		if err := c.validator.Validate(schema.Def("common.schema.json", "ErrorReply"), message); err != nil {
			return replyOutcome{err: invalid(fmt.Errorf("the error reply to %s does not validate: %w", op, err))}
		}
		var reply struct {
			Error *Error `json:"error"`
		}
		if err := json.Unmarshal(line, &reply); err != nil {
			return replyOutcome{err: invalid(err)}
		}
		return replyOutcome{err: reply.Error}
	}
	if err := c.validator.Validate(schema.Def("host.schema.json", replyDefinitions[op]), message); err != nil {
		return replyOutcome{err: invalid(fmt.Errorf("the reply to %s does not validate: %w", op, err))}
	}
	var reply struct {
		Result json.RawMessage `json:"result"`
	}
	if err := json.Unmarshal(line, &reply); err != nil {
		return replyOutcome{err: invalid(err)}
	}
	return replyOutcome{result: reply.Result}
}

// unsubscribeAbandoned ends a subscription whose caller stopped waiting. Called with c.mu held.
func (c *Client) unsubscribeAbandoned(result json.RawMessage) {
	var subscribed struct {
		Sub string `json:"sub"`
	}
	if json.Unmarshal(result, &subscribed) != nil || c.err != nil {
		return
	}
	c.next++
	id := "h" + strconv.FormatUint(c.next, 10)
	line, err := encodeLine(requestMessage{
		V: ProtocolVersion, ID: id, Op: "unsubscribe", Params: map[string]string{"sub": subscribed.Sub},
	})
	if err != nil {
		return
	}
	c.calls[id] = &pending{op: "unsubscribe", reply: make(chan replyOutcome, 1), abandoned: true}
	c.out.push(line)
}

// notification delivers an event or end notification to its subscription.
func (c *Client) notification(message map[string]any, line []byte, op string) {
	sub, _ := message["sub"].(string)
	c.mu.Lock()
	subscription := c.subs[sub]
	c.mu.Unlock()
	if subscription == nil {
		return
	}
	definition := "EventNotification"
	if op == "end" {
		definition = "EndNotification"
	}
	var problem error
	if !versionOK(message["v"]) {
		problem = versionError(message["v"])
	} else if err := c.validator.Validate(schema.Def("host.schema.json", definition), message); err != nil {
		problem = invalid(fmt.Errorf("an %s notification of subscription %s does not validate: %w", op, sub, err))
	}
	if problem != nil {
		c.logf("reins: %v", problem)
		c.dropSubscription(sub, subscription)
		subscription.finish(problem, false)
		go func() {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			_ = c.Unsubscribe(ctx, sub)
		}()
		return
	}
	if op == "end" {
		c.dropSubscription(sub, subscription)
		subscription.finish(nil, true)
		return
	}
	var notification struct {
		Event Event `json:"event"`
	}
	if err := json.Unmarshal(line, &notification); err != nil {
		c.logf("reins: an event of subscription %s cannot be decoded: %v", sub, err)
		return
	}
	subscription.push(notification.Event, len(line))
}

func (c *Client) dropSubscription(id string, subscription *Subscription) {
	c.mu.Lock()
	if c.subs[id] == subscription {
		delete(c.subs, id)
	}
	c.mu.Unlock()
}

// cancelInbound handles a cancel notification: the request's handler is cancelled and its
// reply is never sent.
func (c *Client) cancelInbound(id string) {
	c.mu.Lock()
	request := c.inbound[id]
	if request != nil {
		delete(c.inbound, id)
	}
	c.mu.Unlock()
	if request == nil {
		return
	}
	request.mu.Lock()
	request.finished = true
	request.mu.Unlock()
	request.cancel()
}

// request handles a decide or invoke request from the runtime.
func (c *Client) request(message map[string]any, line []byte, id, op string, hasOp bool) {
	if !versionOK(message["v"]) {
		c.sendError(id, versionError(message["v"]))
		return
	}
	if !hasOp {
		op = "decide"
	}
	switch op {
	case "hello":
		if c.worker == nil {
			c.sendError(id, &Error{
				Code:    CodeUnsupportedOp,
				Message: "a host does not answer the op hello",
				Data:    map[string]any{"op": op},
			})
			return
		}
		c.workerHello(message, id)
	case "decide":
		if err := c.validator.Validate(schema.Def("controller.schema.json", "DecideRequest"), message); err != nil {
			c.sendError(id, invalid(err))
			return
		}
		c.decide(line, id)
	case "invoke":
		if err := c.validator.Validate(schema.Def("adapter.schema.json", "InvokeRequest"), message); err != nil {
			c.sendError(id, invalid(err))
			return
		}
		c.invoke(line, id)
	default:
		c.sendError(id, &Error{
			Code:    CodeUnsupportedOp,
			Message: fmt.Sprintf("a host does not answer the op %v", message["op"]),
			Data:    map[string]any{"op": message["op"]},
		})
	}
}

func (c *Client) sendError(id string, failure *Error) {
	line, err := encodeLine(errorReplyMessage{V: ProtocolVersion, ID: id, Error: failure})
	if err != nil {
		c.logf("reins: the error reply to %s cannot be encoded: %v", id, err)
		return
	}
	c.out.push(line)
}

func (c *Client) decide(line []byte, id string) {
	var request struct {
		ID         string           `json:"id"`
		Run        string           `json:"run"`
		Controller string           `json:"controller"`
		Input      json.RawMessage  `json:"input"`
		State      json.RawMessage  `json:"state"`
		Event      ControllerEvent  `json:"event"`
		Signals    []Signal         `json:"signals"`
		Budget     *BudgetRemaining `json:"budget"`
		DeadlineMS int64            `json:"deadline_ms"`
		RunInfo    *RunInfo         `json:"run_info"`
	}
	if err := json.Unmarshal(line, &request); err != nil {
		c.sendError(id, invalid(err))
		return
	}
	// The runtime waits deadline_ms for the reply (capability deadline); the handler's
	// context ends then.
	var deadline time.Time
	if request.DeadlineMS > 0 {
		deadline = deadlineIn(request.DeadlineMS)
	}
	var controller Controller
	c.handlersMu.RLock()
	switch {
	case request.Controller != "":
		controller = c.controllers[request.Controller]
	case len(c.controllers) == 1:
		for _, only := range c.controllers {
			controller = only
		}
	}
	c.handlersMu.RUnlock()
	if controller == nil {
		c.sendError(id, &Error{
			Code:    CodeNotFound,
			Message: fmt.Sprintf("this host serves no controller %q", request.Controller),
			Data:    map[string]any{"controller": request.Controller},
		})
		return
	}
	// The handler sees the request's own id. A remote worker's served half answers under the
	// lease (id), which is unique where request IDs need not be (section 11.6).
	call := DecideCall{
		ID: request.ID, Run: request.Run, Controller: request.Controller, Input: request.Input,
		State: request.State, Event: request.Event, Signals: request.Signals, Budget: request.Budget,
		DeadlineMS: request.DeadlineMS, Deadline: deadline, RunInfo: request.RunInfo,
	}
	artifacts := c.callArtifacts(id, request.Run, false)
	c.serve(id, deadline, CodeInternal, "the controller", func(ctx context.Context, _ func(any)) (any, error) {
		decision, err := controller.Decide(withArtifacts(ctx, artifacts), call)
		if err != nil {
			return nil, err
		}
		state, err := object(decision.State, "the controller state")
		if err != nil {
			return nil, &Error{Code: CodeInternal, Message: err.Error()}
		}
		if _, err := json.Marshal(decision.Action); err != nil {
			return nil, &Error{Code: CodeInternal, Message: "the action cannot be encoded: " + err.Error()}
		}
		return decideReplyMessage{
			V: ProtocolVersion, ID: id, State: state, Action: decision.Action, Emit: decision.Emit,
		}, nil
	})
}

func (c *Client) invoke(line []byte, id string) {
	var request struct {
		ID         string          `json:"id"`
		Capability string          `json:"capability"`
		Run        string          `json:"run"`
		Args       json.RawMessage `json:"args"`
		DeadlineMS int64           `json:"deadline_ms"`
		Effect     string          `json:"effect"`
		Handles    *struct {
			Workspace *WorkspaceHandle `json:"workspace"`
		} `json:"handles"`
		Options json.RawMessage `json:"options"`
	}
	if err := json.Unmarshal(line, &request); err != nil {
		c.sendError(id, invalid(err))
		return
	}
	deadline := deadlineIn(request.DeadlineMS)
	kind, name := splitCapability(request.Capability)
	unsupported := func() {
		c.sendError(id, &Error{
			Code:    CodeUnsupportedCapability,
			Message: fmt.Sprintf("this host does not provide %s", request.Capability),
			Data:    map[string]any{"capability": request.Capability},
		})
	}
	switch kind {
	case "tool":
		c.handlersMu.RLock()
		tool := c.tools[name]
		c.handlersMu.RUnlock()
		if tool == nil {
			unsupported()
			return
		}
		call := ToolCall{ID: request.ID, Run: request.Run, Effect: request.Effect, Tool: name, Args: request.Args, Deadline: deadline}
		if request.Handles != nil {
			call.Workspace = request.Handles.Workspace
		}
		artifacts := c.callArtifacts(id, request.Run, true)
		c.serve(id, deadline, CodeToolFailed, "the tool "+name, func(ctx context.Context, progress func(any)) (any, error) {
			result, err := tool.Invoke(withArtifacts(ctx, artifacts), call, progress)
			if err != nil {
				return nil, err
			}
			value, err := raw(result.Value)
			if err != nil {
				return nil, &Error{Code: CodeToolFailed, Message: "the value of the tool cannot be encoded: " + err.Error()}
			}
			if _, err := json.Marshal(result.Evidence); err != nil {
				return nil, &Error{Code: CodeToolFailed, Message: "the evidence of the tool cannot be encoded: " + err.Error()}
			}
			return invokeReplyMessage{V: ProtocolVersion, ID: id, Value: value, Evidence: result.Evidence}, nil
		})
	case "model":
		c.handlersMu.RLock()
		model := c.models[name]
		c.handlersMu.RUnlock()
		if model == nil {
			unsupported()
			return
		}
		var options struct {
			Role    string          `json:"role"`
			Model   string          `json:"model"`
			Options json.RawMessage `json:"options"`
		}
		if len(request.Options) > 0 {
			if err := json.Unmarshal(request.Options, &options); err != nil {
				c.sendError(id, invalid(err))
				return
			}
		}
		call := ModelCall{
			ID: request.ID, Run: request.Run, Effect: request.Effect, Provider: name, Role: options.Role,
			Model: options.Model, Options: options.Options, Args: request.Args, Deadline: deadline,
		}
		artifacts := c.callArtifacts(id, request.Run, false)
		c.serve(id, deadline, CodeModelFailed, "the model "+name, func(ctx context.Context, progress func(any)) (any, error) {
			output, err := model.Call(withArtifacts(ctx, artifacts), call, progress)
			if err != nil {
				return nil, err
			}
			value, err := raw(output)
			if err != nil {
				return nil, &Error{Code: CodeModelFailed, Message: "the output of the model cannot be encoded: " + err.Error()}
			}
			return invokeReplyMessage{V: ProtocolVersion, ID: id, Value: value}, nil
		})
	case "policy":
		c.handlersMu.RLock()
		policy := c.policies[name]
		c.handlersMu.RUnlock()
		if policy == nil || (c.gated && !c.policiesListed.Load()) {
			// A worker that did not list its policies does not provide them (section 13).
			unsupported()
			return
		}
		var query PolicyQuery
		if err := json.Unmarshal(request.Args, &query); err != nil {
			c.sendError(id, invalid(err))
			return
		}
		query.Run = request.Run
		c.serve(id, deadline, CodeInternal, "the policy "+name, func(ctx context.Context, _ func(any)) (any, error) {
			decision, err := policy.Decide(ctx, query)
			if err != nil {
				return nil, err
			}
			value, err := json.Marshal(decision)
			if err != nil {
				return nil, err
			}
			return invokeReplyMessage{V: ProtocolVersion, ID: id, Value: value}, nil
		})
	case "context":
		c.handlersMu.RLock()
		builder := c.contextBuilders[name]
		c.handlersMu.RUnlock()
		if builder == nil || (c.gated && !c.provideListed.Load()) {
			// A worker that did not negotiate provide does not provide it (section 13).
			unsupported()
			return
		}
		if err := c.validator.ValidateJSON(schema.Def("adapter.schema.json", "ContextArgs"), request.Args); err != nil {
			c.sendError(id, invalid(fmt.Errorf("the args of %s: %w", request.Capability, err)))
			return
		}
		var contextRequest ContextRequest
		if err := json.Unmarshal(request.Args, &contextRequest); err != nil {
			c.sendError(id, invalid(err))
			return
		}
		contextRequest.ID, contextRequest.Run, contextRequest.Effect = request.ID, request.Run, request.Effect
		contextRequest.Builder, contextRequest.Options, contextRequest.Deadline = name, request.Options, deadline
		if request.Handles != nil {
			contextRequest.Workspace = request.Handles.Workspace
		}
		artifacts := c.callArtifacts(id, request.Run, false)
		c.serve(id, deadline, CodeInternal, "the context builder "+name, func(ctx context.Context, _ func(any)) (any, error) {
			assembled, err := builder.Assemble(withArtifacts(ctx, artifacts), contextRequest)
			if err != nil {
				return nil, err
			}
			value, err := json.Marshal(assembled)
			if err == nil {
				err = c.validator.ValidateJSON(schema.Def("adapter.schema.json", "ContextValue"), value)
			}
			if err != nil {
				return nil, &Error{Code: CodeInternal, Message: "the value of the context builder " + name + " is not a context value: " + err.Error()}
			}
			return invokeReplyMessage{V: ProtocolVersion, ID: id, Value: value}, nil
		})
	case "observer":
		c.handlersMu.RLock()
		observer := c.observers[name]
		c.handlersMu.RUnlock()
		if observer == nil || (c.gated && !c.provideListed.Load()) {
			unsupported()
			return
		}
		if err := c.validator.ValidateJSON(schema.Def("adapter.schema.json", "ObserverArgs"), request.Args); err != nil {
			c.sendError(id, invalid(fmt.Errorf("the args of %s: %w", request.Capability, err)))
			return
		}
		var batch ObserverBatch
		if err := json.Unmarshal(request.Args, &batch); err != nil {
			c.sendError(id, invalid(err))
			return
		}
		batch.ID, batch.Run, batch.Observer, batch.Deadline = request.ID, request.Run, name, deadline
		c.serve(id, deadline, CodeInternal, "the observer "+name, func(ctx context.Context, _ func(any)) (any, error) {
			if err := observer.Observe(ctx, batch); err != nil {
				return nil, err
			}
			// The value is ignored; {} is conventional (section 7.9).
			return invokeReplyMessage{V: ProtocolVersion, ID: id, Value: json.RawMessage("{}")}, nil
		})
	default:
		unsupported()
	}
}

// callArtifacts are the artifacts of the request in flight with the id (section 7.10): created
// only by a tool call. The served half of a remote worker handles the request under its lease ID,
// which its artifacts name in the lease steps (section 11.6).
func (c *Client) callArtifacts(id, run string, create bool) *CallArtifacts {
	return &CallArtifacts{client: c, invoke: id, run: run, create: create}
}

// deadlineIn is the time ms milliseconds from now. A deadline_ms may be up to 2^53-1; one beyond
// what a time.Duration holds (about 292 years) is clamped to it rather than overflowing into the
// past.
func deadlineIn(ms int64) time.Time {
	const most = int64(math.MaxInt64 / int64(time.Millisecond))
	if ms > most {
		ms = most
	}
	return time.Now().Add(time.Duration(ms) * time.Millisecond)
}

func splitCapability(capability string) (kind, name string) {
	for index := 0; index < len(capability); index++ {
		if capability[index] == ':' {
			return capability[:index], capability[index+1:]
		}
	}
	return capability, ""
}

// serve runs a handler for an inbound request in its own goroutine and sends its reply, unless
// the request was cancelled first. Stream items are sent only before the reply.
func (c *Client) serve(id string, deadline time.Time, fallback Code, what string,
	handler func(ctx context.Context, progress func(any)) (any, error)) {
	var ctx context.Context
	var cancel context.CancelFunc
	if deadline.IsZero() {
		ctx, cancel = context.WithCancel(c.ctx)
	} else {
		ctx, cancel = context.WithDeadline(c.ctx, deadline)
	}
	request := &inbound{id: id, cancel: cancel}
	c.mu.Lock()
	if c.err != nil {
		c.mu.Unlock()
		cancel()
		return
	}
	if _, busy := c.inbound[id]; busy {
		c.mu.Unlock()
		cancel()
		c.logf("reins: ignored a second request with the id %q while the first is in flight", id)
		return
	}
	c.inbound[id] = request
	c.handlers.Add(1)
	c.running.Add(1)
	c.mu.Unlock()
	go func() {
		defer c.handlers.Done()
		defer c.running.Add(-1)
		defer cancel()
		progress := func(delta any) {
			data, err := raw(delta)
			if err != nil {
				c.logf("reins: a delta of %s cannot be encoded: %v", what, err)
				return
			}
			line, err := encodeLine(deltaMessage{V: ProtocolVersion, ID: id, Delta: data})
			if err != nil {
				c.logf("reins: a delta of %s cannot be sent: %v", what, err)
				return
			}
			request.mu.Lock()
			defer request.mu.Unlock()
			if !request.finished {
				c.out.push(line)
			}
		}
		completed := false
		defer func() {
			if !completed {
				// The handler ended its goroutine with runtime.Goexit (t.FailNow, a script
				// context used from the wrong goroutine, ...): answer for it, or the request
				// would wait for its deadline.
				c.logf("reins: %s called runtime.Goexit", what)
				c.respond(request, what, nil, &Error{
					Code:    CodeInternal,
					Message: what + " ended without a result: it called runtime.Goexit",
				}, fallback)
			}
		}()
		payload, err := c.protect(ctx, what, handler, progress)
		completed = true
		c.respond(request, what, payload, err, fallback)
	}()
}

// respond sends the reply of a served request, unless the request was cancelled or answered.
// A reply that cannot be encoded becomes an error reply; an error whose data cannot be encoded
// is sent without its data. Every request that is not cancelled gets exactly one reply.
func (c *Client) respond(request *inbound, what string, payload any, err error, fallback Code) {
	id := request.id
	line := c.replyLine(id, what, payload, err, fallback)
	request.mu.Lock()
	defer request.mu.Unlock()
	if request.finished {
		return
	}
	request.finished = true
	c.mu.Lock()
	if c.inbound[id] == request {
		delete(c.inbound, id)
	}
	c.mu.Unlock()
	c.out.push(line)
}

// replyLine is the line that answers a served request. It never panics: a panic in an Error,
// Is, As, Unwrap or MarshalJSON method of what the handler returned (a typed nil pointer whose
// Error dereferences its receiver, ...) becomes an error reply with the fallback code, so that one
// handler cannot end the process and the request still gets its reply.
func (c *Client) replyLine(id, what string, payload any, err error, fallback Code) (line []byte) {
	defer func() {
		if recovered := recover(); recovered != nil {
			c.logf("reins: answering for %s panicked: %v\n%s", what, recovered, debug.Stack())
			line, _ = encodeLine(errorReplyMessage{V: ProtocolVersion, ID: id, Error: &Error{
				Code: fallback, Message: fmt.Sprintf("%s failed, and its result cannot be described: %v", what, recovered),
			}})
		}
	}()
	if err == nil {
		line, err = encodeLine(payload)
		if err != nil {
			err = &Error{Code: fallback, Message: fmt.Sprintf("the reply of %s cannot be sent: %v", what, err)}
		}
	}
	if err != nil {
		failure := errorFor(err, fallback)
		line, err = encodeLine(errorReplyMessage{V: ProtocolVersion, ID: id, Error: failure})
		if err != nil {
			c.logf("reins: the error data of %s cannot be encoded: %v", what, err)
			plain := *failure
			plain.Data = nil
			plain.Message = fmt.Sprintf("%s (its data cannot be encoded: %v)", failure.Message, err)
			line, err = encodeLine(errorReplyMessage{V: ProtocolVersion, ID: id, Error: &plain})
			if err != nil {
				c.logf("reins: the error reply of %s cannot be encoded: %v", what, err)
				line, _ = encodeLine(errorReplyMessage{V: ProtocolVersion, ID: id, Error: &Error{
					Code: fallback, Message: what + " failed and its error cannot be encoded",
				}})
			}
		}
	}
	return line
}

// protect calls the handler and turns a panic into an internal error.
func (c *Client) protect(ctx context.Context, what string, handler func(context.Context, func(any)) (any, error),
	progress func(any)) (payload any, err error) {
	defer func() {
		if recovered := recover(); recovered != nil {
			c.logf("reins: %s panicked: %v\n%s", what, recovered, debug.Stack())
			payload = nil
			err = &Error{Code: CodeInternal, Message: fmt.Sprintf("%s panicked: %v", what, recovered)}
		}
	}()
	return handler(ctx, progress)
}

// errorFor is the error object a handler's error is sent as. An *Error is sent as it is when
// its code is in the registry or an application code (x_...); with any other code it would not
// be a valid message, so it is sent with the fallback code and the code named in the message.
//
// It never panics: when a method of the error panics (Error, Is, As or Unwrap), the error is
// described by its type instead, as the Python and TypeScript bindings do for a thrown value
// without a string form.
func errorFor(err error, fallback Code) (result *Error) {
	defer func() {
		if recover() != nil {
			result = &Error{Code: fallback, Message: describe(err)}
		}
	}()
	var failure *Error
	if errors.As(err, &failure) && failure != nil && failure.Code != "" {
		if failure.Code.Registered() || applicationCode.MatchString(string(failure.Code)) {
			return failure
		}
		copied := *failure
		copied.Code = fallback
		copied.Message = fmt.Sprintf("%s (the code %q is neither in the registry nor an application code)", failure.Message, string(failure.Code))
		return &copied
	}
	switch {
	case errors.Is(err, context.Canceled):
		return &Error{Code: CodeCancelled, Message: describe(err)}
	case errors.Is(err, context.DeadlineExceeded):
		return &Error{Code: CodeDeadlineExceeded, Message: describe(err)}
	}
	return &Error{Code: fallback, Message: describe(err)}
}

// describe is err.Error(), or a description by type when Error panics, so that describing a
// failure never fails itself.
func describe(err error) (text string) {
	defer func() {
		if recover() != nil {
			text = fmt.Sprintf("an error of type %T whose Error method panicked", err)
		}
	}()
	return err.Error()
}

// applicationCode is the syntax of an application-defined code (section 4.4).
var applicationCode = regexp.MustCompile(`^x_[a-z0-9_]{1,62}$`)

// outbox is the unbounded queue of lines to write; one goroutine writes them in order, so that
// the reader never waits for the writer.
type outbox struct {
	mu     sync.Mutex
	queue  [][]byte
	closed bool
	wake   chan struct{}
	// done is closed when the writing goroutine has returned.
	done chan struct{}
}

func newOutbox() *outbox {
	return &outbox{wake: make(chan struct{}, 1), done: make(chan struct{})}
}

// push queues a line; false when the outbox is closed.
func (o *outbox) push(line []byte) bool {
	o.mu.Lock()
	if o.closed {
		o.mu.Unlock()
		return false
	}
	o.queue = append(o.queue, line)
	o.mu.Unlock()
	select {
	case o.wake <- struct{}{}:
	default:
	}
	return true
}

// close stops accepting lines; the writer writes what is queued and then closes its writer.
func (o *outbox) close() {
	o.mu.Lock()
	o.closed = true
	o.mu.Unlock()
	select {
	case o.wake <- struct{}{}:
	default:
	}
}

func (o *outbox) run(w io.Writer, trace func(string, []byte), failed func(error)) {
	defer close(o.done)
	defer func() {
		if closer, ok := w.(io.Closer); ok {
			_ = closer.Close()
		}
	}()
	for {
		o.mu.Lock()
		queue := o.queue
		o.queue = nil
		closed := o.closed
		o.mu.Unlock()
		for _, line := range queue {
			if trace != nil {
				trace("send", bytes.TrimSuffix(line, []byte{'\n'}))
			}
			if _, err := w.Write(line); err != nil {
				o.mu.Lock()
				o.closed = true
				o.queue = nil
				o.mu.Unlock()
				failed(err)
				return
			}
		}
		if closed && len(queue) == 0 {
			return
		}
		if len(queue) == 0 {
			<-o.wake
		}
	}
}
