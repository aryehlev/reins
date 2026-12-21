package reins

import (
	"encoding/json"
	"errors"
	"fmt"
	"sort"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
	"github.com/aryehlev/reins/bindings/go/internal/schema"
)

// DefaultMCPRounds is the number of rounds of input MCPCall answers before it gives up
// (section 6.8.8).
const DefaultMCPRounds = 8

// MaxMCPRounds is the most rounds of input MCPCallWithRounds answers.
const MaxMCPRounds = 64

// Spawn creates child runs (capability children, sections 6.8.9 and 10.11) and returns the key
// and run ID of each, in the order of children. It does not wait for them; Join does. The
// runtime derives the run IDs from the spawn (<effect>/<key>), so a replay returns the IDs the
// journal recorded and a later Join may name them. A refusal, such as validation_failed with
// data.reason duplicate_key or fan_out, is the error, which the script may handle.
//
// No children, or a child that is not a child specification (a key or controller that is not a
// name, an input that cannot be encoded, a bad budget or grant), fails the decide call
// (ScriptBadArguments); the script does not get an error to handle.
func (s *ScriptContext) Spawn(children ...ChildSpec) ([]SpawnedChild, error) {
	if len(children) == 0 {
		s.refuse(badArguments("a spawn creates at least one child"))
	}
	specs := make([]any, len(children))
	for index, child := range children {
		value, err := decodedValue(child)
		if err != nil {
			s.refuse(badArguments("the child %d of a spawn cannot be encoded: %v", index, err))
		}
		if err := schema.Default().Validate(schema.Def("controller.schema.json", "ChildSpec"), value); err != nil {
			s.refuse(badArguments("the child %d of a spawn is not a child specification: %v", index, err))
		}
		specs[index] = value
	}
	outcome, err := s.perform(scriptRequest{
		kind: ActionSpawn, args: argsDigest(map[string]any{"children": specs}),
		action: Action{Type: ActionSpawn, Children: append([]ChildSpec(nil), children...)},
	})
	if err != nil {
		return nil, err
	}
	var spawned struct {
		Children []SpawnedChild `json:"children"`
	}
	if failure := recordedChildren(outcome.value, ActionSpawn, "SpawnEvent", &spawned); failure != nil {
		s.refuse(badJournal("a spawn entry does not hold the children of a spawn: %v", failure))
	}
	return spawned.Children, nil
}

// Join waits for child runs to end (capability children, sections 6.8.9 and 10.11) and returns
// their results, in the order of their spawns. Without runs (a nil slice: Join()) it waits for
// every child that has not been joined. A refusal, such as validation_failed with data.reason
// not_a_child, is the error; a child that failed or was cancelled is a result, not an error.
//
// Runs that are given but empty (Join([]string{}...)), that name a run twice or that hold a
// value that is not a run ID fail the decide call (ScriptBadArguments).
func (s *ScriptContext) Join(runs ...string) ([]ChildResult, error) {
	args := map[string]any{}
	var named []string
	if runs != nil {
		if len(runs) == 0 {
			s.refuse(badArguments("a join that names runs names at least one"))
		}
		seen := make(map[string]bool, len(runs))
		listed := make([]any, len(runs))
		for index, run := range runs {
			if !idPattern.MatchString(run) {
				s.refuse(badArguments("%s is not a run ID", jsonx.RustDebug(run)))
			}
			if seen[run] {
				s.refuse(badArguments("the join names the run %s twice", run))
			}
			seen[run] = true
			listed[index] = run
		}
		args["runs"] = listed
		named = append([]string(nil), runs...)
	}
	outcome, err := s.perform(scriptRequest{
		kind: ActionJoin, args: argsDigest(args),
		action: Action{Type: ActionJoin, Runs: named},
	})
	if err != nil {
		return nil, err
	}
	var joined struct {
		Children []ChildResult `json:"children"`
	}
	if failure := recordedChildren(outcome.value, ActionJoin, "JoinEvent", &joined); failure != nil {
		s.refuse(badJournal("a join entry does not hold the results of a join: %v", failure))
	}
	return joined.Children, nil
}

// recordedChildren decodes the value of a spawn or join entry into v once it holds what the
// event of that kind (its schema definition) carries. A null optional member inside it counts as
// absent, as it does for the other readers.
func recordedChildren(value json.RawMessage, kind, definition string, v any) error {
	decoded, err := jsonx.Decode(nonEmpty(value, "null"))
	if err != nil {
		return err
	}
	event := map[string]any{"type": kind, "value": withoutChildNulls(decoded)}
	if err := schema.Default().Validate(schema.Def("controller.schema.json", definition), event); err != nil {
		return err
	}
	data, err := json.Marshal(event["value"])
	if err != nil {
		return err
	}
	return json.Unmarshal(data, v)
}

// withoutChildNulls is the value of a spawn or join entry without the null members that a
// child result, its diffs and its evidence may leave out.
func withoutChildNulls(value any) any {
	object, ok := value.(map[string]any)
	if !ok {
		return value
	}
	children, ok := object["children"].([]any)
	if !ok {
		return value
	}
	cleaned := make([]any, len(children))
	for index, child := range children {
		child = withoutNulls(child, "error")
		if result, ok := child.(map[string]any); ok {
			if diffs, ok := result["diffs"].([]any); ok {
				items := make([]any, len(diffs))
				for at, diff := range diffs {
					items[at] = withoutNulls(diff, "bytes", "digest", "files")
				}
				result["diffs"] = items
			}
			if evidence, ok := result["evidence"].([]any); ok {
				items := make([]any, len(evidence))
				for at, item := range evidence {
					items[at] = withoutNulls(item, "summary", "workspace", "revision")
				}
				result["evidence"] = items
			}
		}
		cleaned[index] = child
	}
	copied := make(map[string]any, len(object))
	for key, member := range object {
		copied[key] = member
	}
	copied["children"] = cleaned
	return copied
}

// MCPCall calls the tool tool of the MCP server server (the tool mcp.<server>.<tool>) and
// answers the input it asks for, at most DefaultMCPRounds rounds (section 6.8.8). See
// MCPCallWithRounds.
func (s *ScriptContext) MCPCall(server, tool string, args any) (ToolOutcome, error) {
	return s.MCPCallWithRounds(server, tool, args, DefaultMCPRounds)
}

// MCPCallWithRounds calls the tool mcp.<server>.<tool> with args and, while it fails with
// tool_failed and data.reason input_required, answers one round: each request of
// data.input_requests, in RFC 8785 order of its key (UTF-16 code units), is an input action
// (elicitation, with its prompt and schema) or a model action (sampling, on its role with its
// request), and the responses go to the companion tool mcp.<server> with data.continuation.
//
// The outcome that ends the loop is returned: the tool's value, its error (an input_required
// whose requests cannot be read included), or the error of an input or model action. After
// maxRounds rounds (clamped into 1..MaxMCPRounds) a server that still asks ends the call with
// blocked. Every step is an ordinary journaled action.
func (s *ScriptContext) MCPCallWithRounds(server, tool string, args any, maxRounds int) (ToolOutcome, error) {
	rounds := min(max(maxRounds, 1), MaxMCPRounds)
	companion := "mcp." + server
	outcome, err := s.Tool(companion+"."+tool, args)
	for answered := 0; ; answered++ {
		var failure *Error
		if err == nil || !errors.As(err, &failure) || failure == nil || failure.Code != CodeToolFailed {
			return outcome, err
		}
		if reason, _ := failure.Data["reason"].(string); reason != "input_required" {
			return outcome, err
		}
		if answered == rounds {
			return ToolOutcome{}, &Error{Code: CodeBlocked,
				Message: fmt.Sprintf("the MCP server %s kept asking for input after %d rounds", server, rounds)}
		}
		continuation, requests, ok := inputRequests(failure.Data)
		if !ok {
			return outcome, err
		}
		responses := make(map[string]any, len(requests))
		for _, request := range requests {
			var response json.RawMessage
			var failed error
			switch {
			case request.role != "":
				response, failed = s.Model(request.role, request.body)
			case request.schema != nil:
				response, failed = s.InputWith(request.prompt, request.schema)
			default:
				response, failed = s.Input(request.prompt)
			}
			if failed != nil {
				return ToolOutcome{}, failed
			}
			responses[request.key] = response
		}
		outcome, err = s.Tool(companion, map[string]any{"continuation": continuation, "responses": responses})
	}
}

// mcpInputRequest is one request of an MCP server's input_required failure: an elicitation
// (prompt and schema, nil without one) or a sampling request (role and body).
type mcpInputRequest struct {
	key    string
	prompt string
	schema any
	role   string
	body   map[string]any
}

// inputRequests are the continuation and the requests of an input_required failure, in RFC 8785
// order of their keys; ok is false when they cannot be read.
func inputRequests(data map[string]any) (continuation string, requests []mcpInputRequest, ok bool) {
	continuation, ok = data["continuation"].(string)
	if !ok {
		return "", nil, false
	}
	asked, isObject := data["input_requests"].(map[string]any)
	if !isObject || len(asked) == 0 {
		return "", nil, false
	}
	for key, item := range asked {
		request, isObject := item.(map[string]any)
		if !isObject {
			return "", nil, false
		}
		kind, _ := request["kind"].(string)
		read := mcpInputRequest{key: key}
		switch kind {
		case "elicitation":
			prompt, isText := request["prompt"].(string)
			if !isText {
				return "", nil, false
			}
			read.prompt = prompt
			switch given := request["schema"].(type) {
			case nil:
			case map[string]any, bool:
				read.schema = given
			default:
				return "", nil, false
			}
		case "sampling":
			role, isText := request["role"].(string)
			body, isBody := request["request"].(map[string]any)
			if !isText || !namePattern.MatchString(role) || !isBody {
				return "", nil, false
			}
			read.role, read.body = role, body
		default:
			return "", nil, false
		}
		requests = append(requests, read)
	}
	sort.Slice(requests, func(i, j int) bool { return jsonx.LessUTF16(requests[i].key, requests[j].key) })
	return continuation, requests, true
}
