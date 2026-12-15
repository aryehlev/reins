package reins

import (
	"encoding/json"
	"fmt"
)

// Host-facing event types of version 1 (section 8.14).
const (
	EventRunStarted          = "run.started"
	EventRunStatus           = "run.status"
	EventRunResumed          = "run.resumed"
	EventRunCompleted        = "run.completed"
	EventRunFailed           = "run.failed"
	EventRunCancelled        = "run.cancelled"
	EventStepDecided         = "step.decided"
	EventModelStarted        = "model.started"
	EventModelDelta          = "model.delta"
	EventModelCompleted      = "model.completed"
	EventModelFailed         = "model.failed"
	EventToolStarted         = "tool.started"
	EventToolProgress        = "tool.progress"
	EventToolCompleted       = "tool.completed"
	EventToolFailed          = "tool.failed"
	EventPolicyDecided       = "policy.decided"
	EventApprovalRequested   = "approval.requested"
	EventApprovalResolved    = "approval.resolved"
	EventApprovalExpired     = "approval.expired"
	EventApprovalInvalidated = "approval.invalidated"
	EventInputRequested      = "input.requested"
	EventInputResolved       = "input.resolved"
	EventInputExpired        = "input.expired"
	EventSignalAccepted      = "signal.accepted"
	EventSignalDelivered     = "signal.delivered"
	EventCheckpointSaved     = "checkpoint.saved"
	EventEvidenceRecorded    = "evidence.recorded"
	EventContextAssembled    = "context.assembled"
	EventEffectReconciled    = "effect.reconciled"
	EventBudgetExceeded      = "budget.exceeded"
	EventChildStarted        = "child.started"
	EventChildFinished       = "child.finished"
	EventCustom              = "custom"
)

// EventTypes lists every event type of version 1.
var EventTypes = []string{
	EventRunStarted, EventRunStatus, EventRunResumed, EventRunCompleted, EventRunFailed,
	EventRunCancelled, EventStepDecided, EventModelStarted, EventModelDelta, EventModelCompleted,
	EventModelFailed, EventToolStarted, EventToolProgress, EventToolCompleted, EventToolFailed,
	EventPolicyDecided, EventApprovalRequested, EventApprovalResolved, EventApprovalExpired,
	EventApprovalInvalidated, EventInputRequested, EventInputResolved, EventInputExpired,
	EventSignalAccepted, EventSignalDelivered, EventCheckpointSaved, EventEvidenceRecorded,
	EventContextAssembled, EventEffectReconciled, EventBudgetExceeded, EventChildStarted,
	EventChildFinished, EventCustom,
}

var knownEvents = func() map[string]bool {
	known := make(map[string]bool, len(EventTypes))
	for _, name := range EventTypes {
		known[name] = true
	}
	return known
}()

// Event is one host-facing event (section 8.13): the members every event has, and the whole
// object as it arrived. Events of a type this binding does not know are kept, not dropped:
// hosts must ignore them and still advance their cursor past them (Known reports which).
// Decode gives the typed form.
type Event struct {
	Type      string
	Run       string
	Seq       int64
	TS        string
	Ephemeral bool
	// Raw is the complete event object, extension members included.
	Raw json.RawMessage
}

// Known reports whether the type is one of version 1.
func (e Event) Known() bool { return knownEvents[e.Type] }

// MarshalJSON writes the event as it arrived.
func (e Event) MarshalJSON() ([]byte, error) {
	if len(e.Raw) == 0 {
		header := EventHeader{Type: e.Type, Run: e.Run, Seq: e.Seq, TS: e.TS}
		return json.Marshal(header)
	}
	return e.Raw, nil
}

// UnmarshalJSON reads any event object, of a known type or not.
func (e *Event) UnmarshalJSON(data []byte) error {
	var header struct {
		EventHeader
		Ephemeral bool `json:"ephemeral"`
	}
	if err := json.Unmarshal(data, &header); err != nil {
		return err
	}
	if header.Type == "" {
		return fmt.Errorf("reins: an event without a type")
	}
	*e = Event{
		Type:      header.Type,
		Run:       header.Run,
		Seq:       header.Seq,
		TS:        header.TS,
		Ephemeral: header.Ephemeral,
		Raw:       append(json.RawMessage(nil), data...),
	}
	return nil
}

// Into decodes the event into v, for example a *ToolCompleted.
func (e Event) Into(v any) error {
	return json.Unmarshal(e.Raw, v)
}

// Decode returns the typed event: a pointer to the struct of its type (*RunStarted,
// *ApprovalRequested, ...), or *UnknownEvent for a type version 1 does not define.
func (e Event) Decode() (any, error) {
	var target any
	switch e.Type {
	case EventRunStarted:
		target = &RunStarted{}
	case EventRunStatus:
		target = &RunStatusChanged{}
	case EventRunResumed:
		target = &RunResumed{}
	case EventRunCompleted:
		target = &RunCompleted{}
	case EventRunFailed:
		target = &RunFailed{}
	case EventRunCancelled:
		target = &RunCancelled{}
	case EventStepDecided:
		target = &StepDecided{}
	case EventModelStarted:
		target = &ModelStarted{}
	case EventModelDelta:
		target = &ModelDelta{}
	case EventModelCompleted:
		target = &ModelCompleted{}
	case EventModelFailed:
		target = &ModelFailed{}
	case EventToolStarted:
		target = &ToolStarted{}
	case EventToolProgress:
		target = &ToolProgress{}
	case EventToolCompleted:
		target = &ToolCompleted{}
	case EventToolFailed:
		target = &ToolFailed{}
	case EventPolicyDecided:
		target = &PolicyDecided{}
	case EventApprovalRequested:
		target = &ApprovalRequested{}
	case EventApprovalResolved:
		target = &ApprovalResolved{}
	case EventApprovalExpired:
		target = &ApprovalExpired{}
	case EventApprovalInvalidated:
		target = &ApprovalInvalidated{}
	case EventInputRequested:
		target = &InputRequested{}
	case EventInputResolved:
		target = &InputResolved{}
	case EventInputExpired:
		target = &InputExpired{}
	case EventSignalAccepted:
		target = &SignalAccepted{}
	case EventSignalDelivered:
		target = &SignalDelivered{}
	case EventCheckpointSaved:
		target = &CheckpointSaved{}
	case EventEvidenceRecorded:
		target = &EvidenceRecorded{}
	case EventContextAssembled:
		target = &ContextAssembled{}
	case EventEffectReconciled:
		target = &EffectReconciled{}
	case EventBudgetExceeded:
		target = &BudgetExceeded{}
	case EventChildStarted:
		target = &ChildStarted{}
	case EventChildFinished:
		target = &ChildFinished{}
	case EventCustom:
		target = &Custom{}
	default:
		unknown := &UnknownEvent{EventHeader: EventHeader{Type: e.Type, Run: e.Run, Seq: e.Seq, TS: e.TS}}
		if err := json.Unmarshal(e.Raw, &unknown.Members); err != nil {
			return nil, err
		}
		return unknown, nil
	}
	if err := json.Unmarshal(e.Raw, target); err != nil {
		return nil, fmt.Errorf("reins: the %s event %d cannot be decoded: %w", e.Type, e.Seq, err)
	}
	return target, nil
}

// EventHeader holds the members every event has.
type EventHeader struct {
	Type string `json:"type"`
	Run  string `json:"run"`
	// Seq is the position in the durable log; for an ephemeral event, that of the last durable
	// event.
	Seq int64  `json:"seq"`
	TS  string `json:"ts,omitempty"`
}

// UnknownEvent is an event of a type version 1 does not define. Hosts ignore it.
type UnknownEvent struct {
	EventHeader
	// Members is the whole event object.
	Members map[string]json.RawMessage
}

// ActionSummary is the type and name of a decided action.
type ActionSummary struct {
	Type string `json:"type"`
	Name string `json:"name,omitempty"`
}

// ContextItem is one candidate input of a model call.
type ContextItem struct {
	Source   string `json:"source"`
	Ref      string `json:"ref,omitempty"`
	Bytes    int64  `json:"bytes"`
	Tokens   *int64 `json:"tokens,omitempty"`
	Selected bool   `json:"selected"`
	Reason   string `json:"reason,omitempty"`
}

// RunStarted is the first event of a run.
type RunStarted struct {
	EventHeader
	Controller        string `json:"controller"`
	Workspace         string `json:"workspace,omitempty"`
	WorkspaceRevision string `json:"workspace_revision,omitempty"`
	Parent            string `json:"parent,omitempty"`
}

// RunStatusChanged reports a move between running and the waiting states (type run.status).
type RunStatusChanged struct {
	EventHeader
	Status   Status `json:"status"`
	Previous Status `json:"previous,omitempty"`
}

// RunResumed reports a recovery from the store.
type RunResumed struct {
	EventHeader
	Revision int64    `json:"revision"`
	Status   Status   `json:"status"`
	Pending  []string `json:"pending"`
}

// RunCompleted reports an accepted finish.
type RunCompleted struct {
	EventHeader
	Output   json.RawMessage `json:"output,omitempty"`
	Diffs    []DiffRef       `json:"diffs"`
	Evidence []BoundEvidence `json:"evidence"`
	Usage    Usage           `json:"usage"`
}

// RunFailed reports a run that ended with an error.
type RunFailed struct {
	EventHeader
	Error *Error `json:"error"`
	Usage Usage  `json:"usage"`
}

// RunCancelled reports a cancelled run.
type RunCancelled struct {
	EventHeader
	Reason string `json:"reason,omitempty"`
	Usage  Usage  `json:"usage"`
}

// StepDecided reports an accepted decision.
type StepDecided struct {
	EventHeader
	Revision int64         `json:"revision"`
	Effect   string        `json:"effect"`
	Action   ActionSummary `json:"action"`
}

// ModelStarted reports a model call.
type ModelStarted struct {
	EventHeader
	Call     string `json:"call"`
	Effect   string `json:"effect"`
	Name     string `json:"name"`
	Provider string `json:"provider"`
	Model    string `json:"model,omitempty"`
	Attempt  *int64 `json:"attempt,omitempty"`
}

// ModelDelta is an ephemeral fragment of a model call's output.
type ModelDelta struct {
	EventHeader
	Ephemeral bool            `json:"ephemeral"`
	Call      string          `json:"call"`
	Name      string          `json:"name"`
	Delta     json.RawMessage `json:"delta"`
	Coalesced *int64          `json:"coalesced,omitempty"`
}

// ModelCompleted reports a model call that returned.
type ModelCompleted struct {
	EventHeader
	Call       string          `json:"call"`
	Effect     string          `json:"effect"`
	Name       string          `json:"name"`
	Provider   string          `json:"provider,omitempty"`
	Model      string          `json:"model,omitempty"`
	Usage      *ModelUsage     `json:"usage,omitempty"`
	Stop       string          `json:"stop,omitempty"`
	Value      json.RawMessage `json:"value,omitempty"`
	ValueRef   string          `json:"value_ref,omitempty"`
	DurationMS *int64          `json:"duration_ms,omitempty"`
}

// ModelFailed reports a model call that failed.
type ModelFailed struct {
	EventHeader
	Call     string `json:"call"`
	Effect   string `json:"effect"`
	Name     string `json:"name"`
	Provider string `json:"provider,omitempty"`
	Model    string `json:"model,omitempty"`
	Error    *Error `json:"error"`
	Fallback string `json:"fallback,omitempty"`
}

// ToolStarted reports that a tool's execution began.
type ToolStarted struct {
	EventHeader
	Call              string          `json:"call"`
	Effect            string          `json:"effect"`
	Tool              string          `json:"tool"`
	Args              json.RawMessage `json:"args,omitempty"`
	ArgsRef           string          `json:"args_ref,omitempty"`
	Workspace         string          `json:"workspace,omitempty"`
	WorkspaceRevision string          `json:"workspace_revision,omitempty"`
}

// ToolProgress is an ephemeral progress item of a tool call.
type ToolProgress struct {
	EventHeader
	Ephemeral bool            `json:"ephemeral"`
	Call      string          `json:"call"`
	Tool      string          `json:"tool"`
	Delta     json.RawMessage `json:"delta"`
	Coalesced *int64          `json:"coalesced,omitempty"`
}

// ToolCompleted reports a tool that returned a value.
type ToolCompleted struct {
	EventHeader
	Call              string          `json:"call"`
	Effect            string          `json:"effect"`
	Tool              string          `json:"tool"`
	Value             json.RawMessage `json:"value,omitempty"`
	ValueRef          string          `json:"value_ref,omitempty"`
	WorkspaceRevision string          `json:"workspace_revision,omitempty"`
	DurationMS        *int64          `json:"duration_ms,omitempty"`
}

// ToolFailed reports a tool action that ended with an error, executed or not.
type ToolFailed struct {
	EventHeader
	Call       string `json:"call,omitempty"`
	Effect     string `json:"effect"`
	Tool       string `json:"tool"`
	Error      *Error `json:"error"`
	DurationMS *int64 `json:"duration_ms,omitempty"`
}

// PolicyDecided reports the policy's decision about a tool action.
type PolicyDecided struct {
	EventHeader
	Effect   string `json:"effect"`
	Tool     string `json:"tool"`
	Decision string `json:"decision"`
	Reason   string `json:"reason,omitempty"`
	Rule     *int64 `json:"rule,omitempty"`
	Request  string `json:"request,omitempty"`
}

// ApprovalRequested announces a pending approval request and what it is bound to.
type ApprovalRequested struct {
	EventHeader
	ID                string             `json:"id"`
	Tool              string             `json:"tool"`
	Effect            string             `json:"effect,omitempty"`
	Workspace         string             `json:"workspace,omitempty"`
	WorkspaceRevision string             `json:"workspace_revision,omitempty"`
	PatchRef          string             `json:"patch_ref,omitempty"`
	Args              json.RawMessage    `json:"args,omitempty"`
	ArgsRef           string             `json:"args_ref,omitempty"`
	ArgsHash          string             `json:"args_hash,omitempty"`
	Effects           []string           `json:"effects,omitempty"`
	Paths             []string           `json:"paths,omitempty"`
	BaseHashes        map[string]*string `json:"base_hashes,omitempty"`
	ExpiresAt         string             `json:"expires_at,omitempty"`
	Reason            string             `json:"reason,omitempty"`
}

// ApprovalResolved reports the host's answer.
type ApprovalResolved struct {
	EventHeader
	ID       string `json:"id"`
	Decision string `json:"decision"`
	Identity string `json:"identity,omitempty"`
	Reason   string `json:"reason,omitempty"`
	Tool     string `json:"tool,omitempty"`
	Effect   string `json:"effect,omitempty"`
}

// ApprovalExpired reports an approval request whose deadline passed.
type ApprovalExpired struct {
	EventHeader
	ID     string `json:"id"`
	Tool   string `json:"tool,omitempty"`
	Effect string `json:"effect,omitempty"`
}

// ApprovalInvalidated reports an approval request whose binding changed.
type ApprovalInvalidated struct {
	EventHeader
	ID                string   `json:"id"`
	Tool              string   `json:"tool,omitempty"`
	Effect            string   `json:"effect,omitempty"`
	Paths             []string `json:"paths,omitempty"`
	WorkspaceRevision string   `json:"workspace_revision,omitempty"`
	Reason            string   `json:"reason,omitempty"`
}

// InputRequested announces a pending input request.
type InputRequested struct {
	EventHeader
	ID        string          `json:"id"`
	Prompt    string          `json:"prompt"`
	Schema    json.RawMessage `json:"schema,omitempty"`
	ExpiresAt string          `json:"expires_at,omitempty"`
	Effect    string          `json:"effect,omitempty"`
}

// InputResolved reports the host's answer to an input request.
type InputResolved struct {
	EventHeader
	ID       string `json:"id"`
	Identity string `json:"identity,omitempty"`
}

// InputExpired reports an input request whose deadline passed.
type InputExpired struct {
	EventHeader
	ID string `json:"id"`
}

// SignalAccepted reports a queued signal.
type SignalAccepted struct {
	EventHeader
	Signal string `json:"signal"`
}

// SignalDelivered reports a signal handed to the controller.
type SignalDelivered struct {
	EventHeader
	Signal   string `json:"signal"`
	Revision int64  `json:"revision"`
}

// CheckpointSaved reports a recorded checkpoint.
type CheckpointSaved struct {
	EventHeader
	Revision int64  `json:"revision"`
	Label    string `json:"label,omitempty"`
	Effect   string `json:"effect,omitempty"`
}

// EvidenceRecorded reports an item added to the evidence ledger.
type EvidenceRecorded struct {
	EventHeader
	Evidence BoundEvidence `json:"evidence"`
}

// ContextAssembled reports the provenance of a model call's context.
type ContextAssembled struct {
	EventHeader
	Effect  string        `json:"effect"`
	Name    string        `json:"name"`
	Builder string        `json:"builder,omitempty"`
	Items   []ContextItem `json:"items"`
	Bytes   int64         `json:"bytes"`
	Tokens  *int64        `json:"tokens,omitempty"`
}

// EffectReconciled reports what happened to an interrupted effect.
type EffectReconciled struct {
	EventHeader
	Effect  string `json:"effect"`
	Tool    string `json:"tool"`
	Outcome string `json:"outcome"`
}

// BudgetExceeded reports a limit that was reached.
type BudgetExceeded struct {
	EventHeader
	Limit string  `json:"limit"`
	Max   float64 `json:"max"`
	Used  float64 `json:"used"`
}

// ChildStarted reports a child run.
type ChildStarted struct {
	EventHeader
	Child  string `json:"child"`
	Key    string `json:"key"`
	Effect string `json:"effect,omitempty"`
}

// ChildFinished reports the end of a child run.
type ChildFinished struct {
	EventHeader
	Child  string `json:"child"`
	Key    string `json:"key"`
	Status Status `json:"status"`
}

// Custom is an event a controller published with emit.
type Custom struct {
	EventHeader
	Name     string          `json:"name"`
	Data     json.RawMessage `json:"data,omitempty"`
	Revision *int64          `json:"revision,omitempty"`
}
