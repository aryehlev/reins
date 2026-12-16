package reins

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"sync"
	"time"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
	"github.com/aryehlev/reins/bindings/go/internal/schema"
)

// sseStream is a subscription over HTTP: an event stream (protocol section 11.5) that is
// reconnected with Last-Event-ID until the run's final event, Unsubscribe, or a failure.
type sseStream struct {
	h      *httpConn
	sub    *Subscription
	id     string
	run    string
	ctx    context.Context
	cancel context.CancelFunc

	mu   sync.Mutex
	last int64 // seq of the last durable event pushed
}

// eventNames are the final durable events: the stream ends after one of them.
var finalEvents = map[string]bool{"run.completed": true, "run.failed": true, "run.cancelled": true}

// subscribe opens an event stream and starts the subscription on it. It returns once the
// runtime answered the first request: with 200 the subscription is live.
func (h *httpConn) subscribe(ctx context.Context, sub *Subscription, params map[string]any) error {
	run, _ := params["run"].(string)
	after, err := queryInteger(params["after"])
	if err != nil {
		return &Error{Code: CodeInvalidMessage, Message: "after: " + err.Error(), Data: map[string]any{"path": "/after"}}
	}
	cursor, _ := strconv.ParseInt(after, 10, 64)
	streamCtx, cancel := context.WithCancel(h.owner.ctx)
	stream := &sseStream{h: h, sub: sub, run: run, ctx: streamCtx, cancel: cancel, last: cursor}
	stop := context.AfterFunc(ctx, cancel)
	response, err := stream.open(false)
	if !stop() {
		if response != nil {
			response.close()
		}
		cancel()
		if ctx.Err() != nil {
			return ctx.Err()
		}
		return err
	}
	if err != nil {
		cancel()
		return err
	}
	h.mu.Lock()
	h.nextSub++
	stream.id = "sse-" + strconv.FormatUint(h.nextSub, 10)
	h.mu.Unlock()
	c := h.owner
	c.mu.Lock()
	if c.err != nil {
		c.mu.Unlock()
		response.close()
		cancel()
		return c.err
	}
	c.subs[stream.id] = sub
	h.mu.Lock()
	if h.streams == nil {
		h.streams = map[string]*sseStream{}
	}
	h.streams[stream.id] = stream
	h.mu.Unlock()
	sub.start(stream.id)
	c.mu.Unlock()
	go stream.follow(response)
	return nil
}

// maxEndedStreams is how many ended event streams a client remembers, as many as the reference
// runtime remembers ended subscriptions of a pipe.
const maxEndedStreams = 4096

// unsubscribe closes an event stream of this client (Unsubscribe over HTTP is local: closing
// the stream ends the runtime's subscription). A stream that already ended, or was
// unsubscribed, is not unknown: unsubscribing it succeeds and does nothing, as the runtime
// answers on a pipe (section 8.5), for the last maxEndedStreams of them.
func (h *httpConn) unsubscribe(id string) error {
	h.mu.Lock()
	stream := h.streams[id]
	_, ended := h.ended[id]
	if stream != nil {
		delete(h.streams, id)
		h.rememberEnded(id)
	}
	h.mu.Unlock()
	if stream == nil {
		if ended {
			return nil
		}
		return &Error{Code: CodeNotFound, Message: fmt.Sprintf("no subscription %q is open on this client", id), Data: map[string]any{"sub": id}}
	}
	stream.cancel()
	return nil
}

// rememberEnded records that the stream id is over. h.mu must be held.
func (h *httpConn) rememberEnded(id string) {
	if _, known := h.ended[id]; known {
		return
	}
	if h.ended == nil {
		h.ended = map[string]struct{}{}
	}
	if len(h.endedOrder) == maxEndedStreams {
		delete(h.ended, h.endedOrder[0])
		h.endedOrder = h.endedOrder[1:]
	}
	h.ended[id] = struct{}{}
	h.endedOrder = append(h.endedOrder, id)
}

func (s *sseStream) forget() {
	s.h.mu.Lock()
	if s.h.streams[s.id] == s {
		delete(s.h.streams, s.id)
		s.h.rememberEnded(s.id)
	}
	s.h.mu.Unlock()
	s.h.owner.dropSubscription(s.id, s.sub)
	s.cancel()
}

// streamResponse is an open event stream and the cancellation of its request.
type streamResponse struct {
	*http.Response
	cancel context.CancelFunc
}

func (r *streamResponse) close() {
	r.cancel()
	r.Body.Close()
}

// open sends the GET of the stream: the first one with the query parameter after, a
// reconnection with Last-Event-ID. A 200 answer that is not an event stream, or an error
// status, is returned as an error. The answer must arrive within RequestTimeout.
func (s *sseStream) open(reconnect bool) (*streamResponse, error) {
	s.mu.Lock()
	last := s.last
	s.mu.Unlock()
	request := httpRequest{method: http.MethodGet, path: "/v1/runs/" + segment(s.run) + "/events", accept: "text/event-stream"}
	if reconnect {
		request.header = map[string]string{"Last-Event-ID": strconv.FormatInt(last, 10)}
	} else {
		request.query = [][2]string{{"after", strconv.FormatInt(last, 10)}}
	}
	what := "GET " + request.path + " (event stream)"
	ctx, cancel := context.WithCancel(s.ctx)
	req, err := s.h.newRequest(ctx, request)
	if err != nil {
		cancel()
		return nil, transportError(what, "the request cannot be made: %v", err)
	}
	timer := time.AfterFunc(s.h.opts.RequestTimeout, cancel)
	response, err := s.h.client.Do(req)
	if !timer.Stop() && err == nil {
		response.Body.Close()
		err = context.DeadlineExceeded
	}
	if err != nil {
		cancel()
		if s.h.owner.ctx.Err() != nil {
			return nil, s.h.owner.closedErr()
		}
		return nil, transportError(what, "%v", unwrapURLError(err))
	}
	if response.StatusCode == http.StatusOK && mediaType(response.Header.Get("Content-Type")) == "text/event-stream" {
		return &streamResponse{Response: response, cancel: cancel}, nil
	}
	body, readErr := io.ReadAll(io.LimitReader(response.Body, jsonx.MaxLine+1))
	response.Body.Close()
	cancel()
	if readErr != nil {
		return nil, transportError(what, "%v", readErr)
	}
	answer := httpAnswer{status: response.StatusCode, header: response.Header, body: body}
	if err := s.h.classify(what, answer); err != nil {
		return nil, err
	}
	return nil, transportError(what, "HTTP %d of type %q is not an event stream", response.StatusCode, response.Header.Get("Content-Type"))
}

// follow reads the stream and reconnects it until the subscription is over.
func (s *sseStream) follow(response *streamResponse) {
	defer s.forget()
	delay := time.Second
	failingSince := time.Time{}
	for {
		outcome := s.read(response)
		if outcome.retry > 0 {
			delay = outcome.retry
		}
		switch {
		case outcome.done:
			return
		case s.ctx.Err() != nil:
			return
		case outcome.err != nil:
			s.sub.finish(outcome.err, false)
			return
		}
		if outcome.received {
			failingSince = time.Time{}
		}
		if outcome.clean && !outcome.received {
			// A stream that closed at once without an event: either the run already ended and
			// every durable event was delivered (section 11.5), or the server shed the stream.
			ended, err := s.checkEnded()
			if err == nil && ended {
				s.sub.finish(nil, true)
				return
			}
		}
		for {
			if failingSince.IsZero() {
				failingSince = time.Now()
			}
			if sleepCtx(s.ctx, delay) != nil {
				return
			}
			next, err := s.open(true)
			if err == nil {
				response = next
				break
			}
			if s.ctx.Err() != nil {
				return
			}
			if !errors.Is(err, ErrTransport) {
				s.sub.finish(err, false)
				return
			}
			if time.Since(failingSince) > s.h.opts.ReconnectTimeout {
				s.sub.finish(fmt.Errorf("the event stream of %s could not be reconnected within %s: %w", s.run, s.h.opts.ReconnectTimeout, err), false)
				return
			}
			s.h.logf("reins: reconnecting the event stream of %s failed: %v", s.run, err)
		}
	}
}

// checkEnded asks events whether the run is in a final state with no durable event after the
// last one delivered.
func (s *sseStream) checkEnded() (bool, error) {
	s.mu.Lock()
	last := s.last
	s.mu.Unlock()
	ctx, cancel := context.WithTimeout(s.ctx, s.h.opts.RequestTimeout)
	defer cancel()
	var page EventsPage
	err := s.h.do(ctx, "events", map[string]any{"run": s.run, "after": json.Number(strconv.FormatInt(last, 10)), "limit": json.Number("1")}, &page, nil)
	if err != nil {
		return false, err
	}
	return page.Done && len(page.Events) == 0, nil
}

// streamOutcome is how one response of the stream ended.
type streamOutcome struct {
	done     bool          // the subscription is over (final event, invalid message)
	err      error         // the subscription fails with it
	clean    bool          // the server closed the stream
	received bool          // at least one message arrived
	retry    time.Duration // the last retry: field or Retry-After
}

// read handles one response until it ends.
func (s *sseStream) read(response *streamResponse) (outcome streamOutcome) {
	defer response.close()
	if delay, ok := retryAfter(response.Header); ok {
		outcome.retry = delay
	}
	// A stream silent for longer than the idle timeout is dead (section 11.5).
	idle := time.AfterFunc(s.h.opts.StreamIdleTimeout, response.cancel)
	defer idle.Stop()
	reader := bufio.NewReaderSize(response.Body, 64<<10)
	var id, event string
	var hasID bool
	var data bytes.Buffer
	var hasData bool
	for {
		line, err := readStreamLine(reader)
		if errors.Is(err, errLineTooLong) {
			// The server would send the same message again after a reconnection.
			outcome.err = &Error{Code: CodeInvalidMessage, Message: fmt.Sprintf("a line of the event stream of %s is longer than %d bytes", s.run, jsonx.MaxLine)}
			return outcome
		}
		if err != nil && len(line) == 0 {
			if errors.Is(err, io.EOF) {
				outcome.clean = true
			}
			return outcome
		}
		idle.Reset(s.h.opts.StreamIdleTimeout)
		switch {
		case len(line) == 0:
			if hasData {
				outcome.received = true
				if done, failure := s.dispatch(id, hasID, event, data.Bytes()); done || failure != nil {
					outcome.done, outcome.err = done, failure
					return outcome
				}
			}
			id, event, hasID, hasData = "", "", false, false
			data.Reset()
		case line[0] == ':':
		default:
			field, value, _ := bytes.Cut(line, []byte{':'})
			value = bytes.TrimPrefix(value, []byte{' '})
			switch string(field) {
			case "id":
				id, hasID = string(value), true
			case "event":
				event = string(value)
			case "data":
				if data.Len()+len(value)+1 > jsonx.MaxLine {
					// One event is at most one line of JSON (section 11.5): data lines that add up
					// to more are not buffered without bound.
					outcome.err = &Error{Code: CodeInvalidMessage, Message: fmt.Sprintf("an event of the stream of %s is longer than %d bytes", s.run, jsonx.MaxLine)}
					return outcome
				}
				if hasData {
					data.WriteByte('\n')
				}
				data.Write(value)
				hasData = true
			case "retry":
				if ms, err := strconv.ParseUint(string(value), 10, 31); err == nil {
					outcome.retry = time.Duration(ms) * time.Millisecond
				}
			}
		}
		if err != nil {
			if errors.Is(err, io.EOF) {
				outcome.clean = true
			}
			return outcome
		}
	}
}

// readStreamLine reads one line of an event stream without its line end. A line longer than any
// message fails with errLineTooLong as soon as that is known, before the rest of it is read.
func readStreamLine(reader *bufio.Reader) ([]byte, error) {
	var line []byte
	for {
		chunk, err := reader.ReadSlice('\n')
		if len(line)+len(chunk) > jsonx.MaxLine+len("data: \r\n") {
			return nil, errLineTooLong
		}
		line = append(line, chunk...)
		if errors.Is(err, bufio.ErrBufferFull) {
			continue
		}
		line = bytes.TrimSuffix(line, []byte{'\n'})
		line = bytes.TrimSuffix(line, []byte{'\r'})
		return line, err
	}
}

// dispatch checks one message and pushes its event. done is true after the final event; a
// failure ends the subscription.
func (s *sseStream) dispatch(id string, hasID bool, eventType string, data []byte) (done bool, failure error) {
	invalidMessage := func(format string, args ...any) error {
		return &Error{Code: CodeInvalidMessage, Message: "an event of the stream of " + s.run + " " + fmt.Sprintf(format, args...)}
	}
	message, err := jsonx.ParseMessage(data)
	if err != nil {
		return false, invalidMessage("is not a JSON object: %v", err)
	}
	notification := map[string]any{"v": json.Number("1"), "op": "event", "sub": "sse", "event": message}
	if err := s.h.validator.Validate(schema.Def("host.schema.json", "EventNotification"), notification); err != nil {
		return false, invalid(fmt.Errorf("an event of the stream of %s does not validate: %w", s.run, err))
	}
	var event Event
	if err := json.Unmarshal(data, &event); err != nil {
		return false, invalidMessage("cannot be decoded: %v", err)
	}
	if event.Type != eventType {
		return false, invalidMessage("has the type %q but the message names %q", event.Type, eventType)
	}
	if event.Run != s.run {
		return false, invalidMessage("belongs to the run %q", event.Run)
	}
	if event.Ephemeral {
		if hasID {
			return false, invalidMessage("is ephemeral but carries the id %q", id)
		}
		s.sub.push(event, len(data))
		return false, nil
	}
	if !hasID || id != strconv.FormatInt(event.Seq, 10) {
		return false, invalidMessage("has seq %d but the message id %q", event.Seq, id)
	}
	s.mu.Lock()
	last := s.last
	duplicate := event.Seq <= last
	if !duplicate && event.Seq == last+1 {
		s.last = event.Seq
	}
	s.mu.Unlock()
	if duplicate {
		// Delivery is at least once across reconnections (section 11.5).
		return false, nil
	}
	if event.Seq != last+1 {
		// Durable events have no gaps (section 8.13): one was lost on the way.
		return false, invalidMessage("has seq %d, but the last durable event delivered has seq %d: the stream skipped durable events", event.Seq, last)
	}
	s.sub.push(event, len(data))
	if s.sub.isOverflowed() {
		// The consumer fell behind: this stream is closed, and the subscription opens another
		// one after the last event it holds once the consumer caught up.
		return true, nil
	}
	if finalEvents[event.Type] {
		s.sub.finish(nil, true)
		return true, nil
	}
	return false, nil
}
