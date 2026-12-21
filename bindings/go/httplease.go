package reins

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
	"github.com/aryehlev/reins/bindings/go/internal/schema"
)

// leaser serves controllers, tools, models and policies over the remote-worker lease protocol
// (protocol section 11.6). The handlers run in a client of their own (the served half), exactly as on a
// pipe: each leased request is handed to it under its lease ID, which is unique where request
// IDs are not (call IDs are unique within a run only), a lease that ends unanswered cancels
// it, and what it writes (deltas and replies) is posted to the lease with the request's own id.
type leaser struct {
	h      *httpConn
	worker string
	path   string // "/v1/workers/{worker}"
	host   PeerInfo
	// offered are the protocol capabilities of the announcements.
	offered []string
	// policies, provide and artifacts say whether the announcements list the worker
	// capabilities policies (besides when the worker serves policies), provide and artifacts.
	policies, provide, artifacts bool
	served                       *Client
	feed                         *io.PipeWriter

	// announceMu makes announcements one at a time (the lease loop's, and Update's). Under it,
	// policiesAnnounced and membersAnnounced say whether the announcement in effect listed
	// policies, and members of the worker capability provide: an announcement that leaves them
	// out does not withdraw them (section 11.6), so the next one lists them, empty if need be.
	announceMu        sync.Mutex
	policiesAnnounced bool
	membersAnnounced  bool

	ctx    context.Context
	cancel context.CancelFunc
	slots  chan struct{}
	loop   chan struct{} // closed when the lease loop returned

	mu     sync.Mutex
	leases map[string]*heldLease // by lease ID
	// requests are the held leases by run and request ID: call IDs are unique within a run
	// only, so two runs' requests can have the same id (section 11.6).
	requests map[requestKey]*heldLease
	tail     []byte // an incomplete line the served half wrote
	posts    sync.WaitGroup
}

// requestKey names a leased request: its run and its id.
type requestKey struct{ run, id string }

// heldLease is a lease this client holds. The served half handles its request under the lease
// ID, which is unique; what is posted to the lease carries the request's own id again.
type heldLease struct {
	l       *leaser
	lease   string
	request string
	key     requestKey
	ctx     context.Context
	cancel  context.CancelFunc

	mu sync.Mutex
	// queue holds what waits to be posted, in the order the handler wrote it: deltas only, and
	// the reply last; bounded by maxWaitingDeltas and maxWaitingDeltaBytes (see leaser.route).
	queue      []leaseStep
	deltaBytes int  // of the deltas in queue
	dropping   bool // deltas were dropped since the last one the runtime took (logged once)
	wake       chan struct{}
	replied    bool
	ended      bool
	expires    time.Time
}

// leaseStep is a message of the served half that waits to be posted to its lease.
type leaseStep struct {
	line  []byte
	delta bool
}

// The deltas a lease keeps while the runtime does not take them (a transport failure: the
// runtime is restarting): at most maxWaitingDeltas wait behind the one being sent, of at most
// maxWaitingDeltaBytes together. The oldest are dropped to make room for a new one, since a delta
// is progress that the reply supersedes; the reply is never dropped. A single delta larger than
// the byte bound still waits, alone.
const (
	maxWaitingDeltas     = 64
	maxWaitingDeltaBytes = 1 << 20
)

// serve announces the served handlers and starts the lease loop.
func (h *httpConn) serve(ctx context.Context) error {
	opts := h.opts
	host := opts.Host
	if host.Name == "" {
		host.Name = "reins-go"
	}
	if host.Version == "" {
		host.Version = Version
	}
	offered := opts.Capabilities
	provide, artifacts := true, true
	if offered == nil {
		offered = servedCapabilities(opts.Controllers)
	} else {
		provide, artifacts = slices.Contains(offered, CapProvide), slices.Contains(offered, CapArtifacts)
	}
	policies := slices.Contains(offered, CapPolicies)
	reader, writer := io.Pipe()
	l := &leaser{
		h:         h,
		worker:    opts.Worker,
		path:      "/v1/workers/" + segment(opts.Worker),
		host:      host,
		policies:  policies,
		provide:   provide,
		artifacts: artifacts,
		feed:      writer,
		slots:     make(chan struct{}, opts.Leases),
		loop:      make(chan struct{}),
		leases:    map[string]*heldLease{},
		requests:  map[requestKey]*heldLease{},
	}
	served, err := newClientAs(reader, leaseWriter{l}, Options{
		Controllers: opts.Controllers, Tools: opts.Tools, Models: opts.Models, Policies: opts.Policies,
		ContextBuilders: opts.ContextBuilders, Observers: opts.Observers,
		Logf: opts.Logf, ShutdownTimeout: opts.ShutdownTimeout,
	}, nil, nil, true)
	if err != nil {
		writer.Close()
		return err
	}
	served.leaser = l
	l.served = served
	// The worker capabilities (section 3.3, revision 1.4) are negotiated with the runtime only
	// and are never part of a run's capabilities; announcement lists them itself.
	l.offered = slices.DeleteFunc(slices.Clone(offered), func(name string) bool {
		return name == CapPolicies || name == CapDurableLeases || name == CapProvide || name == CapArtifacts
	})
	if l.offered == nil {
		l.offered = []string{}
	}
	h.lease = l
	l.ctx, l.cancel = context.WithCancel(h.owner.ctx)
	if err := l.announce(ctx); err != nil {
		l.cancel()
		writer.Close()
		served.Close()
		h.lease = nil
		return err
	}
	go l.run()
	return nil
}

// capabilities are those of the announcements: the protocol capabilities, then the worker
// capabilities (section 3.3, revision 1.4). durable_leases: the lease loop keeps the work of a
// lease through transport failures until the lease would have expired (heldLease.send and
// heldLease.renew), so the runtime may restore the lease of a call that is not idempotent after
// it restarts. policies, when the worker serves policies or Capabilities lists it; provide and
// artifacts, when Capabilities is nil or lists them, and provide also whenever the worker has
// what only provide permits.
func (l *leaser) capabilities() []string {
	announced := append(append([]string{}, l.offered...), CapDurableLeases)
	l.served.handlersMu.RLock()
	policies := l.policies || len(l.served.policies) > 0
	provide := l.provide || !servedProvision(l.served.controllers, l.served.models, l.served.contextBuilders, l.served.observers).Empty()
	l.served.handlersMu.RUnlock()
	if policies {
		announced = append(announced, CapPolicies)
	}
	if provide {
		announced = append(announced, CapProvide)
	}
	if l.artifacts {
		announced = append(announced, CapArtifacts)
	}
	return announced
}

// announcement is the body of an announcement: with policies, the policies (an empty list
// withdraws those in effect), and with provide, the members of the worker capability provide.
func (l *leaser) announcement(capabilities []string, policies, provide bool) ([]byte, error) {
	provides := l.served.provides(policies, provide)
	if _, listed := provides["policies"]; policies && !listed {
		provides["policies"] = []NamedItem{}
	}
	return encodeBody(map[string]any{
		"protocol":     map[string]int{"min": ProtocolVersion, "max": ProtocolVersion},
		"worker":       l.host,
		"capabilities": capabilities,
		"provides":     provides,
	})
}

// announce announces the remote worker and records the runtime's answer as the client's hello
// (section 11.6). The first announcement leaves out the members that worker capabilities permit:
// provides.policies (policies) and, with provide (revision 1.4), the capabilities of controller
// items, the features of model items, the context builders and the observers. When the response
// lists such a capability, the worker announces again with them. Until the second announcement
// is answered, and when the runtime does not list the capability, the worker answers a request
// that needs it unsupported_capability; a second announcement refused with invalid_message at
// one of those members is followed by a plain one, and the worker keeps the plain set.
func (l *leaser) announce(ctx context.Context) error {
	l.announceMu.Lock()
	defer l.announceMu.Unlock()
	capabilities := l.capabilities()
	plain, err := l.announcement(capabilities, false, false)
	if err != nil {
		return err
	}
	result, err := l.announceOnce(ctx, plain)
	if err != nil {
		return err
	}
	served := l.served
	served.handlersMu.RLock()
	servesPolicies := len(served.policies) > 0
	hasMembers := !servedProvision(served.controllers, served.models, served.contextBuilders, served.observers).Empty()
	served.handlersMu.RUnlock()
	policies := slices.Contains(capabilities, CapPolicies) && slices.Contains(result.Capabilities, CapPolicies)
	provide := slices.Contains(capabilities, CapProvide) && slices.Contains(result.Capabilities, CapProvide)
	artifacts := slices.Contains(capabilities, CapArtifacts) && slices.Contains(result.Capabilities, CapArtifacts)
	withPolicies := policies && (servesPolicies || l.policiesAnnounced)
	withMembers := provide && (hasMembers || l.membersAnnounced)
	if withPolicies || withMembers {
		full, err := l.announcement(capabilities, withPolicies, withMembers)
		if err != nil {
			return err
		}
		second, err := l.announceOnce(ctx, full)
		var failure *Error
		switch {
		case err == nil:
			result = second
		case errors.As(err, &failure) && failure.Code == CodeInvalidMessage && strings.HasPrefix(fmt.Sprint(failure.Data["path"]), "/provides"):
			// The runtime listed the capabilities but does not take their members: the plain
			// announcement again, whose set the worker keeps.
			l.h.logf("reins: the runtime refused the members of the remote worker %s that its worker capabilities permit: %v", l.worker, failure)
			if result, err = l.announceOnce(ctx, plain); err != nil {
				return err
			}
			withPolicies, withMembers = false, false
		default:
			return err
		}
	}
	l.policiesAnnounced = withPolicies && servesPolicies
	l.membersAnnounced = withMembers && hasMembers
	served.policiesListed.Store(withPolicies)
	served.provideListed.Store(withMembers || (provide && !hasMembers))
	served.artifactsListed.Store(artifacts)
	served.handlersMu.Lock()
	served.declared = map[string][]string{}
	if withMembers {
		for _, item := range servedProvision(served.controllers, nil, nil, nil).Controllers {
			served.declared[item.Name] = item.Capabilities
		}
	}
	served.handlersMu.Unlock()
	c := l.h.owner
	c.mu.Lock()
	c.hello = result
	c.negotiated = negotiate(l.offered, result.Capabilities)
	c.mu.Unlock()
	return nil
}

// update changes what the remote worker serves and announces again (Client.Update). When the
// announcement fails, the handlers are restored and announced again.
func (l *leaser) update(ctx context.Context, add Handlers, withdraw Withdrawal) (ProvidedNames, error) {
	undo := l.served.change(add, withdraw)
	if err := l.announce(ctx); err != nil {
		undo()
		if again := l.announce(ctx); again != nil {
			l.h.logf("reins: announcing the remote worker %s again after a failed update: %v", l.worker, again)
		}
		return ProvidedNames{}, err
	}
	return l.served.providedNames(l.served.policiesListed.Load(), l.served.provideListed.Load()), nil
}

// announceOnce sends one announcement and returns the runtime's answer.
func (l *leaser) announceOnce(ctx context.Context, announcement []byte) (HelloResult, error) {
	request := httpRequest{method: http.MethodPost, path: l.path + "/hello", body: announcement}
	answer, err := l.h.send(ctx, request)
	if err != nil {
		return HelloResult{}, err
	}
	if answer.status != http.StatusOK {
		return HelloResult{}, transportError("POST "+request.path, "HTTP %d is not an answer of announce", answer.status)
	}
	body, err := l.h.result("POST "+request.path, schema.Def("host.schema.json", "HostHelloResult"), answer)
	if err != nil {
		return HelloResult{}, err
	}
	var result HelloResult
	if err := json.Unmarshal(body, &result); err != nil {
		return HelloResult{}, invalid(err)
	}
	if result.Protocol != ProtocolVersion {
		return HelloResult{}, &Error{Code: CodeUnsupportedVersion, Message: fmt.Sprintf("the runtime chose protocol version %d for the remote worker", result.Protocol)}
	}
	return result, nil
}

// run is the lease loop: one long poll at a time, while fewer than Leases requests are held.
func (l *leaser) run() {
	defer close(l.loop)
	backoff := 50 * time.Millisecond
	failingSince := time.Time{}
	for {
		select {
		case l.slots <- struct{}{}:
		case <-l.ctx.Done():
			return
		}
		leased, err := l.leaseOne()
		if err == nil {
			backoff, failingSince = 50*time.Millisecond, time.Time{}
			if !leased {
				<-l.slots
			}
			continue
		}
		<-l.slots
		if l.ctx.Err() != nil {
			return
		}
		var failure *Error
		if errors.As(err, &failure) && failure.Code == CodeConflict && failure.Data["reason"] == "hello_required" {
			// The runtime restarted, or forgot the announcement: announce again (section 11.6).
			ctx, cancel := context.WithTimeout(l.ctx, l.h.opts.RequestTimeout)
			err = l.announce(ctx)
			cancel()
			if err == nil {
				l.h.logf("reins: announced the remote worker %s again", l.worker)
				continue
			}
		}
		if failingSince.IsZero() {
			failingSince = time.Now()
		}
		if time.Since(failingSince) > l.h.opts.ReconnectTimeout {
			l.h.logf("reins: the lease loop of the remote worker %s keeps failing: %v", l.worker, err)
			failingSince = time.Now()
		}
		if sleepCtx(l.ctx, backoff) != nil {
			return
		}
		backoff *= 2
		if backoff > 2*time.Second {
			backoff = 2 * time.Second
		}
	}
}

// leaseOne asks for one request and starts handling it. It reports whether it got one.
func (l *leaser) leaseOne() (bool, error) {
	request := httpRequest{
		method: http.MethodPost, path: l.path + "/lease", body: []byte(`{"wait_ms":30000}`),
		wait: 30 * time.Second, waiting: true,
	}
	answer, err := l.h.send(l.ctx, request)
	if err != nil {
		return false, err
	}
	if answer.status == http.StatusNoContent {
		if delay, ok := retryAfter(answer.header); ok {
			_ = sleepCtx(l.ctx, delay)
		}
		return false, nil
	}
	lease, err := l.h.resultMessage("POST "+request.path, schema.Def("adapter.schema.json", "Lease"), answer)
	if err != nil {
		l.h.logf("reins: %v", err)
		return false, err
	}
	// The lease's time counts from its answer (section 11.6), and a request can be large: its
	// members are taken from the answer parsed once, and the lease is held and renewed before
	// anything else reads the request, so that reading it never delays the first renewal past
	// half of the lease (see renew).
	leaseID, _ := lease["lease"].(string)
	expires, _ := lease["expires_in_ms"].(json.Number)
	expiresMS, err := expires.Int64()
	if err != nil {
		return false, invalid(err)
	}
	expiresIn := time.Duration(expiresMS) * time.Millisecond
	message, _ := lease["request"].(map[string]any)
	id, _ := message["id"].(string)
	run, _ := message["run"].(string)
	var parseErr error
	if id == "" {
		parseErr = fmt.Errorf("the leased request has no id")
	}
	ctx, cancel := context.WithCancel(l.ctx)
	held := &heldLease{
		l: l, lease: leaseID, request: id, key: requestKey{run, id}, ctx: ctx, cancel: cancel,
		wake: make(chan struct{}, 1), expires: answer.received.Add(expiresIn),
	}
	l.mu.Lock()
	previous := l.requests[held.key]
	l.leases[held.lease] = held
	l.requests[held.key] = held
	l.mu.Unlock()
	if previous != nil {
		// The request was leased again (its earlier lease expired here unnoticed): the earlier
		// handler stops, and its reply would be late anyway.
		previous.end(false)
	}
	l.posts.Add(2)
	go held.post()
	go held.renew(expiresIn, answer.received)
	// The handlers decode the request as the runtime sent it.
	var raw struct {
		Request json.RawMessage `json:"request"`
	}
	if parseErr == nil {
		parseErr = json.Unmarshal(answer.body, &raw)
	}
	if parseErr != nil {
		// The lease carries a request this client cannot read: it is answered with the error.
		line, err := encodeLine(errorReplyMessage{V: ProtocolVersion, ID: held.lease, Error: invalid(parseErr)})
		if err == nil {
			l.route(bytes.TrimSuffix(line, []byte{'\n'}))
		}
		return true, nil
	}
	opValue, hasOp := message["op"]
	op, _ := opValue.(string)
	// Handled under the lease ID, so that two runs' requests with the same id stay apart; the
	// handlers see the request's own id.
	l.served.request(message, raw.Request, held.lease, op, hasOp)
	return true, nil
}

// leaseWriter receives what the served half writes.
type leaseWriter struct{ l *leaser }

func (w leaseWriter) Write(data []byte) (int, error) {
	l := w.l
	l.mu.Lock()
	buffer := append(l.tail, data...)
	l.tail = nil
	var lines [][]byte
	for {
		index := bytes.IndexByte(buffer, '\n')
		if index < 0 {
			break
		}
		lines = append(lines, buffer[:index])
		buffer = buffer[index+1:]
	}
	if len(buffer) > 0 {
		l.tail = append([]byte(nil), buffer...)
	}
	l.mu.Unlock()
	for _, line := range lines {
		l.route(line)
	}
	return len(data), nil
}

// route hands a message of the served half to the lease of its request.
func (l *leaser) route(line []byte) {
	message, err := jsonx.ParseMessage(line)
	if err != nil {
		l.h.logf("reins: the served handlers wrote a line that is not a message: %v", err)
		return
	}
	id, _ := message["id"].(string)
	_, delta := message["delta"]
	l.mu.Lock()
	held := l.leases[id]
	l.mu.Unlock()
	if held == nil {
		l.h.logf("reins: dropped a message for %q, whose lease is over", id)
		return
	}
	held.mu.Lock()
	if held.ended || held.replied {
		held.mu.Unlock()
		return
	}
	dropping := false
	if delta {
		// While the runtime does not take the deltas, the backlog stays bounded: the oldest
		// waiting deltas make room for this one. Only deltas wait before the reply, which ends
		// what is routed.
		dropped := false
		for len(held.queue) > 0 && (len(held.queue) >= maxWaitingDeltas || held.deltaBytes+len(line) > maxWaitingDeltaBytes) {
			held.deltaBytes -= len(held.queue[0].line)
			held.queue[0] = leaseStep{}
			held.queue = held.queue[1:]
			dropped = true
		}
		if dropped && !held.dropping {
			held.dropping, dropping = true, true
		}
		held.deltaBytes += len(line)
	} else {
		held.replied = true
	}
	held.queue = append(held.queue, leaseStep{line: append([]byte(nil), line...), delta: delta})
	held.mu.Unlock()
	if dropping {
		l.h.logf("reins: the runtime does not take the deltas of %s: the oldest waiting deltas are dropped (at most %d deltas or %d bytes wait)",
			held.request, maxWaitingDeltas, maxWaitingDeltaBytes)
	}
	select {
	case held.wake <- struct{}{}:
	default:
	}
}

// end stops working on the lease. With cancelled, the handler is told to stop: its request
// was closed, or its lease is lost.
func (held *heldLease) end(answered bool) {
	held.mu.Lock()
	if held.ended {
		held.mu.Unlock()
		return
	}
	held.ended = true
	replied := held.replied
	held.queue, held.deltaBytes = nil, 0
	held.mu.Unlock()
	held.cancel()
	l := held.l
	l.mu.Lock()
	if l.leases[held.lease] == held {
		delete(l.leases, held.lease)
	}
	if l.requests[held.key] == held {
		delete(l.requests, held.key)
	}
	l.mu.Unlock()
	if !answered && !replied {
		l.served.cancelInbound(held.lease)
	}
	select {
	case <-l.slots:
	default:
	}
}

// post sends the deltas and then the reply, in order.
func (held *heldLease) post() {
	defer held.l.posts.Done()
	for {
		held.mu.Lock()
		if len(held.queue) == 0 {
			held.mu.Unlock()
			select {
			case <-held.wake:
				continue
			case <-held.ctx.Done():
				return
			}
		}
		next := held.queue[0]
		held.queue[0] = leaseStep{}
		held.queue = held.queue[1:]
		if next.delta {
			held.deltaBytes -= len(next.line)
		}
		held.mu.Unlock()
		if held.send(next.line, next.delta) {
			return
		}
	}
}

// send posts one message, a delta or the reply, and reports whether the lease is over.
func (held *heldLease) send(message []byte, isDelta bool) bool {
	l := held.l
	step := "/reply"
	if isDelta {
		step = "/delta"
	}
	body, err := withID(message, held.request)
	if err != nil {
		l.h.logf("reins: the %s of %s cannot be encoded: %v", step[1:], held.request, err)
		if !isDelta {
			held.end(false)
			return true
		}
		return false
	}
	request := httpRequest{method: http.MethodPost, path: l.path + "/leases/" + segment(held.lease) + step, body: body}
	var retry retryDelay
	for {
		answer, err := l.h.send(held.ctx, request)
		if err == nil {
			if _, err := l.h.result("POST "+request.path, schema.Def("common.schema.json", "Empty"), answer); err != nil {
				l.h.logf("reins: %v", err)
			}
			if !isDelta {
				held.end(true)
				return true
			}
			held.mu.Lock()
			held.dropping = false
			held.mu.Unlock()
			return false
		}
		var failure *Error
		if errors.As(err, &failure) {
			if isDelta && failure.Code == CodeInvalidMessage {
				l.h.logf("reins: the runtime refused a delta of %s: %v", held.request, failure)
				return false
			}
			if failure.Code != CodeLeaseExpired || failure.Data["reason"] != "answered" {
				l.h.logf("reins: the %s of %s was not taken: %v", step[1:], held.request, failure)
			}
			// lease_expired (answered: an earlier attempt arrived), cancelled, deadline_exceeded,
			// or a reply the runtime examined and refused: either way the lease is over.
			held.end(!isDelta || failure.Code == CodeLeaseExpired && failure.Data["reason"] == "answered")
			return true
		}
		if held.ctx.Err() != nil {
			return true
		}
		// A delta or a reply whose answer was lost is sent again, with a growing delay, until
		// the lease would have expired by its last renewal (section 11.6, durable_leases); the
		// next step waits for this one, so deltas stay in order.
		held.mu.Lock()
		left := time.Until(held.expires)
		held.mu.Unlock()
		if left <= 0 {
			if isDelta {
				l.h.logf("reins: a delta of %s was lost: %v", held.request, err)
				return false
			}
			l.h.logf("reins: the reply to %s could not be delivered before its lease expired: %v", held.request, err)
			held.end(true)
			return true
		}
		if sleepCtx(held.ctx, retry.next(left)) != nil {
			return true
		}
	}
}

// CapDurableLeases is the worker capability durable_leases (revision 1.4): a remote worker
// that lists it in its announcement keeps the work of a lease when a renewal, a delta or the
// reply fails with a transport error, and keeps trying with a growing delay until the lease
// would have expired, so that a lease of a call of a tool that is not idempotent survives a
// restart of the runtime (section 11.6). ConnectHTTP lists it whenever it serves; it is never
// part of a connection's Capabilities.
const CapDurableLeases = "durable_leases"

// Delays between the attempts of a lease step that failed with a transport error: 50 ms,
// doubling up to 1 s, and never beyond the time the lease has left.
const (
	firstRetryDelay = 50 * time.Millisecond
	lastRetryDelay  = time.Second
)

// retryDelay is the growing delay of a lease step's attempts.
type retryDelay struct{ delay time.Duration }

// next is the delay before the next attempt, when left is what the lease has left.
func (r *retryDelay) next(left time.Duration) time.Duration {
	if r.delay == 0 {
		r.delay = firstRetryDelay
	} else {
		r.delay = min(2*r.delay, lastRetryDelay)
	}
	return max(min(r.delay, left), time.Millisecond)
}

// minRenewWait is the shortest time between two renewals of a lease: a runtime that answers
// with a tiny expires_in_ms does not make the worker renew in a tight loop.
const minRenewWait = 100 * time.Millisecond

// minRenewTimeout is the least time a renewal may take; beyond it, a renewal is bounded by the
// lease's expiry rather than by RequestTimeout.
const minRenewTimeout = time.Second

// renewWait is when to renew a lease that expires in expiresIn: when half of its time is left,
// but not sooner than minRenewWait.
func renewWait(expiresIn time.Duration) time.Duration {
	return max(expiresIn/2, minRenewWait)
}

// renew renews the lease when half of its time is left, until the lease is over. Its time
// counts from the answer that granted it (received) or renewed it last: the first renewal is
// due half a lease after the lease's answer arrived, and at once if reading a large request
// took longer than that. A renewal that fails because the request was closed stops the
// handler; one that has no answer by the time the lease expires (or within minRenewTimeout)
// is a transport failure.
func (held *heldLease) renew(expiresIn time.Duration, received time.Time) {
	l := held.l
	defer l.posts.Done()
	wait := max(renewWait(expiresIn)-time.Since(received), 0)
	var retry retryDelay
	for {
		if sleepCtx(held.ctx, wait) != nil {
			return
		}
		request := httpRequest{method: http.MethodPost, path: l.path + "/leases/" + segment(held.lease) + "/renew", body: []byte("{}")}
		held.mu.Lock()
		bound := max(time.Until(held.expires), minRenewTimeout)
		held.mu.Unlock()
		ctx, cancel := context.WithTimeout(held.ctx, bound)
		answer, err := l.h.send(ctx, request)
		cancel()
		if err == nil {
			body, err := l.h.result("POST "+request.path, schema.Def("adapter.schema.json", "LeaseRenewal"), answer)
			if err == nil {
				var renewal struct {
					ExpiresInMS int64 `json:"expires_in_ms"`
				}
				if json.Unmarshal(body, &renewal) == nil && renewal.ExpiresInMS > 0 {
					expiresIn = time.Duration(renewal.ExpiresInMS) * time.Millisecond
					held.mu.Lock()
					held.expires = answer.received.Add(expiresIn)
					held.mu.Unlock()
					wait = renewWait(expiresIn)
					retry = retryDelay{}
					continue
				}
			}
		}
		if held.ctx.Err() != nil {
			return
		}
		var failure *Error
		if errors.As(err, &failure) {
			// cancelled, deadline_exceeded or lease_expired: the request is closed for this
			// worker (section 11.6). The handler stops; nothing more is sent.
			held.mu.Lock()
			replied := held.replied
			held.mu.Unlock()
			if !replied {
				held.end(false)
			}
			return
		}
		held.mu.Lock()
		left := time.Until(held.expires)
		held.mu.Unlock()
		if left <= 0 {
			held.mu.Lock()
			replied := held.replied
			held.mu.Unlock()
			if !replied {
				held.end(false)
			}
			return
		}
		// A transport failure (the runtime may be restarting): the work is kept, and the
		// renewal tried again with a growing delay until the lease would have expired.
		wait = retry.next(left)
	}
}

// stop ends the lease loop and the served handlers. Requests in flight are not answered: their
// leases expire, and the runtime treats them as unanswered (section 11.6).
func (l *leaser) stop(timeout time.Duration) error {
	l.cancel()
	<-l.loop
	l.mu.Lock()
	held := make([]*heldLease, 0, len(l.leases))
	for _, lease := range l.leases {
		held = append(held, lease)
	}
	l.mu.Unlock()
	for _, lease := range held {
		lease.cancel()
	}
	l.posts.Wait()
	l.feed.Close()
	return l.served.Close()
}

// withID is message with its id replaced by id: the served half answers under the lease ID, and
// the runtime expects the id of the leased request (section 11.6). The other members are kept
// as they are.
func withID(message []byte, id string) ([]byte, error) {
	var members map[string]json.RawMessage
	if err := json.Unmarshal(message, &members); err != nil {
		return nil, err
	}
	encoded, err := json.Marshal(id)
	if err != nil {
		return nil, err
	}
	members["id"] = encoded
	return encodeBody(members)
}
