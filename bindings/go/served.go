package reins

import (
	"context"
	"encoding/json"
	"fmt"
	"time"
)

// Controller decides the next action of a run (section 6). A host serves controllers on its own
// connection (Options.Controllers); runs select one with Hosted(name).
//
// Decide must have no effects and should be deterministic: everything it needs to continue
// belongs in Decision.State, because the next request may come after a restart of either side
// (section 6.6). The runtime may send a request it already sent; Decide answers it as if for the
// first time. ctx is cancelled when the runtime sends a cancel notification for the request,
// when the request's deadline passes, or when the client closes. Decide is called concurrently
// for different runs.
type Controller interface {
	Decide(ctx context.Context, call DecideCall) (Decision, error)
}

// ControllerFunc adapts a function to Controller.
type ControllerFunc func(ctx context.Context, call DecideCall) (Decision, error)

// Decide calls f.
func (f ControllerFunc) Decide(ctx context.Context, call DecideCall) (Decision, error) {
	return f(ctx, call)
}

// Describer is implemented by served controllers, models and policies that describe
// themselves in hello (NamedItem.Description).
type Describer interface {
	Description() string
}

// CapabilityDeclarer is implemented by served controllers that handle only some protocol
// capabilities (Script controllers return ScriptCapabilities). Capabilities are negotiated per
// connection, so Connect with Options.Capabilities nil offers only what every such controller
// handles, and an Agent refuses an existing Client that negotiated more than its loop's
// controllers handle.
type CapabilityDeclarer interface {
	Capabilities() []string
}

// DecideCall is one decide request (section 6.1).
type DecideCall struct {
	// ID is "<run>/<revision>" by convention; it is also the effect ID of the action the reply
	// proposes. Receivers must not parse it.
	ID string
	// Run is the run the decision is for.
	Run string
	// Controller is the controller the runtime asks; set only when the host provides several.
	Controller string
	// Input is the task input, verbatim and identical in every request of the run.
	Input json.RawMessage
	// State is {} in the first request, afterwards the State of the last accepted decision.
	State json.RawMessage
	// Event is the outcome of the previous action, or {"type": "start"}.
	Event ControllerEvent
	// Signals accepted since the previous decision, oldest first (capability signal).
	Signals []Signal
	// Budget is what is left of each limit (capability budget).
	Budget *BudgetRemaining
	// DeadlineMS is the request's deadline_ms (capability deadline): the milliseconds the
	// runtime waits for the reply, measured from when it wrote the request; 0 without it.
	DeadlineMS int64
	// Deadline is when the runtime stops waiting for the reply, from DeadlineMS and the moment
	// the request arrived; zero without the capability. The context a served controller's
	// Decide receives ends then.
	Deadline time.Time
	// RunInfo is the run as the runtime resolved it (capability run_info, revision 1.4): its
	// tools, the chat features of its model roles, its verification gate, grants and the
	// controller's options. Nil without the capability. It is computed when the run becomes
	// active and never stored, so a request sent again after a recovery may carry another value.
	RunInfo *RunInfo
}

// DecodeInput decodes the task input into v.
func (c DecideCall) DecodeInput(v any) error { return decodeRaw(c.Input, v) }

// DecodeState decodes the controller state into v.
func (c DecideCall) DecodeState(v any) error { return decodeRaw(c.State, v) }

// Controller event types (section 6.2).
const (
	EventTypeStart      = "start"
	EventTypeModel      = "model"
	EventTypeTool       = "tool"
	EventTypeInput      = "input"
	EventTypeCheckpoint = "checkpoint"
	EventTypeSpawn      = "spawn"
	EventTypeJoin       = "join"
	EventTypeFinish     = "finish"
)

// ControllerEvent is the event a controller receives: "start", or the outcome of the previous
// action with exactly one of Value and Error. A "finish" event reports a finish that the
// verification gate rejected (capability verify).
type ControllerEvent struct {
	Type string `json:"type"`
	// Name is the model role or tool name the action named.
	Name string `json:"name,omitempty"`
	// Value is the outcome; nil when the action failed.
	Value json.RawMessage `json:"value,omitempty"`
	// Error is set when the action failed.
	Error *Error `json:"error,omitempty"`
	// Evidence the tool returned, bound by the engine.
	Evidence []BoundEvidence `json:"evidence,omitempty"`

	wire json.RawMessage
}

// UnmarshalJSON reads the event and keeps its wire form, which script controllers journal.
func (e *ControllerEvent) UnmarshalJSON(data []byte) error {
	type plain ControllerEvent
	var decoded plain
	if err := json.Unmarshal(data, &decoded); err != nil {
		return err
	}
	*e = ControllerEvent(decoded)
	e.wire = append(json.RawMessage(nil), data...)
	return nil
}

// raw is the event as it arrived, or as encoded from its members.
func (e ControllerEvent) raw() (json.RawMessage, error) {
	if e.wire != nil {
		return e.wire, nil
	}
	type plain ControllerEvent
	return json.Marshal(plain(e))
}

// Failed reports whether the event carries an error.
func (e ControllerEvent) Failed() bool { return e.Error != nil }

// Decode decodes the event's value into v.
func (e ControllerEvent) Decode(v any) error {
	if e.Error != nil {
		return e.Error
	}
	return decodeRaw(e.Value, v)
}

// Decision is a controller's reply: the next state and one action, and custom events to publish
// (capability emit).
type Decision struct {
	// State is the next controller state. It must encode to a JSON object; nil means {}.
	State any
	// Action is the one action the controller proposes.
	Action Action
	// Emit publishes custom events (capability emit).
	Emit []EmitItem
}

// EmitItem is a custom event to publish to the host.
type EmitItem struct {
	Name string `json:"name"`
	Data any    `json:"data,omitempty"`
}

// Action types (section 6.4).
const (
	ActionModel      = "model"
	ActionTool       = "tool"
	ActionFinish     = "finish"
	ActionFail       = "fail"
	ActionInput      = "input"
	ActionCheckpoint = "checkpoint"
	ActionSpawn      = "spawn"
	ActionJoin       = "join"
)

// Action is an action a controller proposes. Build it with CallModel, CallTool, CallToolIn,
// Finish, FinishIn, Fail, FailWith, Blocked, AskInput, Checkpoint, Spawn or Join; only the
// members of its type are written.
type Action struct {
	Type string
	// Name is the model role (model) or the tool (tool).
	Name string
	// Args are the arguments of model and tool; they must encode to a JSON object.
	Args any
	// Workspace is the workspace of tool and finish (capability workspaces); "" means the
	// run's default workspace.
	Workspace string
	// Output is the output of finish; nil means null.
	Output any
	// Error is the error of fail.
	Error *Error
	// Prompt, Schema and Deadline belong to input.
	Prompt   string
	Schema   any
	Deadline time.Duration
	// Label is the name of a checkpoint; nil means none.
	Label *string
	// Children are the child runs of spawn (capability children).
	Children []ChildSpec
	// Runs are the children a join waits for; none means every child not yet joined.
	Runs []string
}

// ChildSpec is a child run to create with spawn (capability children, section 10.11).
type ChildSpec struct {
	// Key is the caller's name for the child, unique among the children of one spawn.
	Key string `json:"key"`
	// Controller is the child's controller; "" means the parent's.
	Controller string `json:"controller,omitempty"`
	// Input is the child's task input; nil means null. A decoded ChildSpec holds it as a
	// json.RawMessage, so its numbers stay exact.
	Input any `json:"input"`
	// Budget are the child's limits; nil means none of its own.
	Budget *Budget `json:"budget,omitempty"`
	// Grants are the child's side-effect classes: nil means the parent's, an empty non-nil
	// slice means none.
	Grants []string `json:"grants,omitempty"`
}

// MarshalJSON writes the child specification; grants are written when the slice is not nil,
// so that an empty one (no grants) is not taken for an absent one (the parent's grants).
func (c ChildSpec) MarshalJSON() ([]byte, error) {
	input, err := raw(c.Input)
	if err != nil {
		return nil, fmt.Errorf("the input of the child %s: %w", c.Key, err)
	}
	members := map[string]any{"key": c.Key, "input": input}
	if c.Controller != "" {
		members["controller"] = c.Controller
	}
	if c.Budget != nil {
		members["budget"] = c.Budget
	}
	if c.Grants != nil {
		members["grants"] = c.Grants
	}
	return json.Marshal(members)
}

// UnmarshalJSON reads a child specification, with its input as a json.RawMessage.
func (c *ChildSpec) UnmarshalJSON(data []byte) error {
	var decoded struct {
		Key        string          `json:"key"`
		Controller string          `json:"controller"`
		Input      json.RawMessage `json:"input"`
		Budget     *Budget         `json:"budget"`
		Grants     []string        `json:"grants"`
	}
	if err := json.Unmarshal(data, &decoded); err != nil {
		return err
	}
	*c = ChildSpec{Key: decoded.Key, Controller: decoded.Controller, Budget: decoded.Budget, Grants: decoded.Grants}
	if decoded.Input != nil {
		c.Input = decoded.Input
	}
	return nil
}

// SpawnedChild is a child run a spawn created: its key and its run ID (<effect>/<key>).
type SpawnedChild struct {
	Key string `json:"key"`
	Run string `json:"run"`
}

// ChildResult is the final result of a child run, as a join returns it (section 10.11).
type ChildResult struct {
	Key string `json:"key"`
	Run string `json:"run"`
	// Status is the child's terminal status: completed, failed or cancelled.
	Status Status `json:"status"`
	// Output is the output of the child's finish; nil when it has none.
	Output json.RawMessage `json:"output,omitempty"`
	// Diffs turn the base revision of each of the child's workspaces into its final revision.
	Diffs []DiffRef `json:"diffs"`
	// Evidence is the child's evidence, with its original binding.
	Evidence []BoundEvidence `json:"evidence"`
	// Error is why the child failed or was cancelled.
	Error *Error `json:"error,omitempty"`
}

// CallModel asks the model role for output; args is the request for the model adapter, by
// convention a ChatRequest.
func CallModel(role string, args any) Action {
	return Action{Type: ActionModel, Name: role, Args: args}
}

// CallTool executes a tool on the run's default workspace.
func CallTool(name string, args any) Action {
	return Action{Type: ActionTool, Name: name, Args: args}
}

// CallToolIn executes a tool on a workspace of the run (capability workspaces).
func CallToolIn(workspace, name string, args any) Action {
	return Action{Type: ActionTool, Name: name, Args: args, Workspace: workspace}
}

// Finish completes the run with output; the candidate revision is the default workspace's.
func Finish(output any) Action {
	return Action{Type: ActionFinish, Output: output}
}

// FinishIn completes the run with the candidate revision of a workspace (capability
// workspaces).
func FinishIn(workspace string, output any) Action {
	return Action{Type: ActionFinish, Output: output, Workspace: workspace}
}

// Fail ends the run as failed with the code and message.
func Fail(code Code, message string) Action {
	return Action{Type: ActionFail, Error: &Error{Code: code, Message: message}}
}

// FailWith ends the run as failed with err.
func FailWith(err *Error) Action {
	return Action{Type: ActionFail, Error: err}
}

// Blocked ends the run with the conventional code of a controller that gave up.
func Blocked(message string, data map[string]any) Action {
	return Action{Type: ActionFail, Error: &Error{Code: CodeBlocked, Message: message, Data: data}}
}

// AskInput asks the host for information and suspends the run (capability input). schema, when
// not nil, is the JSON Schema the response must satisfy.
func AskInput(prompt string, schema any) Action {
	return Action{Type: ActionInput, Prompt: prompt, Schema: schema}
}

// WithDeadline sets when an input request expires.
func (a Action) WithDeadline(deadline time.Duration) Action {
	a.Deadline = deadline
	return a
}

// Checkpoint records the state as an explicit recovery point (capability checkpoint). An
// empty label means none.
func Checkpoint(label string) Action {
	action := Action{Type: ActionCheckpoint}
	if label != "" {
		action.Label = &label
	}
	return action
}

// Spawn creates child runs (capability children).
func Spawn(children ...ChildSpec) Action {
	return Action{Type: ActionSpawn, Children: children}
}

// Join waits for child runs (capability children); no runs means every child not yet joined.
func Join(runs ...string) Action {
	return Action{Type: ActionJoin, Runs: runs}
}

// MarshalJSON writes the members of the action's type.
func (a Action) MarshalJSON() ([]byte, error) {
	members := map[string]any{"type": a.Type}
	switch a.Type {
	case ActionModel, ActionTool:
		args, err := object(a.Args, "the arguments of a "+a.Type+" action")
		if err != nil {
			return nil, err
		}
		members["name"] = a.Name
		members["args"] = args
		if a.Workspace != "" {
			members["workspace"] = a.Workspace
		}
	case ActionFinish:
		if a.Output != nil {
			output, err := raw(a.Output)
			if err != nil {
				return nil, err
			}
			members["output"] = output
		}
		if a.Workspace != "" {
			members["workspace"] = a.Workspace
		}
	case ActionFail:
		if a.Error == nil {
			return nil, fmt.Errorf("reins: a fail action needs an error")
		}
		members["error"] = a.Error
	case ActionInput:
		members["prompt"] = a.Prompt
		if a.Schema != nil {
			members["schema"] = a.Schema
		}
		if a.Deadline > 0 {
			members["deadline_ms"] = durationMS(a.Deadline)
		}
	case ActionCheckpoint:
		if a.Label != nil {
			members["label"] = *a.Label
		}
	case ActionSpawn:
		members["children"] = a.Children
	case ActionJoin:
		if len(a.Runs) > 0 {
			members["runs"] = a.Runs
		}
	case "":
		return nil, fmt.Errorf("reins: an action without a type")
	default:
		return nil, fmt.Errorf("reins: unknown action type %q", a.Type)
	}
	return json.Marshal(members)
}

// UnmarshalJSON reads an action.
func (a *Action) UnmarshalJSON(data []byte) error {
	var decoded struct {
		Type       string          `json:"type"`
		Name       string          `json:"name"`
		Args       json.RawMessage `json:"args"`
		Workspace  string          `json:"workspace"`
		Output     json.RawMessage `json:"output"`
		Error      *Error          `json:"error"`
		Prompt     string          `json:"prompt"`
		Schema     json.RawMessage `json:"schema"`
		DeadlineMS int64           `json:"deadline_ms"`
		Label      *string         `json:"label"`
		Children   []ChildSpec     `json:"children"`
		Runs       []string        `json:"runs"`
	}
	if err := json.Unmarshal(data, &decoded); err != nil {
		return err
	}
	*a = Action{
		Type: decoded.Type, Name: decoded.Name, Workspace: decoded.Workspace, Error: decoded.Error,
		Prompt: decoded.Prompt, Label: decoded.Label, Children: decoded.Children, Runs: decoded.Runs,
		Deadline: time.Duration(decoded.DeadlineMS) * time.Millisecond,
	}
	if decoded.Args != nil {
		a.Args = decoded.Args
	}
	if decoded.Output != nil {
		a.Output = decoded.Output
	}
	if decoded.Schema != nil {
		a.Schema = decoded.Schema
	}
	return nil
}

// object encodes value, which must be a JSON object; nil is {}.
func object(value any, what string) (json.RawMessage, error) {
	if value == nil {
		return json.RawMessage("{}"), nil
	}
	data, err := raw(value)
	if err != nil {
		return nil, err
	}
	trimmed := trimSpace(data)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		if string(trimmed) == "null" {
			return json.RawMessage("{}"), nil
		}
		return nil, fmt.Errorf("reins: %s must be a JSON object, not %s", what, kindOf(trimmed))
	}
	return trimmed, nil
}

func trimSpace(data []byte) []byte {
	start, end := 0, len(data)
	for start < end && isSpace(data[start]) {
		start++
	}
	for end > start && isSpace(data[end-1]) {
		end--
	}
	return data[start:end]
}

func isSpace(b byte) bool { return b == ' ' || b == '\t' || b == '\n' || b == '\r' }

func kindOf(data []byte) string {
	if len(data) == 0 {
		return "nothing"
	}
	switch data[0] {
	case '[':
		return "an array"
	case '"':
		return "a string"
	case 't', 'f':
		return "a boolean"
	case 'n':
		return "null"
	default:
		return "a number"
	}
}

func durationMS(d time.Duration) int64 {
	ms := int64(d / time.Millisecond)
	if d%time.Millisecond != 0 {
		ms++
	}
	if ms < 1 {
		ms = 1
	}
	return ms
}

// Tool is a tool this host serves on its connection (Options.Tools). The runtime checks the
// arguments against Spec().InputSchema, the grants and the policy before Invoke is called, and
// records the result; Invoke executes the call. progress sends a stream item, which the runtime
// forwards to subscribers as an ephemeral tool.progress event; it does nothing once Invoke
// returned. ctx is cancelled when the runtime sends a cancel notification, at the call's
// deadline, and when the client closes.
//
// A returned *Error is sent as it is; the runtime passes through tool_failed,
// validation_failed, stale_revision, not_found, cancelled, isolation_unavailable, internal and
// x_ codes and turns any other into tool_failed (section 4.4). Any other error is sent as
// tool_failed.
type Tool interface {
	Spec() ToolSpec
	Invoke(ctx context.Context, call ToolCall, progress func(any)) (ToolResult, error)
}

// ToolFunc is the Invoke of a tool.
type ToolFunc func(ctx context.Context, call ToolCall, progress func(any)) (ToolResult, error)

type funcTool struct {
	spec ToolSpec
	fn   ToolFunc
}

func (t *funcTool) Spec() ToolSpec { return t.spec }

func (t *funcTool) Invoke(ctx context.Context, call ToolCall, progress func(any)) (ToolResult, error) {
	return t.fn(ctx, call, progress)
}

// NewTool is a Tool with the spec and the function.
func NewTool(spec ToolSpec, fn ToolFunc) Tool {
	return &funcTool{spec: spec, fn: fn}
}

// ToolCall is one invoke of a served tool (section 7.3).
type ToolCall struct {
	// ID of the invoke request: unique per attempt.
	ID string
	// Run the call belongs to.
	Run string
	// Effect the call executes; the same in every attempt.
	Effect string
	// Tool is the tool's name.
	Tool string
	// Args are the arguments, validated against the input schema.
	Args json.RawMessage
	// Workspace is the scoped handle of the call's workspace, when it has one.
	Workspace *WorkspaceHandle
	// Deadline is when the runtime stops waiting for the reply.
	Deadline time.Time
}

// Decode decodes the arguments into v.
func (c ToolCall) Decode(v any) error { return decodeRaw(c.Args, v) }

// ToolResult is what a tool returns: a value (nil means null) and evidence, which the engine
// binds to the call and the workspace revision.
type ToolResult struct {
	Value    any
	Evidence []Evidence
}

// Model is a model provider this host serves on its connection (Options.Models). Runs bind a
// model role to it by name (ModelBinding.Provider). Call returns the complete output, by
// convention a ChatOutput for a ChatRequest; delta sends a stream item (by convention a
// ChatDelta), which subscribers see as an ephemeral model.delta event. ctx is cancelled as for
// tools. A returned *Error is sent as it is (the runtime passes through model_failed,
// validation_failed, cancelled, internal and x_ codes); any other error is sent as
// model_failed. Credentials are the provider's own business: never put them in the run
// configuration.
type Model interface {
	Call(ctx context.Context, call ModelCall, delta func(any)) (any, error)
}

// ModelFunc adapts a function to Model.
type ModelFunc func(ctx context.Context, call ModelCall, delta func(any)) (any, error)

// Call calls f.
func (f ModelFunc) Call(ctx context.Context, call ModelCall, delta func(any)) (any, error) {
	return f(ctx, call, delta)
}

// ModelCall is one invoke of a served model provider.
type ModelCall struct {
	// ID of the invoke request: unique per attempt.
	ID string
	// Run the call belongs to.
	Run string
	// Effect the call executes.
	Effect string
	// Provider is the name the host serves the model under.
	Provider string
	// Role is the model role the controller named.
	Role string
	// Model is the provider's model identifier from the run configuration.
	Model string
	// Options are the provider options from the run configuration.
	Options json.RawMessage
	// Args are the request, by convention a ChatRequest.
	Args json.RawMessage
	// Deadline is when the runtime stops waiting for the reply.
	Deadline time.Time
}

// Decode decodes the request into v.
func (c ModelCall) Decode(v any) error { return decodeRaw(c.Args, v) }

// Chat decodes the request as the canonical ChatRequest.
func (c ModelCall) Chat() (ChatRequest, error) {
	var request ChatRequest
	err := decodeRaw(c.Args, &request)
	return request, err
}

// Policy is a policy this host serves (Options.Policies); runs refer to it with
// HostPolicy(name). The runtime asks it before every tool action that passed the grants check.
// An error, or a decision that is not allow, deny or defer, denies (section 7.8). A policy
// cannot widen the grants of a run.
type Policy interface {
	Decide(ctx context.Context, query PolicyQuery) (PolicyDecision, error)
}

// PolicyFunc adapts a function to Policy.
type PolicyFunc func(ctx context.Context, query PolicyQuery) (PolicyDecision, error)

// Decide calls f.
func (f PolicyFunc) Decide(ctx context.Context, query PolicyQuery) (PolicyDecision, error) {
	return f(ctx, query)
}

// PolicyQuery is the tool action a policy decides about.
type PolicyQuery struct {
	// Run the action belongs to. Not part of the wire query; it is the run of the invoke.
	Run string `json:"-"`
	// Effect is the effect ID of the action.
	Effect string `json:"effect"`
	// Tool the action names.
	Tool string `json:"tool"`
	// Args are the exact arguments.
	Args json.RawMessage `json:"args"`
	// ArgsHash is the digest of the RFC 8785 canonical form of Args.
	ArgsHash string `json:"args_hash"`
	// Effects are the tool's declared effects.
	Effects []string `json:"effects"`
	// Workspace and WorkspaceRevision are where the action runs.
	Workspace         string `json:"workspace,omitempty"`
	WorkspaceRevision string `json:"workspace_revision,omitempty"`
	// Paths the call touches, when the tool can tell.
	Paths []string `json:"paths,omitempty"`
	// PatchRef is the diff the call would apply, when it is a patch.
	PatchRef string `json:"patch_ref,omitempty"`
}

// Decode decodes the tool arguments into v.
func (q PolicyQuery) Decode(v any) error { return decodeRaw(q.Args, v) }

// PolicyDecision is a policy's answer.
type PolicyDecision struct {
	// Decision is "allow", "deny" or "defer" (an approval request).
	Decision string `json:"decision"`
	// Reason is reported in policy.decided.
	Reason string `json:"reason,omitempty"`
	// DeadlineMS is, with defer, when the approval request expires.
	DeadlineMS int64 `json:"deadline_ms,omitempty"`
}

// PolicyAllow lets the action run.
func PolicyAllow(reason string) PolicyDecision {
	return PolicyDecision{Decision: DecisionAllow, Reason: reason}
}

// PolicyDeny refuses the action.
func PolicyDeny(reason string) PolicyDecision {
	return PolicyDecision{Decision: DecisionDeny, Reason: reason}
}

// PolicyDefer asks the host for approval (an approval request); deadline zero means it never
// expires.
func PolicyDefer(reason string, deadline time.Duration) PolicyDecision {
	decision := PolicyDecision{Decision: DecisionDefer, Reason: reason}
	if deadline > 0 {
		decision.DeadlineMS = durationMS(deadline)
	}
	return decision
}
