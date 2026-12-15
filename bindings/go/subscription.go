package reins

import (
	"context"
	"sync"
	"time"
)

// MaxQueuedEphemeral is how many undelivered events a subscription holds before it drops
// ephemeral events (model.delta, tool.progress) that arrive. Durable events are never dropped:
// a subscription buffers them until the consumer reads them.
const MaxQueuedEphemeral = 1024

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
	queue    []Event
	finished bool
	ended    bool
	err      error
	dropped  int
	cursor   int64
	started  bool

	closeOnce sync.Once
	closeErr  error
}

func newSubscription(client *Client, run string, after int64) *Subscription {
	return &Subscription{
		client: client,
		run:    run,
		after:  after,
		cursor: after,
		events: make(chan Event),
		stop:   make(chan struct{}),
		wake:   make(chan struct{}, 1),
		closed: make(chan struct{}),
	}
}

// ID is the subscription ID the runtime assigned.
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
// Subscribe before any). Pass it to Subscribe or Events to continue without loss.
func (s *Subscription) Cursor() int64 {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.cursor
}

// Dropped is the number of ephemeral events dropped because the consumer fell behind.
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
	over := s.finished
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

// start begins delivery once the subscribe reply arrived.
func (s *Subscription) start(id string) {
	s.mu.Lock()
	s.id = id
	s.started = true
	s.mu.Unlock()
	go s.pump()
}

// push queues an event from the reader. It never blocks.
func (s *Subscription) push(event Event) {
	s.mu.Lock()
	if s.finished {
		s.mu.Unlock()
		return
	}
	if event.Ephemeral && len(s.queue) >= MaxQueuedEphemeral {
		s.dropped++
		s.mu.Unlock()
		return
	}
	s.queue = append(s.queue, event)
	s.mu.Unlock()
	s.signal()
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
			s.mu.Unlock()
			if finished {
				return
			}
			select {
			case <-s.wake:
				continue
			case <-s.stop:
				return
			}
		}
		event := s.queue[0]
		s.queue[0] = Event{}
		s.queue = s.queue[1:]
		s.mu.Unlock()
		select {
		case s.events <- event:
			if !event.Ephemeral {
				s.mu.Lock()
				if event.Seq > s.cursor {
					s.cursor = event.Seq
				}
				s.mu.Unlock()
			}
		case <-s.stop:
			return
		}
	}
}
