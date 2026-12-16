package reins

import (
	"context"
	"encoding/json"
	"fmt"
	"regexp"
	"runtime"
	"sync"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
	"github.com/aryehlev/reins/bindings/go/internal/schema"
)

// DefaultJournalLimit is the default bound of a script's journal: 1 MiB of serialized JSON.
const DefaultJournalLimit = 1 << 20

// ScriptFunc is a controller written as straight-line code. It asks for actions through the
// ScriptContext and ends the run by returning Success, SuccessIn, Blocked or Fail. An error
// (for example a failed action passed up) fails the run with blocked and the error in
// data.cause.
type ScriptFunc func(ctx *ScriptContext) (Outcome, error)

// ScriptController runs a ScriptFunc by deterministic journal replay, with the journal format
// of the Rust reference implementation (reins_core::script): a state written by either can be
// continued by the other.
//
// The controller state holds a journal, one entry per completed action: the controller event
// as it arrived (type, name, value or error, evidence) plus "args", the "sha256:..." digest of
// the RFC 8785 form of the arguments the script asked with. While an action is outstanding the
// state also holds "pending": {"type", "name"?, "args"}. On every decide request the controller
// appends the outcome of the pending action to the journal and runs the script from the
// beginning: a ScriptContext call that has a journal entry returns the recorded outcome at
// once; the first one without an entry becomes the decision's action, and the script is
// suspended there (its goroutine ends with runtime.Goexit, so its deferred calls run). When the
// script returns, its outcome becomes finish or fail.
//
// # The determinism rule
//
// Given the same task input and the same outcomes, a script must ask for the same actions in
// the same order with the same arguments: no clock, random numbers, environment, files or
// network, nothing that the engine does not record. When a replay asks for something the
// journal does not record, the decision fails with internal ("the script is not deterministic
// ...") and the run with controller_failed. A script must call its ScriptContext only from its
// own goroutine and must not block on anything else; a script that blocks is stopped by the
// decide deadline (Go cannot detect it the way the Rust controller detects a foreign await).
//
// # Capabilities
//
// A script uses emit, input, checkpoint and workspaces besides the base capabilities. It ignores
// signals and the budget of a decide request (a signal's arrival is not part of the journal).
// When the host negotiated verify, a finish that the verification gate rejects arrives as a
// finish event: the script then ends the run with fail and the gate's error, which is what a
// run without verify does.
type ScriptController struct {
	script ScriptFunc
	limit  int
}

// Script is a controller from a script.
func Script(script ScriptFunc) *ScriptController {
	return &ScriptController{script: script, limit: DefaultJournalLimit}
}

// WithJournalLimit is the controller with the serialized state bounded to bytes.
func (s *ScriptController) WithJournalLimit(bytes int) *ScriptController {
	copied := *s
	copied.limit = bytes
	return &copied
}

// ScriptCapabilities are the protocol capabilities a script controller uses, the same as the
// Rust script controller's: not signal (a signal is not part of the journal), verify, budget or
// children.
var ScriptCapabilities = []string{CapModel, CapTool, CapFinish, CapFail, CapEmit, CapInput, CapCheckpoint, CapWorkspaces}

// Capabilities are ScriptCapabilities (CapabilityDeclarer): Connect without
// Options.Capabilities offers no more on a connection that serves a script.
func (s *ScriptController) Capabilities() []string {
	return append([]string(nil), ScriptCapabilities...)
}

// Outcome is how a script ends the run. Build it with the ScriptContext's Success, SuccessIn,
// Blocked or Fail.
type Outcome struct {
	set       bool
	output    json.RawMessage
	workspace string
	failure   *Error
}

// ToolOutcome is the value and the bound evidence of a tool action.
type ToolOutcome struct {
	Value    json.RawMessage
	Evidence []BoundEvidence
}

// Decode decodes the value into v.
func (t ToolOutcome) Decode(v any) error { return decodeRaw(t.Value, v) }

// ScriptContext is what a script receives: the task input and the actions.
type ScriptContext struct {
	input json.RawMessage
	run   string

	mu     sync.Mutex
	replay *replay
}

type scriptRequest struct {
	kind   string
	name   *string
	args   string
	action Action
}

type scriptEmit struct {
	name string
	data json.RawMessage
}

type replay struct {
	journal   []any
	cursor    int
	requested *scriptRequest
	emits     []scriptEmit
	broken    *Error
}

func scriptInternal(format string, args ...any) *Error {
	return &Error{Code: CodeInternal, Message: fmt.Sprintf(format, args...)}
}

func notDeterministic(format string, args ...any) *Error {
	return scriptInternal("the script is not deterministic: "+format, args...)
}

var (
	namePattern = regexp.MustCompile(`^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$`)
	idPattern   = regexp.MustCompile(`^[!-~]{1,200}$`)
)

func checkName(text string) error {
	if !namePattern.MatchString(text) {
		return scriptInternal("%s is not a valid name", jsonx.RustDebug(text))
	}
	return nil
}

func checkWorkspace(workspace string) error {
	if !idPattern.MatchString(workspace) {
		return scriptInternal("%s is not a workspace ID", jsonx.RustDebug(workspace))
	}
	return nil
}

// scriptArgs is args as a JSON object: null is {}, anything else that is not an object is an
// error.
func scriptArgs(args any, what string) (map[string]any, error) {
	data, err := raw(args)
	if err != nil {
		return nil, scriptInternal("the arguments of %s cannot be encoded: %v", what, err)
	}
	value, err := jsonx.Decode(data)
	if err != nil {
		return nil, scriptInternal("the arguments of %s cannot be encoded: %v", what, err)
	}
	switch value := value.(type) {
	case nil:
		return map[string]any{}, nil
	case map[string]any:
		return value, nil
	default:
		return nil, scriptInternal("the arguments of %s must be a JSON object, not %s", what, jsonx.SerdeText(value))
	}
}

func argsDigest(args map[string]any) string {
	return jsonx.Digest([]byte(jsonx.CanonicalValue(args)))
}

func member(value any, key string) (any, bool) {
	object, ok := value.(map[string]any)
	if !ok {
		return nil, false
	}
	found, ok := object[key]
	return found, ok
}

func stringMember(value any, key string) (string, bool) {
	found, _ := member(value, key)
	text, ok := found.(string)
	return text, ok
}

// Task is the task input, identical in every replay.
func (s *ScriptContext) Task() json.RawMessage { return s.input }

// DecodeTask decodes the task input into v.
func (s *ScriptContext) DecodeTask(v any) error { return decodeRaw(s.input, v) }

// Run is the run's ID.
func (s *ScriptContext) Run() string { return s.run }

// perform returns the journaled outcome of the next action, or suspends the script at it.
func (s *ScriptContext) perform(request scriptRequest) (any, error) {
	s.mu.Lock()
	r := s.replay
	if r.broken != nil || r.requested != nil {
		s.mu.Unlock()
		runtime.Goexit()
	}
	if r.cursor < len(r.journal) {
		entry := r.journal[r.cursor]
		position := r.cursor
		r.cursor++
		entryType, _ := member(entry, "type")
		entryName, hasName := stringMember(entry, "name")
		entryArgs, hasArgs := member(entry, "args")
		sameName := (request.name == nil && !hasName) || (request.name != nil && hasName && *request.name == entryName)
		if entryType == request.kind && sameName && entryArgs == request.args {
			s.mu.Unlock()
			if failure, failed := member(entry, "error"); failed {
				return nil, journaledError(failure)
			}
			return entry, nil
		}
		askedName := "-"
		if request.name != nil {
			askedName = *request.name
		}
		recordedType, ok := entryType.(string)
		if !ok {
			recordedType = "?"
		}
		recordedName := "-"
		if hasName {
			recordedName = entryName
		}
		recordedArgs, ok := entryArgs.(string)
		if !ok || !hasArgs {
			recordedArgs = "?"
		}
		r.broken = notDeterministic("step %d asked for %s %s with arguments %s, but the journal records %s %s with arguments %s",
			position+1, request.kind, askedName, request.args, recordedType, recordedName, recordedArgs)
		s.mu.Unlock()
		runtime.Goexit()
	}
	r.requested = &request
	s.mu.Unlock()
	runtime.Goexit()
	return nil, nil
}

// withoutNulls is a copy of an object without the named members whose value is null: the Rust
// controller reads a journal with serde, for which a null optional member is an absent one.
func withoutNulls(value any, optional ...string) any {
	object, ok := value.(map[string]any)
	if !ok {
		return value
	}
	copied := make(map[string]any, len(object))
	for key, member := range object {
		copied[key] = member
	}
	for _, key := range optional {
		if member, present := copied[key]; present && member == nil {
			delete(copied, key)
		}
	}
	return copied
}

// journaledError is the error a journal entry records.
func journaledError(failure any) *Error {
	failure = withoutNulls(failure, "retryable", "data")
	if schema.Default().Validate(schema.Def("common.schema.json", "Error"), failure) != nil {
		return scriptInternal("the journal holds an unreadable error")
	}
	data, err := json.Marshal(failure)
	if err != nil {
		return scriptInternal("the journal holds an unreadable error")
	}
	var decoded Error
	if err := json.Unmarshal(data, &decoded); err != nil {
		return scriptInternal("the journal holds an unreadable error")
	}
	return &decoded
}

func entryValue(entry any) json.RawMessage {
	value, ok := member(entry, "value")
	if !ok {
		return json.RawMessage("null")
	}
	data, err := json.Marshal(value)
	if err != nil {
		return json.RawMessage("null")
	}
	return data
}

// Model asks the model role for output (a model action) and returns the complete output.
func (s *ScriptContext) Model(role string, args any) (json.RawMessage, error) {
	object, err := scriptArgs(args, "a model call")
	if err != nil {
		return nil, err
	}
	if err := checkName(role); err != nil {
		return nil, err
	}
	name := role
	entry, err := s.perform(scriptRequest{
		kind: ActionModel, name: &name, args: argsDigest(object),
		action: Action{Type: ActionModel, Name: role, Args: object},
	})
	if err != nil {
		return nil, err
	}
	return entryValue(entry), nil
}

// Tool executes the tool on the run's default workspace and returns its value and evidence.
func (s *ScriptContext) Tool(name string, args any) (ToolOutcome, error) {
	return s.toolOn("", name, args)
}

// ToolIn executes the tool on a workspace of the run (capability workspaces).
func (s *ScriptContext) ToolIn(workspace, name string, args any) (ToolOutcome, error) {
	if err := checkWorkspace(workspace); err != nil {
		return ToolOutcome{}, err
	}
	return s.toolOn(workspace, name, args)
}

func (s *ScriptContext) toolOn(workspace, name string, args any) (ToolOutcome, error) {
	object, err := scriptArgs(args, "a tool call")
	if err != nil {
		return ToolOutcome{}, err
	}
	if err := checkName(name); err != nil {
		return ToolOutcome{}, err
	}
	// The workspace is part of what is asked for.
	keyed := object
	if workspace != "" {
		keyed = make(map[string]any, len(object)+1)
		for key, value := range object {
			keyed[key] = value
		}
		keyed["\u0000workspace"] = workspace
	}
	tool := name
	entry, err := s.perform(scriptRequest{
		kind: ActionTool, name: &tool, args: argsDigest(keyed),
		action: Action{Type: ActionTool, Name: name, Args: object, Workspace: workspace},
	})
	if err != nil {
		return ToolOutcome{}, err
	}
	outcome := ToolOutcome{Value: entryValue(entry)}
	if evidence, ok := member(entry, "evidence"); ok {
		outcome.Evidence = journaledEvidence(evidence)
	}
	return outcome, nil
}

func journaledEvidence(evidence any) []BoundEvidence {
	items, ok := evidence.([]any)
	if !ok {
		return nil
	}
	items = append(make([]any, 0, len(items)), items...)
	for index, item := range items {
		items[index] = withoutNulls(item, "summary", "workspace", "revision")
		if schema.Default().Validate(schema.Def("common.schema.json", "BoundEvidence"), items[index]) != nil {
			return nil
		}
	}
	data, err := json.Marshal(items)
	if err != nil {
		return nil
	}
	var decoded []BoundEvidence
	if json.Unmarshal(data, &decoded) != nil {
		return nil
	}
	return decoded
}

// Input asks the host for information and suspends the run until it answers (capability
// input); it returns the host's value.
func (s *ScriptContext) Input(prompt string) (json.RawMessage, error) {
	args := map[string]any{"prompt": prompt}
	entry, err := s.perform(scriptRequest{
		kind: ActionInput, args: argsDigest(args),
		action: Action{Type: ActionInput, Prompt: prompt},
	})
	if err != nil {
		return nil, err
	}
	return entryValue(entry), nil
}

// Checkpoint records an explicit recovery point (capability checkpoint). It takes at most one
// label; without one the checkpoint has none.
func (s *ScriptContext) Checkpoint(label ...string) error {
	args := map[string]any{"label": nil}
	action := Action{Type: ActionCheckpoint}
	if len(label) > 0 {
		args["label"] = label[0]
		text := label[0]
		action.Label = &text
	}
	_, err := s.perform(scriptRequest{kind: ActionCheckpoint, args: argsDigest(args), action: action})
	return err
}

// Emit publishes a custom event with the next decision (capability emit), with data when one
// is given. Events emitted while recorded steps are replayed were published when those steps
// were decided and are not repeated.
func (s *ScriptContext) Emit(name string, data ...any) {
	s.mu.Lock()
	defer s.mu.Unlock()
	r := s.replay
	if r.cursor != len(r.journal) || r.requested != nil || r.broken != nil {
		return
	}
	item := scriptEmit{name: name}
	if len(data) > 0 {
		encoded, err := raw(data[0])
		if err != nil {
			r.broken = scriptInternal("the data of the custom event %s cannot be encoded: %v", name, err)
			return
		}
		item.data = encoded
	}
	r.emits = append(r.emits, item)
}

// Success ends the run with finish and the output.
func (s *ScriptContext) Success(output any) (Outcome, error) {
	data, err := raw(output)
	if err != nil {
		return Outcome{}, scriptInternal("the output cannot be encoded: %v", err)
	}
	return Outcome{set: true, output: data}, nil
}

// SuccessIn ends the run with finish for the candidate revision of a workspace (capability
// workspaces).
func (s *ScriptContext) SuccessIn(workspace string, output any) (Outcome, error) {
	if err := checkWorkspace(workspace); err != nil {
		return Outcome{}, err
	}
	outcome, err := s.Success(output)
	outcome.workspace = workspace
	return outcome, err
}

// Blocked gives up: fail with blocked, the reason and data (an object becomes data; nil means
// none; any other value becomes data.detail).
func (s *ScriptContext) Blocked(reason string, data any) (Outcome, error) {
	failure := &Error{Code: CodeBlocked, Message: reason}
	encoded, err := raw(data)
	if err != nil {
		return Outcome{}, scriptInternal("the data cannot be encoded: %v", err)
	}
	value, err := jsonx.Decode(encoded)
	if err != nil {
		return Outcome{}, scriptInternal("the data cannot be encoded: %v", err)
	}
	switch value := value.(type) {
	case nil:
	case map[string]any:
		failure.Data = value
	default:
		failure.Data = map[string]any{"detail": value}
	}
	return Outcome{set: true, failure: failure}, nil
}

// Fail ends the run with fail and the error.
func (s *ScriptContext) Fail(failure *Error) (Outcome, error) {
	if failure == nil {
		return Outcome{}, scriptInternal("Fail needs an error")
	}
	return Outcome{set: true, failure: failure}, nil
}

// Decide runs the script for one decide request.
func (s *ScriptController) Decide(ctx context.Context, call DecideCall) (Decision, error) {
	return s.decide(ctx, call)
}

// DecideNow is Decide without a context.
func (s *ScriptController) DecideNow(call DecideCall) (Decision, error) {
	return s.decide(context.Background(), call)
}

func (s *ScriptController) decide(ctx context.Context, call DecideCall) (Decision, error) {
	stateValue, err := jsonx.Decode(nonEmpty(call.State, "{}"))
	if err != nil {
		return Decision{}, scriptInternal("the controller state cannot be read: %v", err)
	}
	state, ok := stateValue.(map[string]any)
	if !ok {
		return Decision{}, scriptInternal("the controller state is not an object")
	}
	var journal []any
	switch recorded := state["journal"].(type) {
	case nil:
		if _, present := state["journal"]; present {
			return Decision{}, scriptInternal("the script state has no journal")
		}
		journal = []any{}
	case []any:
		journal = recorded
	default:
		return Decision{}, scriptInternal("the script state has no journal")
	}

	// The outcome of the previous action completes the pending journal entry.
	pending, hasPending := state["pending"]
	switch {
	case call.Event.Type == EventTypeStart && !hasPending:
	case call.Event.Type == EventTypeStart:
		return Decision{}, scriptInternal("a start event for a script that already ran")
	case hasPending:
		wire, err := call.Event.raw()
		if err != nil {
			return Decision{}, scriptInternal("the event cannot be journaled")
		}
		decoded, err := jsonx.Decode(wire)
		entry, isObject := decoded.(map[string]any)
		if err != nil || !isObject {
			return Decision{}, scriptInternal("the event cannot be journaled")
		}
		entryType, hasType := entry["type"]
		pendingType, hasPendingType := member(pending, "type")
		entryName, hasName := entry["name"]
		pendingName, hasPendingName := member(pending, "name")
		if hasType != hasPendingType || !jsonx.Equal(entryType, pendingType) ||
			hasName != hasPendingName || !jsonx.Equal(entryName, pendingName) {
			waited, ok := pendingType.(string)
			if !ok {
				waited = "?"
			}
			return Decision{}, notDeterministic("the outcome of %s arrived while the script waited for %s", call.Event.Type, waited)
		}
		args, ok := member(pending, "args")
		if !ok {
			args = nil
		}
		entry["args"] = args
		journal = append(journal, entry)
	case call.Event.Type == EventTypeFinish && call.Event.Error != nil:
		// A finish the verification gate rejected (capability verify): the run fails with the
		// gate's error, as it does when verify is not negotiated.
		return Decision{State: map[string]any{"journal": journal}, Action: FailWith(call.Event.Error)}, nil
	default:
		return Decision{}, scriptInternal("a %s event without a pending script action", call.Event.Type)
	}

	r := &replay{journal: journal}
	sc := &ScriptContext{input: nonEmpty(call.Input, "null"), run: call.Run, replay: r}
	type finished struct {
		outcome  Outcome
		err      error
		returned bool
		panicked any
	}
	done := make(chan finished, 1)
	go func() {
		var result finished
		defer func() {
			if recovered := recover(); recovered != nil {
				result.panicked = recovered
			}
			done <- result
		}()
		result.outcome, result.err = s.script(sc)
		result.returned = true
	}()
	var result finished
	select {
	case result = <-done:
	case <-ctx.Done():
		return Decision{}, ctx.Err()
	}
	sc.mu.Lock()
	defer sc.mu.Unlock()
	if r.broken != nil {
		return Decision{}, r.broken
	}
	if result.panicked != nil {
		return Decision{}, scriptInternal("the script panicked: %v", result.panicked)
	}
	var action Action
	var next map[string]any
	switch {
	case result.returned:
		if r.cursor < len(r.journal) {
			return Decision{}, notDeterministic("the script ended after %d steps, but the journal records %d", r.cursor, len(r.journal))
		}
		switch {
		case result.err != nil:
			cause := errorFor(result.err, CodeInternal)
			action = FailWith(&Error{
				Code:    CodeBlocked,
				Message: "a script action failed: " + cause.Message,
				Data:    map[string]any{"cause": cause},
			})
		case !result.outcome.set:
			return Decision{}, scriptInternal("the script returned no outcome; end it with Success, SuccessIn, Blocked or Fail")
		case result.outcome.failure != nil:
			action = FailWith(result.outcome.failure)
		default:
			action = Action{Type: ActionFinish, Output: result.outcome.output, Workspace: result.outcome.workspace}
		}
	case r.requested != nil:
		action = r.requested.action
		next = map[string]any{"type": r.requested.kind, "args": r.requested.args}
		if r.requested.name != nil {
			next["name"] = *r.requested.name
		}
	default:
		return Decision{}, scriptInternal("the script awaited something other than its context; scripts may only await ctx calls")
	}
	newState := map[string]any{"journal": r.journal}
	if next != nil {
		newState["pending"] = next
	}
	stateTree, err := jsonx.Decode(mustJSON(newState))
	if err != nil {
		return Decision{}, scriptInternal("the script state cannot be encoded: %v", err)
	}
	if size := len(jsonx.SerdeText(stateTree)); size > s.limit {
		return Decision{}, scriptInternal("the script journal needs %d bytes, more than its limit of %d bytes", size, s.limit)
	}
	decision := Decision{State: newState, Action: action}
	for _, item := range r.emits {
		if err := checkName(item.name); err != nil {
			return Decision{}, err
		}
		emitted := EmitItem{Name: item.name}
		if item.data != nil {
			emitted.Data = item.data
		}
		decision.Emit = append(decision.Emit, emitted)
	}
	return decision, nil
}

func nonEmpty(data json.RawMessage, fallback string) json.RawMessage {
	if len(data) == 0 {
		return json.RawMessage(fallback)
	}
	return data
}

func mustJSON(value any) []byte {
	data, err := json.Marshal(value)
	if err != nil {
		return []byte("null")
	}
	return data
}
