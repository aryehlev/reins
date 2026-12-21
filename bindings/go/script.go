package reins

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"regexp"
	"runtime"
	"sort"
	"sync"
	"sync/atomic"
	"time"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
	"github.com/aryehlev/reins/bindings/go/internal/schema"
)

// DefaultJournalLimit is the default bound of a script's state: 1 MiB of its RFC 8785 form
// (section 6.8.7).
const DefaultJournalLimit = 1 << 20

// MinJournalLimit and MaxJournalLimit are the bounds WithJournalLimit clamps into.
const (
	MinJournalLimit = 1 << 10
	MaxJournalLimit = 8 << 20
)

// The data.reason of the internal error a script controller fails a decide call with
// (section 6.8.7). Programs branch on the code and this reason; messages are for people.
const (
	// ScriptNotDeterministic: a replayed action differs from journal entry data.step, or the
	// script ended after data.step actions while the journal records more.
	ScriptNotDeterministic = "not_deterministic"
	// ScriptUnexpectedEvent: the event does not answer the pending action.
	ScriptUnexpectedEvent = "unexpected_event"
	// ScriptBadJournal: the state is not a script's state.
	ScriptBadJournal = "bad_journal"
	// ScriptBadArguments: the script asked for an action it cannot describe (arguments that
	// are not an object or null, a bad name, workspace or input schema, or a custom event with
	// a bad name). The script does not see it as an error it could handle.
	ScriptBadArguments = "bad_arguments"
	// ScriptAwaitedOutside: the script stopped without asking its context for an action or
	// returning (it ended its goroutine itself, with runtime.Goexit), or it stayed blocked on
	// something other than its context for the blocked limit (WithBlockedLimit).
	ScriptAwaitedOutside = "awaited_outside"
	// ScriptJournalLimit: the state of the reply would be longer than the bound, data.limit;
	// data.size is its length.
	ScriptJournalLimit = "journal_limit"
)

// ScriptErrorReason is the data.reason of an internal error that a script controller failed
// a decide call with, or "" for any other error.
func ScriptErrorReason(err error) string {
	var failure *Error
	if !errors.As(err, &failure) || failure == nil || failure.Code != CodeInternal {
		return ""
	}
	reason, _ := failure.Data["reason"].(string)
	return reason
}

// ScriptFunc is a controller written as straight-line code. It asks for actions through the
// ScriptContext and ends the run by returning Success, SuccessIn, Blocked or Fail. An error
// (for example a failed action passed up) fails the run with blocked and the error in
// data.cause.
type ScriptFunc func(ctx *ScriptContext) (Outcome, error)

// ScriptController runs a ScriptFunc by deterministic journal replay, as section 6.8 of the
// specification defines it: the state, the entries and the argument digests are those of every
// other implementation (the Rust reference reins_core::script, Python and TypeScript), so a
// state written by one can be continued by another.
//
// The controller state is {"journal": [...], "pending"?: {...}}. The journal holds one entry
// per completed action: the controller event as it arrived, without its null members (value
// apart), plus "args", the "sha256:..." digest of the RFC 8785 form of what the script asked
// with. While an action is outstanding the state also holds "pending": {"type", "name"?,
// "args"}. On every decide request the controller appends the outcome of the pending action
// to the journal and runs the script from the beginning: a ScriptContext call that has a
// journal entry returns the recorded outcome at once; the first one without an entry becomes
// the decision's action, and the script is suspended there (its goroutine ends with
// runtime.Goexit, so its deferred calls run). When the script returns, its outcome becomes
// finish or fail.
//
// # Errors
//
// A decide call the controller cannot answer fails with internal and data.reason, one of
// ScriptNotDeterministic (with data.step), ScriptUnexpectedEvent, ScriptBadJournal,
// ScriptBadArguments, ScriptAwaitedOutside and ScriptJournalLimit (with data.limit and
// data.size); the run then fails with controller_failed. ScriptErrorReason reads it. Two
// failures are Go's own and have no reason: a script that panics, and one that returns the zero
// Outcome; both are programming errors. A script whose decide context ends first (it computed,
// or blocked where the watcher cannot see it, until the decide deadline) fails with the
// context's error.
//
// # The determinism rule
//
// Given the same task input and the same outcomes, a script must ask for the same actions in
// the same order with the same arguments: no clock, random numbers, environment, files or
// network, nothing that the engine does not record. When a replay asks for something the
// journal does not record, the decision fails with ScriptNotDeterministic. A script must call
// its ScriptContext only from its own goroutine and must not block on anything else.
//
// # Scripts that block
//
// In the replay a ScriptContext call either returns at once or ends the script's goroutine, so a
// correct script never waits. One that waits on something else (a channel, a lock, a sleep, a
// socket) is detected the way the Python and TypeScript controllers detect a foreign await: while
// a decision runs longer than 10 ms, a watcher samples the goroutine dump (runtime.Stack), and
// when the script's goroutine and every live goroutine it created, directly or not, stay parked
// for BlockedLimit (DefaultBlockedLimit, WithBlockedLimit), the decide call fails with internal
// and ScriptAwaitedOutside ("... (it was blocked in `chan receive` for 1s)"). A script that
// computes, or waits on a goroutine of its own that computes, is not blocked. Its limits: a
// goroutine whose creator has ended is no longer known as the script's, so a script that waits
// on it while it computes can be taken for blocked; a dump this binding cannot read (over 16 MiB,
// or a future format) detects nothing, and the decide deadline applies as before. Go cannot stop
// a goroutine: the blocked one stays parked (one per failed run).
//
// # The journal bound
//
// The state a decision writes is at most JournalLimit bytes in its RFC 8785 form
// (DefaultJournalLimit unless WithJournalLimit changes it); a longer one fails the decide call
// with ScriptJournalLimit. The results of a Join count in full, with the children's outputs,
// diffs and evidence: a script that joins large outputs needs a larger bound, or joins fewer
// children at a time.
//
// # Child runs and MCP servers that ask for input
//
// Spawn creates child runs and Join waits for them (capability children, section 6.8.9); both
// are journaled like the other actions. MCPCall calls a tool of an MCP server and answers the
// elicitation and sampling requests the server makes with Input and Model actions, then the
// companion tool mcp.<server> (section 6.8.8).
//
// # Capabilities
//
// A script uses emit, input, checkpoint, workspaces, children and deadline besides the base
// capabilities. It ignores signals and the budget of a decide request (a signal's arrival is
// not part of the journal). When the host negotiated verify, a finish that the verification
// gate rejects arrives as a finish event: the script then ends the run with fail and the gate's
// error, which is what a run without verify does.
type ScriptController struct {
	script  ScriptFunc
	limit   int
	blocked time.Duration
}

// Script is a controller from a script.
func Script(script ScriptFunc) *ScriptController {
	return &ScriptController{script: script, limit: DefaultJournalLimit, blocked: DefaultBlockedLimit}
}

// WithBlockedLimit is the controller with a script that stays blocked on something other than
// its context (a channel, a lock, a sleep, the network) for d failing its decide call at once,
// with ScriptAwaitedOutside, rather than when the decide deadline passes. 0 turns the detection
// off; any other value is clamped into MinBlockedLimit..MaxBlockedLimit. The default is
// DefaultBlockedLimit. See the section "Scripts that block" of ScriptController.
func (s *ScriptController) WithBlockedLimit(d time.Duration) *ScriptController {
	copied := *s
	copied.blocked = 0
	if d > 0 {
		copied.blocked = min(max(d, MinBlockedLimit), MaxBlockedLimit)
	}
	return &copied
}

// BlockedLimit is the blocked-script limit in effect; 0 means detection is off.
func (s *ScriptController) BlockedLimit() time.Duration { return s.blocked }

// WithJournalLimit is the controller with the state a decision writes bounded to bytes of its
// RFC 8785 form, clamped into MinJournalLimit..MaxJournalLimit.
func (s *ScriptController) WithJournalLimit(bytes int) *ScriptController {
	copied := *s
	copied.limit = min(max(bytes, MinJournalLimit), MaxJournalLimit)
	return &copied
}

// JournalLimit is the journal bound in effect, in bytes.
func (s *ScriptController) JournalLimit() int { return s.limit }

// ScriptCapabilities are the protocol capabilities a script controller uses: those of the
// Rust script controller (not signal, since a signal is not part of the journal, nor verify or
// budget), children (Spawn and Join), run_info (ScriptContext.RunInfo, never journaled) and
// deadline, whose member a script ignores, so that its decide context ends when the runtime
// stops waiting.
var ScriptCapabilities = []string{CapModel, CapTool, CapFinish, CapFail, CapEmit, CapInput, CapCheckpoint, CapWorkspaces, CapChildren, CapRunInfo, CapDeadline}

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
	input   json.RawMessage
	run     string
	runInfo *RunInfo

	mu     sync.Mutex
	replay *replay
	// finishing are the workspaces SuccessIn selected for the run's outcome (Trial.Close
	// leaves them).
	finishing []string
	// discarded are the workspaces the script asked to discard (the tool workspace.discard
	// through ToolIn, Trial.Tool or Trial.Discard); Trial.Close does not discard them again,
	// as Python and TypeScript do not.
	discarded map[string]struct{}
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

// recorded is what a journal entry records.
type recorded struct {
	value    json.RawMessage
	evidence []BoundEvidence
}

type replay struct {
	journal   []any
	cursor    int
	requested *scriptRequest
	emits     []scriptEmit
	// broken is why the replay cannot continue; the first reason is kept.
	broken *Error
}

func (r *replay) breakWith(failure *Error) {
	if r.broken == nil {
		r.broken = failure
	}
}

// scriptInternal is the internal error of a script controller, with data.reason and data's
// other members.
func scriptInternal(reason string, data map[string]any, format string, args ...any) *Error {
	members := map[string]any{"reason": reason}
	for key, value := range data {
		members[key] = value
	}
	return &Error{Code: CodeInternal, Message: fmt.Sprintf(format, args...), Data: members}
}

func notDeterministic(step int, format string, args ...any) *Error {
	return scriptInternal(ScriptNotDeterministic, map[string]any{"step": step},
		"the script is not deterministic: "+format, args...)
}

func badArguments(format string, args ...any) *Error {
	return scriptInternal(ScriptBadArguments, nil, format, args...)
}

func badJournal(format string, args ...any) *Error {
	return scriptInternal(ScriptBadJournal, nil, format, args...)
}

func unexpectedEvent(format string, args ...any) *Error {
	return scriptInternal(ScriptUnexpectedEvent, nil, format, args...)
}

var (
	namePattern   = regexp.MustCompile(`^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$`)
	idPattern     = regexp.MustCompile(`^[!-~]{1,200}$`)
	digestPattern = regexp.MustCompile(`^sha256:[0-9a-f]{64}$`)
)

func checkName(text string) *Error {
	if !namePattern.MatchString(text) {
		return badArguments("%s is not a valid name", jsonx.Quote(text))
	}
	return nil
}

func checkWorkspace(workspace string) *Error {
	if !idPattern.MatchString(workspace) {
		return badArguments("%s is not a workspace ID", jsonx.Quote(workspace))
	}
	return nil
}

// decodedValue is value as a decoded JSON tree.
func decodedValue(value any) (any, error) {
	data, err := raw(value)
	if err != nil {
		return nil, err
	}
	return jsonx.Decode(data)
}

// scriptArgs is args as a JSON object: null is {}; anything else that is not an object is
// bad_arguments.
func scriptArgs(args any, what string) (map[string]any, *Error) {
	value, err := decodedValue(args)
	if err != nil {
		return nil, badArguments("the arguments of %s cannot be encoded: %v", what, err)
	}
	switch value := value.(type) {
	case nil:
		return map[string]any{}, nil
	case map[string]any:
		return value, nil
	default:
		return nil, badArguments("the arguments of %s must be a JSON object, not %s", what, jsonx.SerdeText(value))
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

// refuse stops the replay with failure (the decide call fails with it) and never returns.
func (s *ScriptContext) refuse(failure *Error) {
	s.mu.Lock()
	s.replay.breakWith(failure)
	s.mu.Unlock()
	runtime.Goexit()
}

// perform returns the journaled outcome of the next action, or suspends the script at it.
func (s *ScriptContext) perform(request scriptRequest) (recorded, error) {
	s.mu.Lock()
	r := s.replay
	if r.broken != nil || r.requested != nil {
		s.mu.Unlock()
		runtime.Goexit()
	}
	if r.cursor == len(r.journal) {
		r.requested = &request
		s.mu.Unlock()
		runtime.Goexit()
	}
	entry := r.journal[r.cursor]
	position := r.cursor
	r.cursor++
	entryType, hasType := stringMember(entry, "type")
	entryName, hasName := stringMember(entry, "name")
	entryArgs, hasArgs := stringMember(entry, "args")
	sameName := (request.name == nil && !hasName) || (request.name != nil && hasName && *request.name == entryName)
	if !hasType || entryType != request.kind || !sameName || !hasArgs || entryArgs != request.args {
		askedName := "-"
		if request.name != nil {
			askedName = *request.name
		}
		if !hasType {
			entryType = "?"
		}
		if !hasName {
			entryName = "-"
		}
		if !hasArgs {
			entryArgs = "?"
		}
		r.breakWith(notDeterministic(position, "step %d asked for %s %s with arguments %s, but the journal records %s %s with arguments %s",
			position+1, request.kind, askedName, request.args, entryType, entryName, entryArgs))
		s.mu.Unlock()
		runtime.Goexit()
	}
	outcome, failure, unreadable := readEntry(entry, position)
	if unreadable != nil {
		r.breakWith(unreadable)
		s.mu.Unlock()
		runtime.Goexit()
	}
	s.mu.Unlock()
	if failure != nil {
		return recorded{}, failure
	}
	return outcome, nil
}

// withoutNulls is a copy of an object without the named members whose value is null (all of
// them when none is named but value): a reader treats them as absent (section 6.8.3).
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

// readEntry is the outcome a journal entry records: its value and evidence, or the error it
// records; unreadable is bad_journal when the error or the evidence cannot be read.
func readEntry(entry any, position int) (outcome recorded, failure *Error, unreadable *Error) {
	if recordedError, present := member(entry, "error"); present && recordedError != nil {
		decoded, ok := journaledError(recordedError)
		if !ok {
			return recorded{}, nil, badJournal("journal entry %d holds an unreadable error", position)
		}
		return recorded{}, decoded, nil
	}
	outcome.value = json.RawMessage("null")
	if value, present := member(entry, "value"); present {
		if data, err := json.Marshal(value); err == nil {
			outcome.value = data
		}
	}
	if evidence, present := member(entry, "evidence"); present && evidence != nil {
		decoded, ok := journaledEvidence(evidence)
		if !ok {
			return recorded{}, nil, badJournal("journal entry %d holds unreadable evidence", position)
		}
		outcome.evidence = decoded
	}
	return outcome, nil, nil
}

// journaledError is the error a journal entry records, if it is an error object.
func journaledError(failure any) (*Error, bool) {
	failure = withoutNulls(failure, "retryable", "data")
	if schema.Default().Validate(schema.Def("common.schema.json", "Error"), failure) != nil {
		return nil, false
	}
	data, err := json.Marshal(failure)
	if err != nil {
		return nil, false
	}
	var decoded Error
	if err := json.Unmarshal(data, &decoded); err != nil {
		return nil, false
	}
	return &decoded, true
}

// journaledEvidence is the evidence a journal entry records, if it is a list of bound evidence.
// The list is not nil, even when empty.
func journaledEvidence(evidence any) ([]BoundEvidence, bool) {
	items, ok := evidence.([]any)
	if !ok {
		return nil, false
	}
	items = append(make([]any, 0, len(items)), items...)
	for index, item := range items {
		items[index] = withoutNulls(item, "summary", "workspace", "revision")
		if schema.Default().Validate(schema.Def("common.schema.json", "BoundEvidence"), items[index]) != nil {
			return nil, false
		}
	}
	data, err := json.Marshal(items)
	if err != nil {
		return nil, false
	}
	decoded := []BoundEvidence{}
	if json.Unmarshal(data, &decoded) != nil {
		return nil, false
	}
	return decoded, true
}

// Model asks the model role for output (a model action) and returns the complete output.
// Arguments that are neither a JSON object nor nil, or a role that is not a name, fail the
// decide call (ScriptBadArguments); the script does not get an error to handle.
func (s *ScriptContext) Model(role string, args any) (json.RawMessage, error) {
	if failure := checkName(role); failure != nil {
		s.refuse(failure)
	}
	object, failure := scriptArgs(args, "a model call")
	if failure != nil {
		s.refuse(failure)
	}
	name := role
	outcome, err := s.perform(scriptRequest{
		kind: ActionModel, name: &name, args: argsDigest(object),
		action: Action{Type: ActionModel, Name: role, Args: object},
	})
	if err != nil {
		return nil, err
	}
	return outcome.value, nil
}

// Tool executes the tool on the run's default workspace and returns its value and evidence.
// Arguments that are neither a JSON object nor nil, or a name that is not a name, fail the
// decide call (ScriptBadArguments).
func (s *ScriptContext) Tool(name string, args any) (ToolOutcome, error) {
	return s.toolOn("", name, args)
}

// ToolIn executes the tool on a workspace of the run (capability workspaces). A workspace
// that is not a workspace ID fails the decide call (ScriptBadArguments).
func (s *ScriptContext) ToolIn(workspace, name string, args any) (ToolOutcome, error) {
	if failure := checkWorkspace(workspace); failure != nil {
		s.refuse(failure)
	}
	return s.toolOn(workspace, name, args)
}

func (s *ScriptContext) toolOn(workspace, name string, args any) (ToolOutcome, error) {
	if failure := checkName(name); failure != nil {
		s.refuse(failure)
	}
	object, failure := scriptArgs(args, "a tool call")
	if failure != nil {
		s.refuse(failure)
	}
	// The workspace is part of what is asked for.
	keyed := object
	if workspace != "" {
		keyed = make(map[string]any, len(object)+1)
		for key, value := range object {
			keyed[key] = value
		}
		keyed["\u0000workspace"] = workspace
		if name == toolDiscard {
			s.mu.Lock()
			if s.discarded == nil {
				s.discarded = map[string]struct{}{}
			}
			s.discarded[workspace] = struct{}{}
			s.mu.Unlock()
		}
	}
	tool := name
	outcome, err := s.perform(scriptRequest{
		kind: ActionTool, name: &tool, args: argsDigest(keyed),
		action: Action{Type: ActionTool, Name: name, Args: object, Workspace: workspace},
	})
	if err != nil {
		return ToolOutcome{}, err
	}
	return ToolOutcome{Value: outcome.value, Evidence: outcome.evidence}, nil
}

// Input asks the host for information and suspends the run until it answers (capability
// input); it returns the host's value.
func (s *ScriptContext) Input(prompt string) (json.RawMessage, error) {
	return s.ask(prompt, nil)
}

// InputWith asks the host for information that satisfies schema, a JSON Schema (an object or a
// boolean, or a value that encodes to one), and suspends the run until it answers
// (capability input). The schema is part of what is asked for: it is hashed with the prompt.
// A schema that is neither fails the decide call (ScriptBadArguments).
func (s *ScriptContext) InputWith(prompt string, schema any) (json.RawMessage, error) {
	value, err := decodedValue(schema)
	if err != nil {
		s.refuse(badArguments("the schema of an input cannot be encoded: %v", err))
	}
	switch value.(type) {
	case map[string]any, bool:
	default:
		written, more := []rune(jsonx.SerdeText(value)), ""
		if len(written) > 80 {
			written, more = written[:80], "\u2026"
		}
		s.refuse(badArguments("the schema of an input: invalid JSON Schema %s%s: expected a JSON object or a boolean",
			jsonx.Quote(string(written)), more))
	}
	return s.ask(prompt, value)
}

func (s *ScriptContext) ask(prompt string, schema any) (json.RawMessage, error) {
	args := map[string]any{"prompt": prompt}
	if schema != nil {
		args["schema"] = schema
	}
	outcome, err := s.perform(scriptRequest{
		kind: ActionInput, args: argsDigest(args),
		action: Action{Type: ActionInput, Prompt: prompt, Schema: schema},
	})
	if err != nil {
		return nil, err
	}
	return outcome.value, nil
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
// is given (nil included, as null). Events emitted while recorded steps are replayed were
// published when those steps were decided and are not repeated. A name that is not a name, or
// data that cannot be encoded, fails the decide call (ScriptBadArguments).
func (s *ScriptContext) Emit(name string, data ...any) {
	s.mu.Lock()
	defer s.mu.Unlock()
	r := s.replay
	if failure := checkName(name); failure != nil {
		r.breakWith(failure)
		return
	}
	if r.cursor != len(r.journal) || r.requested != nil || r.broken != nil {
		return
	}
	item := scriptEmit{name: name}
	if len(data) > 0 {
		encoded, err := raw(data[0])
		if err != nil {
			r.breakWith(badArguments("the data of the custom event %s cannot be encoded: %v", name, err))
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
		return Outcome{}, &Error{Code: CodeInternal, Message: fmt.Sprintf("the output cannot be encoded: %v", err)}
	}
	return Outcome{set: true, output: data}, nil
}

// SuccessIn ends the run with finish for the candidate revision of a workspace (capability
// workspaces). A workspace that is not a workspace ID fails the decide call
// (ScriptBadArguments).
func (s *ScriptContext) SuccessIn(workspace string, output any) (Outcome, error) {
	if failure := checkWorkspace(workspace); failure != nil {
		s.mu.Lock()
		s.replay.breakWith(failure)
		s.mu.Unlock()
		return Outcome{}, failure
	}
	outcome, err := s.Success(output)
	outcome.workspace = workspace
	s.mu.Lock()
	s.finishing = append(s.finishing, workspace)
	s.mu.Unlock()
	return outcome, err
}

// Blocked gives up: fail with blocked, the reason and data (an object becomes data; nil means
// none; any other value becomes data.detail).
func (s *ScriptContext) Blocked(reason string, data any) (Outcome, error) {
	failure := &Error{Code: CodeBlocked, Message: reason}
	value, err := decodedValue(data)
	if err != nil {
		return Outcome{}, &Error{Code: CodeInternal, Message: fmt.Sprintf("the data cannot be encoded: %v", err)}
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
		return Outcome{}, &Error{Code: CodeInternal, Message: "Fail needs an error"}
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

// recordable reports whether value is a journal entry or a pending action as every reader
// requires (section 6.8.2): an object with a type a journal records and an args digest.
func recordable(value any) bool {
	kind, _ := stringMember(value, "type")
	args, _ := stringMember(value, "args")
	switch kind {
	case ActionModel, ActionTool, ActionInput, ActionCheckpoint, ActionSpawn, ActionJoin:
		return digestPattern.MatchString(args)
	}
	return false
}

// readState is the journal and the pending action of a state, or bad_journal.
func readState(stateData json.RawMessage) (journal []any, pending any, hasPending bool, failure *Error) {
	decoded, err := jsonx.Decode(nonEmpty(stateData, "{}"))
	state, isObject := decoded.(map[string]any)
	if err != nil || !isObject {
		return nil, nil, false, badJournal("the script state is not an object")
	}
	// With several stray members, the first in code point order is named, as the other
	// bindings do: Go's map order would otherwise name a different one on each call.
	stray := make([]string, 0, len(state))
	for key := range state {
		if key != "journal" && key != "pending" {
			stray = append(stray, key)
		}
	}
	if len(stray) > 0 {
		sort.Strings(stray)
		return nil, nil, false, badJournal("the script state has the member %s; it holds journal and pending only", jsonx.Quote(stray[0]))
	}
	journal = []any{}
	if recorded, present := state["journal"]; present {
		entries, ok := recorded.([]any)
		if !ok {
			return nil, nil, false, badJournal("the script journal is not an array")
		}
		for _, entry := range entries {
			if !recordable(entry) {
				return nil, nil, false, badJournal("an entry of the script journal is not an entry")
			}
		}
		journal = entries
	}
	pending, hasPending = state["pending"]
	if hasPending && !recordable(pending) {
		return nil, nil, false, badJournal("the pending action of the script is not an action")
	}
	return journal, pending, hasPending, nil
}

// journalEntry is the entry that records event (section 6.8.3): the event without its null
// members, value apart, a null retryable or data in its error and a null summary, workspace or
// revision in its evidence, and with args.
func journalEntry(event ControllerEvent, args any) (map[string]any, bool) {
	wire, err := event.raw()
	if err != nil {
		return nil, false
	}
	decoded, err := jsonx.Decode(wire)
	if err != nil {
		return nil, false
	}
	object, ok := decoded.(map[string]any)
	if !ok {
		return nil, false
	}
	entry := make(map[string]any, len(object)+1)
	for key, value := range object {
		if value != nil || key == "value" {
			entry[key] = value
		}
	}
	if failure, present := entry["error"]; present {
		entry["error"] = withoutNulls(failure, "retryable", "data")
	}
	if evidence, present := entry["evidence"].([]any); present {
		items := make([]any, len(evidence))
		for index, item := range evidence {
			items[index] = withoutNulls(item, "summary", "workspace", "revision")
		}
		entry["evidence"] = items
	}
	entry["args"] = args
	return entry, true
}

func nameOrDash(name string, present bool) string {
	if !present || name == "" {
		return "-"
	}
	return name
}

func (s *ScriptController) decide(ctx context.Context, call DecideCall) (Decision, error) {
	journal, pending, hasPending, failure := readState(call.State)
	if failure != nil {
		return Decision{}, failure
	}

	// The outcome of the previous action completes the pending journal entry (section 6.8.5).
	switch {
	case call.Event.Type == EventTypeStart && !hasPending:
	case call.Event.Type == EventTypeStart:
		return Decision{}, unexpectedEvent("a start event for a script that already ran")
	case hasPending:
		waited, hasWaited := stringMember(pending, "type")
		waitedName, hasWaitedName := stringMember(pending, "name")
		if !hasWaited || call.Event.Type != waited || call.Event.Name != waitedName || (call.Event.Name != "") != hasWaitedName {
			if !hasWaited {
				waited = "?"
			}
			return Decision{}, unexpectedEvent("the outcome of %s %s arrived while the script waited for %s %s",
				call.Event.Type, nameOrDash(call.Event.Name, true), waited, nameOrDash(waitedName, hasWaitedName))
		}
		args, _ := member(pending, "args")
		entry, ok := journalEntry(call.Event, args)
		if !ok {
			return Decision{}, unexpectedEvent("the event cannot be journaled")
		}
		journal = append(journal, entry)
	case call.Event.Type == EventTypeFinish && call.Event.Error != nil:
		// A finish the verification gate rejected (capability verify): the run fails with the
		// gate's error, as it does when verify is not negotiated.
		return s.decision(map[string]any{"journal": journal}, FailWith(call.Event.Error), nil)
	default:
		return Decision{}, unexpectedEvent("a %s event without a pending script action", call.Event.Type)
	}

	r := &replay{journal: journal}
	sc := &ScriptContext{input: nonEmpty(call.Input, "null"), run: call.Run, runInfo: call.RunInfo, replay: r}
	var scriptID atomic.Int64
	type finished struct {
		outcome  Outcome
		err      error
		returned bool
		panicked any
	}
	done := make(chan finished, 1)
	go func() {
		scriptID.Store(currentGoroutineID())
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
	var fired <-chan struct{}
	var watch *scriptWatch
	if s.blocked > 0 {
		watch = watchScript(s.blocked, &scriptID)
		defer close(watch.stop)
		fired = watch.fired
	}
	var result finished
	select {
	case result = <-done:
	case <-ctx.Done():
		return Decision{}, ctx.Err()
	case <-fired:
		return Decision{}, scriptInternal(ScriptAwaitedOutside, nil,
			"the script awaited something other than its context; scripts may only await ctx calls (it was blocked in `%s` for %s)",
			watch.state, s.blocked)
	}
	sc.mu.Lock()
	defer sc.mu.Unlock()
	if r.broken != nil {
		return Decision{}, r.broken
	}
	if result.panicked != nil {
		return Decision{}, &Error{Code: CodeInternal, Message: fmt.Sprintf("the script panicked: %v", result.panicked)}
	}
	var action Action
	var next map[string]any
	switch {
	case result.returned:
		if r.cursor < len(r.journal) {
			return Decision{}, notDeterministic(r.cursor, "the script ended after %d steps, but the journal records %d", r.cursor, len(r.journal))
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
			return Decision{}, &Error{Code: CodeInternal, Message: "the script returned no outcome; end it with Success, SuccessIn, Blocked or Fail"}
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
		return Decision{}, scriptInternal(ScriptAwaitedOutside, nil,
			"the script stopped without asking its context for an action or returning; scripts may only wait on ctx calls")
	}
	state := map[string]any{"journal": r.journal}
	if next != nil {
		state["pending"] = next
	}
	return s.decision(state, action, r.emits)
}

// decision is the decision, once its state is known to fit the journal bound.
func (s *ScriptController) decision(state map[string]any, action Action, emits []scriptEmit) (Decision, error) {
	if size := len(jsonx.CanonicalValue(state)); size > s.limit {
		return Decision{}, scriptInternal(ScriptJournalLimit, map[string]any{"limit": s.limit, "size": size},
			"the script journal needs %d bytes, more than its limit of %d bytes", size, s.limit)
	}
	decision := Decision{State: state, Action: action}
	for _, item := range emits {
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
