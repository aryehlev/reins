package reins

import (
	"encoding/json"
	"fmt"
	"slices"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// Script helpers of revision 1.4: the run information a decide request carries (capability
// run_info), structured model calls (ctx.structured of the Rust reference), the tool convention
// for an answer (Ask) and trial workspaces (Trial).

// RunInfo is the run information of the request being decided (capability run_info, section
// 6.1); nil when the request carries none. Like the task input it is never journaled, and a
// request sent again after a recovery may carry another value, so a script must not let it
// change which actions it asks for in steps the journal already records.
func (s *ScriptContext) RunInfo() *RunInfo { return s.runInfo }

// Tools are the run's tools, from the run information; nil without it.
func (s *ScriptContext) Tools() []ToolSpec {
	if s.runInfo == nil {
		return nil
	}
	return s.runInfo.Tools
}

// VerifyRequire are the checks the verification gate requires, from the run information; nil
// without it or without a gate.
func (s *ScriptContext) VerifyRequire() []string { return s.runInfo.VerifyRequire() }

// Features are the chat features of the model role, from the run information; nil without it
// or for a role the run does not configure.
func (s *ScriptContext) Features(role string) []ChatFeature { return s.runInfo.Features(role) }

// StructuredRequestArgs are the args of a structured model call (section 7.7): one user message
// whose content is the RFC 8785 JSON of fields, and structured with name and schema. They are
// the args ScriptContext.Structured journals, identical in every binding.
func StructuredRequestArgs(fields any, name string, schema any) (map[string]any, error) {
	value, err := decodedValue(fields)
	if err != nil {
		return nil, err
	}
	schemaValue, err := decodedValue(schema)
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"messages":   []any{map[string]any{"role": RoleUser, "content": jsonx.CanonicalValue(value)}},
		"structured": map[string]any{"name": name, "schema": schemaValue},
	}, nil
}

// Structured asks the model role for one JSON value that satisfies schema (chat feature
// structured, section 7.7, revision 1.4) and returns the output's structured value. The request
// is StructuredRequestArgs(fields, name, schema), journaled as an ordinary model entry, so a
// journal written by the Rust, Python or TypeScript script continues here. A name that is not
// a name, a schema that is neither a JSON object nor a boolean, or fields that cannot be
// encoded fail the decide call (ScriptBadArguments). An output without structured (or with
// null) is model_failed with data.reason "no_structured_output", as the runtime answers a
// provider that wrote none.
func (s *ScriptContext) Structured(role, name string, fields, schema any) (json.RawMessage, error) {
	if failure := checkName(name); failure != nil {
		s.refuse(failure)
	}
	schemaValue, err := decodedValue(schema)
	if err != nil {
		s.refuse(badArguments("the schema of the structured call %s cannot be encoded: %v", name, err))
	}
	switch schemaValue.(type) {
	case map[string]any, bool:
	default:
		s.refuse(badArguments("the schema of the structured call %s must be a JSON object or a boolean", name))
	}
	args, err := StructuredRequestArgs(fields, name, schemaValue)
	if err != nil {
		s.refuse(badArguments("the fields of the structured call %s cannot be encoded: %v", name, err))
	}
	output, err := s.Model(role, args)
	if err != nil {
		return nil, err
	}
	var answer struct {
		Structured json.RawMessage `json:"structured"`
	}
	if json.Unmarshal(output, &answer) != nil || len(answer.Structured) == 0 || string(trimSpace(answer.Structured)) == "null" {
		return nil, &Error{
			Code:    CodeModelFailed,
			Message: fmt.Sprintf("the model role %s answered the structured call %s without a structured value", role, name),
			Data:    map[string]any{"reason": "no_structured_output"},
		}
	}
	return answer.Structured, nil
}

// StructuredInto is Structured decoding the answer into out.
func (s *ScriptContext) StructuredInto(role, name string, fields, schema, out any) error {
	answer, err := s.Structured(role, name, fields, schema)
	if err != nil {
		return err
	}
	return decodeRaw(answer, out)
}

// AskRequestArgs are the args of the tool convention for an answer: one user message whose
// content is the RFC 8785 JSON of fields, and one tool, method, that the model calls with the
// answer. They are the args of the Python script's structured helper and the TypeScript
// script's ask, so the three journal the same step.
func AskRequestArgs(method string, fields any) (map[string]any, error) {
	value, err := decodedValue(fields)
	if err != nil {
		return nil, err
	}
	if value == nil {
		value = map[string]any{}
	}
	return map[string]any{
		"messages": []any{map[string]any{"role": RoleUser, "content": jsonx.CanonicalValue(value)}},
		"tools": []any{map[string]any{
			"name":         method,
			"description":  "Answer the request by calling " + method + " with the result.",
			"input_schema": map[string]any{"type": "object"},
		}},
	}, nil
}

// Ask asks the model role for an answer with the tool convention, for a model without the chat
// feature structured: the request is AskRequestArgs(method, fields), journaled as an ordinary
// model entry, and the answer is the arguments of the model's first proposed call of method
// (arguments sent as a JSON string are parsed). fields must be a JSON object or nil (nil is
// {}), the role and method names; anything else fails the decide call (ScriptBadArguments). An
// output without such a call is validation_failed. Nothing checks the answer against a schema:
// use Structured when the role supports it (Features).
func (s *ScriptContext) Ask(role, method string, fields any) (json.RawMessage, error) {
	if failure := checkName(method); failure != nil {
		s.refuse(failure)
	}
	object, failure := scriptArgs(fields, "the request "+method)
	if failure != nil {
		s.refuse(failure)
	}
	args, err := AskRequestArgs(method, object)
	if err != nil {
		s.refuse(badArguments("the fields of %s cannot be encoded: %v", method, err))
	}
	output, err := s.Model(role, args)
	if err != nil {
		return nil, err
	}
	var answer struct {
		ToolCalls []struct {
			Name string          `json:"name"`
			Args json.RawMessage `json:"args"`
		} `json:"tool_calls"`
	}
	if json.Unmarshal(output, &answer) == nil {
		for _, call := range answer.ToolCalls {
			if call.Name != method {
				continue
			}
			args := trimSpace(call.Args)
			if len(args) > 0 && args[0] == '"' {
				var text string
				if json.Unmarshal(args, &text) == nil {
					if json.Valid([]byte(text)) {
						return json.RawMessage(text), nil
					}
					return args, nil
				}
			}
			if len(args) == 0 {
				return json.RawMessage("null"), nil
			}
			return args, nil
		}
	}
	return nil, &Error{Code: CodeValidationFailed, Message: fmt.Sprintf("the model role %s did not call %s", role, method)}
}

// AskInto is Ask decoding the answer into out.
func (s *ScriptContext) AskInto(role, method string, fields, out any) error {
	answer, err := s.Ask(role, method, fields)
	if err != nil {
		return err
	}
	return decodeRaw(answer, out)
}

// toolDiscard is the tool that discards a workspace of the run (tools.Discard).
const toolDiscard = "workspace.discard"

// Trial is a forked workspace a script works in (Trial): tool calls on it, then either
// SuccessIn with it, or Discard. Close discards it unless it was selected for the run's
// outcome or discarded already; call it with defer.
type Trial struct {
	// Workspace is the fork's workspace ID.
	Workspace string

	ctx    *ScriptContext
	closed bool
}

// Trial forks the run's default workspace (the tool workspace.fork) and, when patch is not
// empty, applies it to the fork (workspace.apply_patch with {"patch": patch}). Both are
// journaled tool actions. A fork that returns no workspace is tool_failed; a patch that does
// not apply is the tool's error. The fork stays a workspace of the run until it is discarded:
//
//	trial, err := ctx.Trial(patch)
//	defer trial.Close()
//	if err != nil { return ctx.Blocked("the patch does not apply", nil) }
//	checked, err := trial.Tool("check", map[string]any{"name": "go.test"})
//	if err != nil { return reins.Outcome{}, err }
//	if !checked.Evidence[0].Passed { return ctx.Blocked("the tests fail", nil) }
//	return trial.Success(output)
//
// When the patch does not apply, Trial returns the fork together with the error, so that Close
// discards it. Close of a nil trial does nothing.
func (s *ScriptContext) Trial(patch string) (*Trial, error) {
	forked, err := s.Tool("workspace.fork", nil)
	if err != nil {
		return nil, err
	}
	var value struct {
		Workspace any `json:"workspace"`
	}
	_ = json.Unmarshal(forked.Value, &value)
	workspace, ok := value.Workspace.(string)
	if !ok || workspace == "" {
		return nil, &Error{Code: CodeToolFailed, Message: "workspace.fork returned no workspace"}
	}
	trial := &Trial{Workspace: workspace, ctx: s}
	if patch != "" {
		if _, err := s.ToolIn(workspace, "workspace.apply_patch", map[string]any{"patch": patch}); err != nil {
			return trial, err
		}
	}
	return trial, nil
}

// Tool executes the tool on the trial's workspace (ToolIn).
func (t *Trial) Tool(name string, args any) (ToolOutcome, error) {
	return t.ctx.ToolIn(t.Workspace, name, args)
}

// Success ends the run with finish for the trial's candidate revision (SuccessIn). The trial
// is then selected: Close leaves it.
func (t *Trial) Success(output any) (Outcome, error) {
	return t.ctx.SuccessIn(t.Workspace, output)
}

// Discard discards the trial's workspace (the tool workspace.discard on it, a journaled tool
// action): the fork's files are deleted and later actions on it fail. Close does nothing after
// it.
func (t *Trial) Discard() error {
	t.closed = true
	_, err := t.ctx.ToolIn(t.Workspace, toolDiscard, nil)
	return err
}

// Close discards the trial's workspace when the run has the tool workspace.discard (its run
// information lists it), the trial was not selected for the run's outcome (Success, or
// SuccessIn with its workspace) and the script did not discard it already (Discard, or the
// tool workspace.discard on its workspace through Tool or ToolIn, as in Python and
// TypeScript). Without run information it does nothing, as before revision 1.4: the fork
// stays until the run's workspaces are released. While the script is being suspended at an
// action, or its replay is broken, it does nothing either, so a deferred Close never asks for
// an action of its own then. It is idempotent.
//
// The run information is not journaled, and a request sent again after a recovery may carry
// another one (or none). So while the journal still records later steps, Close follows the
// journal rather than the run information: it discards exactly when the next recorded step is
// workspace.discard. Only at the end of the journal does the run information decide.
func (t *Trial) Close() error {
	if t == nil || t.closed {
		return nil
	}
	s := t.ctx
	s.mu.Lock()
	r := s.replay
	suspending := r.requested != nil || r.broken != nil
	selected := slices.Contains(s.finishing, t.Workspace)
	_, discarded := s.discarded[t.Workspace]
	recorded, replaying := false, r.cursor < len(r.journal)
	if replaying {
		kind, _ := stringMember(r.journal[r.cursor], "type")
		name, _ := stringMember(r.journal[r.cursor], "name")
		recorded = kind == ActionTool && name == toolDiscard
	}
	s.mu.Unlock()
	switch {
	case suspending, selected, discarded:
		return nil
	case replaying && !recorded, !replaying && !s.runInfo.HasTool(toolDiscard):
		return nil
	}
	return t.Discard()
}
