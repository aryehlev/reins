package reins

import (
	"context"
	"sync"
	"time"
)

// MaxQueuedEphemeral is how many undelivered events a subscription holds before it drops
// ephemeral events (model.delta, tool.progress) that arrive; it also drops them when they would
// exceed MaxQueuedBytes of undelivered ephemeral events.
const MaxQueuedEphemeral = 1024

// A subscription holds at most MaxQueuedEvents undelivered durable events, and at most
// MaxQueuedBytes of them (as they arrived on the wire; at least one event). Beyond either it
// unsubscribes and drops what arrives; once the consumer has read what it holds, it subscribes
// again after the last event it holds (ID then changes) and the runtime sends the dropped events
// again (section 8.5). A slow consumer thus loses no durable event, and a subscription never
// holds more than these bounds. The Python and TypeScript bindings use the same bounds.
const (
	MaxQueuedEvents = 4096
	MaxQueuedBytes  = 32 << 20
)

// Subscription streams the events of one run (section 8.5): every durable event after the
// cursor, in order, then live events, including ephemeral ones, until the run is in a final
// state. Read them from Events. The channel is closed when the subscription is over: after the
// last durable event of a finished run (Ended reports true and Err nil), after Close, or when
// the connection ended or a notification did not validate (Err says which).
type Subscription struct {
	client *Client
	run    string
	after  int64

	events chan Event
	stop   chan struct{}
	wake   chan struct{}
	closed chan struct{}

	mu       sync.Mutex
	id       string
	queue    []queued
	finished bool
	ended    bool
	err      error
	dropped  int
	cursor   int64
	started  bool

	// durable and bytes count the undelivered durable events and their size; ephemeralBytes the
	// size of the undelivered ephemeral ones.
	durable        int
	bytes          int
	ephemeralBytes int
	// resume is the seq of the last durable event queued: where a new subscription continues.
	resume int64
	// overflowed is set when the runtime's subscription was dropped because the queue was full;
	// the pump subscribes again once the consumer has read what is queued.
	overflowed bool
	// closing is set when Close begins.
	closing bool

	closeOnce sync.Once
	closeErr  error
}

// queued is an undelivered event and its size on the wire.
type queued struct {
	event Event
	size  int
}

func newSubscription(client *Client, run string, after int64) *Subscription {
	return &Subscription{
		client: client,
		run:    run,
		after:  after,
		cursor: after,
		resume: after,
		events: make(chan Event),
		stop:   make(chan struct{}),
		wake:   make(chan struct{}, 1),
		closed: make(chan struct{}),
	}
}

// ID is the subscription ID the runtime assigned. It changes when a consumer that fell behind
// makes the subscription subscribe again (see MaxQueuedEvents).
func (s *Subscription) ID() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.id
}

// Run is the run the subscription follows.
func (s *Subscription) Run() string { return s.run }

// Events delivers the events. It is closed when the subscription is over.
func (s *Subscription) Events() <-chan Event { return s.events }

// Done is closed when the Events channel has been closed.
func (s *Subscription) Done() <-chan struct{} { return s.closed }

// Ended reports whether the runtime ended the subscription because the run is in a final state
// and every durable event was delivered.
func (s *Subscription) Ended() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.ended
}

// Err is why the subscription is over: nil after the end of the run or Close; an error that
// wraps ErrClosed when the connection ended; an *Error when a notification was invalid.
func (s *Subscription) Err() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.err
}

// Cursor is the seq of the last durable event handed to the consumer (the cursor passed to
// Subscribe before any). Pass it to Subscribe or Events to continue without loss. An event
// counts once its handoff completed, which the subscription records right after the consumer
// received it: a call right after a receive may still return the seq before that event, never
// one after it. After Close returns, or once Events is closed, it no longer changes.
func (s *Subscription) Cursor() int64 {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.cursor
}

// Dropped is the number of ephemeral events dropped because the consumer fell behind. Durable
// events are never lost: see MaxQueuedEvents.
func (s *Subscription) Dropped() int {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.dropped
}

// Close ends the subscription: it unsubscribes, unless the subscription is already over, and
// closes the Events channel; undelivered events are discarded. It returns the error of
// unsubscribe, if any. It is safe to call from several goroutines: the first call unsubscribes
// and every call returns its outcome.
func (s *Subscription) Close() error {
	s.closeOnce.Do(func() { s.closeErr = s.close() })
	return s.closeErr
}

func (s *Subscription) close() error {
	s.mu.Lock()
	s.closing = true
	over := s.finished || s.overflowed
	id := s.id
	s.mu.Unlock()
	var err error
	if !over && id != "" {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		err = s.client.Unsubscribe(ctx, id)
		cancel()
		s.client.dropSubscription(id, s)
		if IsCode(err, CodeNotFound) {
			err = nil
		}
		if s.client.Err() != nil {
			err = nil
		}
	}
	s.mu.Lock()
	if !s.finished {
		s.finished = true
	}
	started := s.started
	s.mu.Unlock()
	close(s.stop)
	if started {
		<-s.closed
	}
	return err
}

// start begins delivery once the subscribe reply arrived; when the pump subscribes again after
// an overflow, it records the new ID. Called as the reply is read, before any notification of
// the new subscription.
func (s *Subscription) start(id string) {
	s.mu.Lock()
	s.id = id
	s.overflowed = false
	first := !s.started
	s.started = true
	s.mu.Unlock()
	if first {
		go s.pump()
	}
}

// push queues an event from the reader; size is the length of its notification line. It never
// blocks.
func (s *Subscription) push(event Event, size int) {
	s.mu.Lock()
	if s.finished {
		s.mu.Unlock()
		return
	}
	if s.overflowed {
		if event.Ephemeral {
			s.dropped++
		}
		s.mu.Unlock()
		return
	}
	switch {
	case event.Ephemeral:
		if len(s.queue) >= MaxQueuedEphemeral || (s.ephemeralBytes > 0 && s.ephemeralBytes+size > MaxQueuedBytes) {
			s.dropped++
			s.mu.Unlock()
			return
		}
		s.ephemeralBytes += size
	case s.durable > 0 && (s.durable >= MaxQueuedEvents || s.bytes+size > MaxQueuedBytes):
		// Stop the runtime's subscription: what it sends from now on is dropped, and sent again
		// after the pump subscribes again.
		s.overflowed = true
		id := s.id
		s.mu.Unlock()
		s.client.dropSubscription(id, s)
		go func() {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			_ = s.client.Unsubscribe(ctx, id)
		}()
		s.signal()
		return
	default:
		s.durable++
		s.bytes += size
		if event.Seq > s.resume {
			s.resume = event.Seq
		}
	}
	s.queue = append(s.queue, queued{event: event, size: size})
	s.mu.Unlock()
	s.signal()
}

// isOverflowed reports whether the subscription stopped taking events because its queue is full.
func (s *Subscription) isOverflowed() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.overflowed
}

// finish marks the subscription over; queued events are still delivered.
func (s *Subscription) finish(err error, ended bool) {
	s.mu.Lock()
	if s.finished {
		s.mu.Unlock()
		return
	}
	s.finished = true
	s.ended = ended
	s.err = err
	s.mu.Unlock()
	s.signal()
}

func (s *Subscription) signal() {
	select {
	case s.wake <- struct{}{}:
	default:
	}
}

func (s *Subscription) pump() {
	defer close(s.closed)
	defer close(s.events)
	for {
		s.mu.Lock()
		if len(s.queue) == 0 {
			finished := s.finished
			overflowed := s.overflowed
			s.mu.Unlock()
			if finished {
				return
			}
			if overflowed {
				s.resubscribe()
				continue
			}
			select {
			case <-s.wake:
				continue
			case <-s.stop:
				return
			}
		}
		item := s.queue[0]
		s.queue[0] = queued{}
		s.queue = s.queue[1:]
		if item.event.Ephemeral {
			s.ephemeralBytes -= item.size
		} else {
			s.durable--
			s.bytes -= item.size
		}
		s.mu.Unlock()
		select {
		case s.events <- item.event:
			if !item.event.Ephemeral {
				s.mu.Lock()
				if item.event.Seq > s.cursor {
					s.cursor = item.event.Seq
				}
				s.mu.Unlock()
			}
		case <-s.stop:
			return
		}
	}
}

// resubscribe subscribes again after the last durable event queued, once the consumer has read
// every queued event. The reply calls start with the new ID; a failure ends the subscription
// with it, and Close abandons the subscribe (the client then unsubscribes what it returns).
func (s *Subscription) resubscribe() {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() {
		select {
		case <-s.stop:
			cancel()
		case <-ctx.Done():
		}
	}()
	s.mu.Lock()
	after := s.resume
	s.mu.Unlock()
	err := s.client.do(ctx, "subscribe", map[string]any{"run": s.run, "after": after}, nil, s)
	s.mu.Lock()
	closing := s.closing
	id := s.id
	s.mu.Unlock()
	switch {
	case closing && err == nil:
		// Closed while subscribing again: the new subscription is not wanted.
		s.client.dropSubscription(id, s)
		unsubscribeCtx, done := context.WithTimeout(context.Background(), 5*time.Second)
		defer done()
		_ = s.client.Unsubscribe(unsubscribeCtx, id)
	case err != nil && !closing:
		s.finish(err, false)
	}
}
