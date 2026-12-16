package reins

import (
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"time"
)

// Task is what a run does (section 8.3).
type Task struct {
	// Goal is what to achieve, in words. When set, the controller input is Input's members
	// with "task" set to Goal, the convention of the built-in controllers; Input must then be
	// nil or encode to an object.
	Goal string
	// Input is the task input; its shape is defined by the controller. Without Goal it is sent
	// as it is (nil is null).
	Input any
	// Workspace is the workspace the run works on.
	Workspace *WorkspaceSpec
	// Controller overrides the name in the configuration's controller.
	Controller string
}

// ControllerInput is the input the controller receives.
func (t Task) ControllerInput() (json.RawMessage, error) {
	if t.Goal == "" {
		return raw(t.Input)
	}
	members := map[string]json.RawMessage{}
	if t.Input != nil {
		data, err := object(t.Input, "the input of a task with a goal")
		if err != nil {
			return nil, err
		}
		if err := json.Unmarshal(data, &members); err != nil {
			return nil, err
		}
	}
	goal, err := json.Marshal(t.Goal)
	if err != nil {
		return nil, err
	}
	members["task"] = goal
	return json.Marshal(members)
}

// MarshalJSON writes the wire form {"input", "workspace"?, "controller"?}.
func (t Task) MarshalJSON() ([]byte, error) {
	input, err := t.ControllerInput()
	if err != nil {
		return nil, err
	}
	return json.Marshal(struct {
		Input      json.RawMessage `json:"input"`
		Workspace  *WorkspaceSpec  `json:"workspace,omitempty"`
		Controller string          `json:"controller,omitempty"`
	}{input, t.Workspace, t.Controller})
}

// StartParams are the parameters of start.
type StartParams struct {
	Task   Task
	Config RunConfig
	// Run is the run ID to use. Empty means the runtime chooses one.
	Run string
}

// RunSnapshot is where a run stands.
type RunSnapshot struct {
	Run    string `json:"run"`
	Status Status `json:"status"`
	// Seq is the sequence number of the run's last durable event.
	Seq int64 `json:"seq"`
}

// EventsPage is the reply to events.
type EventsPage struct {
	// Events are durable events in seq order.
	Events []Event `json:"events"`
	// Next is the cursor for the next read.
	Next int64 `json:"next"`
	// Status is the run's status.
	Status Status `json:"status"`
	// Done is true when the run is in a final state and no durable event follows Next.
	Done bool `json:"done"`
}

// SignalReceipt is the reply to signal.
type SignalReceipt struct {
	Signal string `json:"signal"`
	// Seq is the sequence number of the signal.accepted event.
	Seq int64 `json:"seq"`
}

// ResolveResult is the reply to resolve.
type ResolveResult struct {
	Run     string `json:"run"`
	Request string `json:"request"`
	Status  Status `json:"status"`
	Seq     int64  `json:"seq"`
}

// RunResult is the reply to result: status, output, diffs, evidence, usage and error.
type RunResult struct {
	Run    string `json:"run"`
	Status Status `json:"status"`
	// Output of the accepted finish action; nil when there is none.
	Output json.RawMessage `json:"output,omitempty"`
	// Diffs of the candidate revision, or of the partial result.
	Diffs []DiffRef `json:"diffs"`
	// Evidence bound to that revision.
	Evidence []BoundEvidence `json:"evidence"`
	Usage    Usage           `json:"usage"`
	// Error is set exactly when Status is failed.
	Error *Error `json:"error,omitempty"`
	// Pending are the requests that await resolve.
	Pending []PendingRequest `json:"pending"`
}

// DecodeOutput decodes the output into v.
func (r RunResult) DecodeOutput(v any) error { return decodeRaw(r.Output, v) }

// Kinds of pending requests.
const (
	PendingApproval = "approval"
	PendingInput    = "input"
)

// PendingRequest is an approval or input request that awaits resolve.
type PendingRequest struct {
	// Kind is "approval" or "input".
	Kind string `json:"kind"`
	ID   string `json:"id"`
	// Seq is the sequence number of the approval.requested or input.requested event.
	Seq int64 `json:"seq"`
	// Tool, Workspace, WorkspaceRevision, PatchRef, Args, ArgsRef, ArgsHash, Effects, Paths,
	// BaseHashes and Reason describe an approval request: what exactly would run.
	Tool              string          `json:"tool,omitempty"`
	Effect            string          `json:"effect,omitempty"`
	Workspace         string          `json:"workspace,omitempty"`
	WorkspaceRevision string          `json:"workspace_revision,omitempty"`
	PatchRef          string          `json:"patch_ref,omitempty"`
	Args              json.RawMessage `json:"args,omitempty"`
	ArgsRef           string          `json:"args_ref,omitempty"`
	ArgsHash          string          `json:"args_hash,omitempty"`
	// Effects, Paths and BaseHashes keep the wire form: nil when the member is absent, empty
	// when the runtime sent an empty list or object.
	Effects    []string           `json:"effects,omitzero"`
	Paths      []string           `json:"paths,omitzero"`
	BaseHashes map[string]*string `json:"base_hashes,omitzero"`
	Reason     string             `json:"reason,omitempty"`
	// Prompt and Schema describe an input request.
	Prompt string          `json:"prompt,omitempty"`
	Schema json.RawMessage `json:"schema,omitempty"`
	// ExpiresAt is when the request expires; empty means never.
	ExpiresAt string `json:"expires_at,omitempty"`
}

// ArtifactChunk is the reply to artifact: part of an artifact's content.
type ArtifactChunk struct {
	Artifact ArtifactRef `json:"artifact"`
	// Offset of the first returned byte; Next of the first byte not returned.
	Offset int64 `json:"offset"`
	Next   int64 `json:"next"`
	// EOF is true when Next equals the size of the artifact.
	EOF bool `json:"eof"`
	// Encoding is "utf8" (Content is the text) or "base64".
	Encoding string `json:"encoding"`
	Content  string `json:"content"`
}

// Bytes are the returned bytes, decoded.
func (a ArtifactChunk) Bytes() ([]byte, error) {
	if a.Encoding == "base64" {
		return base64.StdEncoding.DecodeString(a.Content)
	}
	return []byte(a.Content), nil
}

// Response answers a pending request with resolve: Allow or Deny for an approval request,
// Value for an input request.
type Response struct {
	input    bool
	decision string
	reason   string
	identity string
	value    any
}

// Allow approves an approval request.
func Allow() Response { return Response{decision: DecisionAllow} }

// Deny refuses an approval request; the controller receives denied.
func Deny() Response { return Response{decision: DecisionDeny} }

// Value answers an input request with v, which must satisfy the request's schema.
func Value(v any) Response { return Response{input: true, value: v} }

// WithReason sets why, for people; it is passed to the controller with a denial. Only for
// approval responses.
func (r Response) WithReason(reason string) Response {
	r.reason = reason
	return r
}

// WithIdentity names who authorizes the decision or supplies the value.
func (r Response) WithIdentity(identity string) Response {
	r.identity = identity
	return r
}

// MarshalJSON writes an ApprovalResponse or an InputResponse.
func (r Response) MarshalJSON() ([]byte, error) {
	if r.input {
		if r.reason != "" {
			return nil, fmt.Errorf("reins: an input response has no reason")
		}
		value, err := raw(r.value)
		if err != nil {
			return nil, err
		}
		return json.Marshal(struct {
			Value    json.RawMessage `json:"value"`
			Identity string          `json:"identity,omitempty"`
		}{value, r.identity})
	}
	if r.decision == "" {
		return nil, fmt.Errorf("reins: an empty response; use Allow, Deny or Value")
	}
	return json.Marshal(struct {
		Decision string `json:"decision"`
		Reason   string `json:"reason,omitempty"`
		Identity string `json:"identity,omitempty"`
	}{r.decision, r.reason, r.identity})
}

// CallOption adjusts one operation: Limit, Wait, Offset, Bytes or Reason.
type CallOption func(*callOptions)

type callOptions struct {
	limit     int
	limitSet  bool
	wait      time.Duration
	offset    int64
	offsetSet bool
	reason    string
}

// Limit is the maximum number of events (events, 1 to 1000) or bytes (artifact, 0 to
// 1048576; 0 returns the descriptor only).
func Limit(n int) CallOption {
	return func(o *callOptions) { o.limit, o.limitSet = n, true }
}

// Wait is how long events waits for a first event, or result for the run to leave running.
// It is shortened to fit the context's deadline.
func Wait(d time.Duration) CallOption {
	return func(o *callOptions) { o.wait = d }
}

// Offset is the first byte artifact returns.
func Offset(n int64) CallOption {
	return func(o *callOptions) { o.offset, o.offsetSet = n, true }
}

// Reason says why, for people; cancel reports it in run.cancelled.
func Reason(reason string) CallOption {
	return func(o *callOptions) { o.reason = reason }
}

func collect(options []CallOption) callOptions {
	var collected callOptions
	for _, option := range options {
		if option != nil {
			option(&collected)
		}
	}
	return collected
}

// waitMS is the wait in milliseconds, shortened so that the reply can arrive before the
// context's deadline. ok is false when there is no wait.
func waitMS(ctx context.Context, wait time.Duration) (int64, bool) {
	if wait <= 0 {
		return 0, false
	}
	if deadline, has := ctx.Deadline(); has {
		left := time.Until(deadline) - 50*time.Millisecond
		if left < wait {
			wait = left
		}
	}
	if wait <= 0 {
		return 0, true
	}
	return int64(wait / time.Millisecond), true
}

// Start creates a run (section 8.3).
func (c *Client) Start(ctx context.Context, params StartParams) (RunSnapshot, error) {
	wire := map[string]any{"task": params.Task, "config": params.Config}
	if params.Run != "" {
		wire["run"] = params.Run
	}
	var snapshot RunSnapshot
	err := c.do(ctx, "start", wire, &snapshot, nil)
	return snapshot, err
}

// Events reads durable events after the cursor (section 8.4) and returns them and the cursor
// for the next read. Limit bounds the number (default 100); Wait waits for a first event when
// none is available. EventsPage also returns the run's status.
func (c *Client) Events(ctx context.Context, run string, after int64, options ...CallOption) ([]Event, int64, error) {
	page, err := c.EventsPage(ctx, run, after, options...)
	if err != nil {
		return nil, after, err
	}
	return page.Events, page.Next, nil
}

// EventsPage is Events with the whole reply.
func (c *Client) EventsPage(ctx context.Context, run string, after int64, options ...CallOption) (EventsPage, error) {
	collected := collect(options)
	params := map[string]any{"run": run, "after": after}
	if collected.limitSet {
		params["limit"] = collected.limit
	}
	if wait, ok := waitMS(ctx, collected.wait); ok {
		params["wait_ms"] = wait
	}
	var page EventsPage
	err := c.do(ctx, "events", params, &page, nil)
	return page, err
}

// Subscribe streams the run's events after the cursor (section 8.5). The subscription is live
// when Subscribe returns; Close it when done.
func (c *Client) Subscribe(ctx context.Context, run string, after int64) (*Subscription, error) {
	sub := newSubscription(c, run, after)
	err := c.do(ctx, "subscribe", map[string]any{"run": run, "after": after}, nil, sub)
	if err != nil {
		return nil, err
	}
	return sub, nil
}

// Unsubscribe stops a subscription by its ID. Subscription.Close calls it.
func (c *Client) Unsubscribe(ctx context.Context, sub string) error {
	return c.do(ctx, "unsubscribe", map[string]string{"sub": sub}, nil, nil)
}

// Signal supplies a correction or new constraint to a run (section 8.6); the controller
// receives input verbatim with its next decide request. The controller must have negotiated
// signal.
func (c *Client) Signal(ctx context.Context, run string, input any) (SignalReceipt, error) {
	data, err := raw(input)
	if err != nil {
		return SignalReceipt{}, err
	}
	var receipt SignalReceipt
	err = c.do(ctx, "signal", map[string]any{"run": run, "input": data}, &receipt, nil)
	return receipt, err
}

// Resolve satisfies exactly one pending request (section 8.7): an approval request with
// Allow() or Deny(), an input request with Value(v). Repeating the recorded response fails
// with already_resolved, which callers treat as success.
func (c *Client) Resolve(ctx context.Context, run, request string, response Response) (ResolveResult, error) {
	encoded, err := json.Marshal(response)
	if err != nil {
		return ResolveResult{}, err
	}
	var result ResolveResult
	err = c.do(ctx, "resolve", map[string]any{
		"run": run, "request": request, "response": json.RawMessage(encoded),
	}, &result, nil)
	return result, err
}

// Cancel stops a run and keeps its partial result (section 8.8). Reason is reported in
// run.cancelled. Cancel is idempotent: for a run in a final state it changes nothing and
// returns that state.
func (c *Client) Cancel(ctx context.Context, run string, options ...CallOption) (RunSnapshot, error) {
	collected := collect(options)
	params := map[string]any{"run": run}
	if collected.reason != "" {
		params["reason"] = collected.reason
	}
	var snapshot RunSnapshot
	err := c.do(ctx, "cancel", params, &snapshot, nil)
	return snapshot, err
}

// Resume recovers a run from the store (section 8.9), for example one that a runtime that
// crashed was executing.
func (c *Client) Resume(ctx context.Context, run string) (RunSnapshot, error) {
	var snapshot RunSnapshot
	err := c.do(ctx, "resume", map[string]any{"run": run}, &snapshot, nil)
	return snapshot, err
}

// Result reads the result of a run (section 8.10). Wait waits for the run to leave running.
func (c *Client) Result(ctx context.Context, run string, options ...CallOption) (RunResult, error) {
	collected := collect(options)
	params := map[string]any{"run": run}
	if wait, ok := waitMS(ctx, collected.wait); ok {
		params["wait_ms"] = wait
	}
	var result RunResult
	err := c.do(ctx, "result", params, &result, nil)
	return result, err
}

// Artifact reads part of an artifact (section 8.11). Offset is the first byte (default 0) and
// Limit the number of bytes (default 65536, at most 1048576).
func (c *Client) Artifact(ctx context.Context, run, ref string, options ...CallOption) (ArtifactChunk, error) {
	collected := collect(options)
	params := map[string]any{"run": run, "ref": ref}
	if collected.offsetSet {
		params["offset"] = collected.offset
	}
	if collected.limitSet {
		params["limit"] = collected.limit
	}
	var chunk ArtifactChunk
	err := c.do(ctx, "artifact", params, &chunk, nil)
	return chunk, err
}

// ReadArtifact reads a whole artifact, in chunks of 1 MiB, and checks what it read against the
// artifact's descriptor: each chunk must hold exactly the bytes from its offset to its next
// offset, the whole must have the descriptor's size and, when the descriptor names one, its
// digest. Content that does not match is an internal error with data.reason
// "artifact_mismatch", never returned as if it were the artifact.
func (c *Client) ReadArtifact(ctx context.Context, run, ref string) ([]byte, ArtifactRef, error) {
	var content []byte
	var offset int64
	mismatch := func(message string) error {
		return (&Error{Code: CodeInternal, Message: "the artifact " + ref + " " + message}).
			WithData("ref", ref).WithData("reason", "artifact_mismatch")
	}
	for {
		chunk, err := c.Artifact(ctx, run, ref, Offset(offset), Limit(1<<20))
		if err != nil {
			return nil, ArtifactRef{}, err
		}
		data, err := chunk.Bytes()
		if err != nil {
			return nil, chunk.Artifact, &Error{Code: CodeInvalidMessage, Message: "the artifact content cannot be decoded: " + err.Error()}
		}
		if chunk.Offset != offset || int64(len(data)) != chunk.Next-chunk.Offset {
			return nil, chunk.Artifact, mismatch(fmt.Sprintf(
				"was read at %d with %d bytes of content, but the chunk says it runs from %d to %d",
				offset, len(data), chunk.Offset, chunk.Next))
		}
		content = append(content, data...)
		if chunk.EOF {
			if int64(len(content)) != chunk.Artifact.Bytes {
				return nil, chunk.Artifact, mismatch(fmt.Sprintf(
					"has %d bytes; its descriptor says %d", len(content), chunk.Artifact.Bytes))
			}
			if chunk.Artifact.Digest != "" {
				sum := sha256.Sum256(content)
				if got := "sha256:" + hex.EncodeToString(sum[:]); got != chunk.Artifact.Digest {
					return nil, chunk.Artifact, mismatch(fmt.Sprintf(
						"has the digest %s; its descriptor says %s", got, chunk.Artifact.Digest))
				}
			}
			return content, chunk.Artifact, nil
		}
		if chunk.Next <= offset {
			return nil, chunk.Artifact, &Error{Code: CodeInternal, Message: "the artifact read made no progress"}
		}
		offset = chunk.Next
	}
}

// Wait follows a run until it is in a final state, or until it waits for the host
// (awaiting_approval or awaiting_input), and returns its result. It polls result with a wait
// of up to a minute at a time; ctx bounds the whole wait.
//
// Close to ctx's deadline (the last 50 ms, which a wait leaves for the reply) the runtime is
// asked for the result once more without a wait; when the run is still running, Wait then waits
// for the deadline instead of asking again and again.
func (c *Client) Wait(ctx context.Context, run string) (RunResult, error) {
	for {
		waited, _ := waitMS(ctx, time.Minute)
		result, err := c.Result(ctx, run, Wait(time.Minute))
		if err != nil {
			return result, err
		}
		if result.Status != StatusRunning {
			return result, nil
		}
		if err := ctx.Err(); err != nil {
			return result, err
		}
		if waited == 0 {
			<-ctx.Done()
			return result, ctx.Err()
		}
	}
}
