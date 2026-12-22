package reins_test

// RunInfo, Structured, Ask and Trial of a script, compared with the journals that the other languages write
// for the same script.

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// The script helpers of revision 1.4: run information (never journaled), structured model calls
// (ctx.structured of the Rust reference, journal fixture echo-structured.jsonl), the tool
// convention for an answer (Ask, the bytes of Python's and TypeScript's) and trial workspaces.

// scriptRun decides the requests of one run of a script directly (DecideNow), each with the
// state of the previous decision.
type scriptRun struct {
	t      *testing.T
	script *reins.ScriptController
	info   *reins.RunInfo
	state  json.RawMessage
	n      int
}

func newScriptRun(t *testing.T, script *reins.ScriptController, info *reins.RunInfo) *scriptRun {
	return &scriptRun{t: t, script: script, info: info, state: json.RawMessage(`{}`)}
}

// decide answers the pending action with event (its JSON; "" is the start) and returns the
// decision's action as a JSON object.
func (r *scriptRun) decide(event string) (map[string]any, error) {
	r.t.Helper()
	if event == "" {
		event = `{"type":"start"}`
	}
	var decoded reins.ControllerEvent
	if err := json.Unmarshal([]byte(event), &decoded); err != nil {
		r.t.Fatalf("the event %s: %v", event, err)
	}
	decision, err := r.script.DecideNow(reins.DecideCall{ID: fmt.Sprintf("run/%d", r.n), Run: "run", Input: json.RawMessage(`{}`),
		State: r.state, Event: decoded, RunInfo: r.info})
	r.n++
	if err != nil {
		return nil, err
	}
	r.state = mustMarshal(r.t, decision.State)
	var action map[string]any
	if err := json.Unmarshal(mustMarshal(r.t, decision.Action), &action); err != nil {
		r.t.Fatal(err)
	}
	return action, nil
}

func (r *scriptRun) must(event string) map[string]any {
	r.t.Helper()
	action, err := r.decide(event)
	if err != nil {
		r.t.Fatalf("decision %d: %v", r.n-1, err)
	}
	return action
}

// steps are the journal's entries as "<type> <name>".
func (r *scriptRun) steps() []string {
	r.t.Helper()
	var state struct {
		Journal []struct {
			Type string `json:"type"`
			Name string `json:"name"`
		} `json:"journal"`
	}
	if err := json.Unmarshal(r.state, &state); err != nil {
		r.t.Fatal(err)
	}
	steps := []string{}
	for _, entry := range state.Journal {
		steps = append(steps, entry.Type+" "+entry.Name)
	}
	return steps
}

func toolEvent(name string, value any) string {
	data, _ := json.Marshal(map[string]any{"type": "tool", "name": name, "value": value})
	return string(data)
}

func modelEvent(name string, value any) string {
	data, _ := json.Marshal(map[string]any{"type": "model", "name": name, "value": value})
	return string(data)
}

func readRunInfo(t *testing.T, tools ...string) *reins.RunInfo {
	t.Helper()
	info := &reins.RunInfo{Models: []reins.RoleFeatures{{Role: "coder", Features: []reins.ChatFeature{reins.FeatureStructured}}}}
	for _, name := range tools {
		info.Tools = append(info.Tools, reins.ToolSpec{Name: name, Description: name + "."})
	}
	return info
}

// TestScriptRunInfoIsReadFromTheRequestAndNeverJournaled is the Rust reference's test
// run_info_is_read_from_the_request_and_never_journaled: the script reads the run information
// of the request it decides, and the state is the same with or without it.
func TestScriptRunInfoIsReadFromTheRequestAndNeverJournaled(t *testing.T) {
	if !slices.Contains(reins.ScriptCapabilities, reins.CapRunInfo) {
		t.Fatalf("ScriptCapabilities %v lack run_info", reins.ScriptCapabilities)
	}
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		tools := []string{}
		for _, tool := range ctx.Tools() {
			tools = append(tools, tool.Name)
		}
		require := append([]string{}, ctx.VerifyRequire()...)
		var structured any
		if features := ctx.Features("coder"); features != nil {
			structured = slices.Contains(features, reins.FeatureStructured)
		}
		seen := map[string]any{"present": ctx.RunInfo() != nil, "tools": tools, "require": require,
			"structured": structured, "unknown": ctx.Features("writer") != nil}
		if _, err := ctx.Model("coder", map[string]any{"task": "rename"}); err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(seen)
	})
	var info *reins.RunInfo
	if err := json.Unmarshal(readFixture(t, filepath.Join(protocolDir(), "fixtures", "valid", "controller", "RunInfo", "full.json")), &info); err != nil {
		t.Fatal(err)
	}
	run := newScriptRun(t, script, info)
	first := run.must("")
	if first["type"] != "model" || string(run.state) != `{"journal":[],"pending":{"args":"sha256:`+hexDigestOf(t, map[string]any{"task": "rename"})+`","name":"coder","type":"model"}}` {
		t.Fatalf("the first decision %v with the state %s", first, run.state)
	}
	pending := run.state
	done := run.must(modelEvent("coder", map[string]any{"patch": ""}))
	equalJSON(t, "the output with run_info", mustMarshal(t, done["output"]),
		[]byte(`{"present":true,"tools":["workspace.read","parity"],"require":["parity"],"structured":true,"unknown":false}`))
	stateWith := run.state

	run = newScriptRun(t, script, nil)
	run.state = pending
	without := run.must(modelEvent("coder", map[string]any{"patch": ""}))
	equalJSON(t, "the output without run_info", mustMarshal(t, without["output"]),
		[]byte(`{"present":false,"tools":[],"require":[],"structured":null,"unknown":false}`))
	if string(run.state) != string(stateWith) {
		t.Fatalf("the state depends on the run information:\n%s\n%s", run.state, stateWith)
	}
}

func hexDigestOf(t *testing.T, args any) string {
	t.Helper()
	return jsonx.Digest([]byte(jsonx.CanonicalValue(args)))[len("sha256:"):]
}

var planSchema = map[string]any{
	"type":       "object",
	"properties": map[string]any{"risk": map[string]any{"enum": []string{"low", "high"}}, "steps": map[string]any{"type": "array", "items": map[string]any{"type": "string"}}},
	"required":   []string{"risk", "steps"},
}

// structuredScript asks the planner for a plan and the reviewer for a verdict with Structured,
// as the steps of echo-structured.jsonl do.
func structuredScript() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		var plan struct {
			Risk  string   `json:"risk"`
			Steps []string `json:"steps"`
		}
		if err := ctx.StructuredInto("planner", "plan", map[string]any{"title": "Rename parse to read", "files": []string{"src/lib.rs", "src/main.rs"}}, planSchema, &plan); err != nil {
			return ctx.Blocked("no plan", map[string]any{"cause": err.Error()})
		}
		verdict, err := ctx.Structured("reviewer", "verdict", map[string]any{"risk": plan.Risk}, map[string]any{"type": "boolean"})
		output := map[string]any{"plan": plan, "verdict": verdict}
		var failure *reins.Error
		if errors.As(err, &failure) {
			output["verdict"] = map[string]any{"code": failure.Code, "reason": failure.Data["reason"]}
		}
		return ctx.Success(output)
	})
}

// TestStructuredMatchesTheJournalFixture: a script that asks with Structured writes the
// decisions of echo-structured.jsonl (whose steps ask with the same args, section 6.8.8), the
// digests of the Rust reference's ctx.structured included; the recorded structured value and
// the recorded error come back.
func TestStructuredMatchesTheJournalFixture(t *testing.T) {
	data := readFixture(t, filepath.Join(protocolDir(), "fixtures", "journal", "echo-structured.jsonl"))
	scanner := bufio.NewScanner(bytes.NewReader(data))
	scanner.Buffer(make([]byte, 1<<20), 1<<22)
	script := structuredScript()
	lines := 0
	for ; scanner.Scan(); lines++ {
		var line struct {
			Request struct {
				ID    string                `json:"id"`
				Run   string                `json:"run"`
				Input json.RawMessage       `json:"input"`
				State json.RawMessage       `json:"state"`
				Event reins.ControllerEvent `json:"event"`
			} `json:"request"`
			Reply struct {
				State  json.RawMessage `json:"state"`
				Action json.RawMessage `json:"action"`
			} `json:"reply"`
		}
		if err := json.Unmarshal(scanner.Bytes(), &line); err != nil {
			t.Fatal(err)
		}
		request := line.Request
		decision, err := script.DecideNow(reins.DecideCall{ID: request.ID, Run: request.Run, Input: request.Input, State: request.State, Event: request.Event})
		if err != nil {
			t.Fatalf("line %d: %v", lines+1, err)
		}
		equalJSON(t, fmt.Sprintf("line %d: the state", lines+1), mustMarshal(t, decision.State), line.Reply.State)
		if decision.Action.Type != reins.ActionFinish {
			equalJSON(t, fmt.Sprintf("line %d: the action", lines+1), mustMarshal(t, decision.Action), line.Reply.Action)
			continue
		}
		equalJSON(t, "the output", mustMarshal(t, decision.Action.Output), []byte(`{"plan":{"risk":"low","steps":["rename","test"]},
			"verdict":{"code":"validation_failed","reason":"unsupported_feature"}}`))
	}
	if lines != 3 {
		t.Fatalf("%d lines", lines)
	}
	args, err := reins.StructuredRequestArgs(map[string]any{"files": []string{"src/lib.rs", "src/main.rs"}, "title": "Rename parse to read"}, "plan", planSchema)
	if err != nil || "sha256:"+hexDigestOf(t, args) != "sha256:c1ccd189ac6fb017149d24c93a289aaf3df5f82b673a50934a6ce88e0a173a29" {
		t.Fatalf("StructuredRequestArgs digest %s (%v), want case 19 of args-digests.json", hexDigestOf(t, args), err)
	}
}

// TestStructuredWithoutAValueIsModelFailed: an output without structured, or with null, is
// model_failed with data.reason no_structured_output; a structured value of false is a value.
func TestStructuredWithoutAValueIsModelFailed(t *testing.T) {
	for _, c := range []struct {
		output map[string]any
		want   string
	}{
		{map[string]any{"text": "low risk", "tool_calls": []any{}, "stop": "end", "usage": map[string]any{"input_tokens": 1, "output_tokens": 1}}, `{"code":"model_failed","reason":"no_structured_output"}`},
		{map[string]any{"text": "", "tool_calls": []any{}, "stop": "end", "usage": map[string]any{"input_tokens": 1, "output_tokens": 1}, "structured": nil}, `{"code":"model_failed","reason":"no_structured_output"}`},
		{map[string]any{"text": "", "tool_calls": []any{}, "stop": "end", "usage": map[string]any{"input_tokens": 1, "output_tokens": 1}, "structured": false}, `{"value":false}`},
	} {
		script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			value, err := ctx.Structured("reviewer", "verdict", nil, true)
			var failure *reins.Error
			if errors.As(err, &failure) {
				if failure.Message != "the model role reviewer answered the structured call verdict without a structured value" {
					return ctx.Blocked("the message is "+failure.Message, nil)
				}
				return ctx.Success(map[string]any{"code": failure.Code, "reason": failure.Data["reason"]})
			}
			return ctx.Success(map[string]any{"value": value})
		})
		run := newScriptRun(t, script, nil)
		action := run.must("")
		equalJSON(t, "the structured args", mustMarshal(t, action["args"]),
			[]byte(`{"messages":[{"role":"user","content":"null"}],"structured":{"name":"verdict","schema":true}}`))
		done := run.must(modelEvent("reviewer", c.output))
		equalJSON(t, fmt.Sprintf("the answer to %v", c.output), mustMarshal(t, done["output"]), []byte(c.want))
	}
}

// TestStructuredRefusesBadArguments: a bad name, a schema that is neither an object nor a
// boolean, and fields that cannot be encoded fail the decide call with bad_arguments, before
// any action.
func TestStructuredRefusesBadArguments(t *testing.T) {
	for what, call := range map[string]func(ctx *reins.ScriptContext) error{
		"a name with a space": func(ctx *reins.ScriptContext) error {
			_, err := ctx.Structured("reviewer", "a verdict", nil, true)
			return err
		},
		"an array schema": func(ctx *reins.ScriptContext) error {
			_, err := ctx.Structured("reviewer", "verdict", nil, []string{"boolean"})
			return err
		},
		"a string schema": func(ctx *reins.ScriptContext) error {
			_, err := ctx.Structured("reviewer", "verdict", nil, "boolean")
			return err
		},
		"a null schema": func(ctx *reins.ScriptContext) error {
			_, err := ctx.Structured("reviewer", "verdict", nil, nil)
			return err
		},
		"fields that are not JSON": func(ctx *reins.ScriptContext) error {
			_, err := ctx.Structured("reviewer", "verdict", map[string]any{"ratio": math.NaN()}, true)
			return err
		},
		"a role that is not a name": func(ctx *reins.ScriptContext) error {
			_, err := ctx.Structured("the reviewer", "verdict", nil, true)
			return err
		},
	} {
		script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			if err := call(ctx); err != nil {
				return reins.Outcome{}, err
			}
			return ctx.Success(nil)
		})
		_, err := newScriptRun(t, script, nil).decide("")
		if reason := reins.ScriptErrorReason(err); reason != reins.ScriptBadArguments {
			t.Errorf("%s: %v (%q)", what, err, reason)
		}
	}
}

// askFields are fields whose RFC 8785 form needs escapes, a non-ASCII text and a number form; "cmp"
// holds <, > and &, which encoding/json escapes and RFC 8785 does not.
var askFields = map[string]any{
	"title": "Rename parse to read", "files": []string{"src/lib.rs", "src/main.rs"}, "budget": 3,
	"note": "naïve ✓ 😀", "ratio": 0.5, "cmp": "a<b & c>d",
}

// argsDigestCases are the cases of protocol/fixtures/journal/args-digests.json.
func argsDigestCases(t *testing.T) []map[string]json.RawMessage {
	t.Helper()
	var cases []map[string]json.RawMessage
	if err := json.Unmarshal(readFixture(t, filepath.Join(protocolDir(), "fixtures", "journal", "args-digests.json")), &cases); err != nil {
		t.Fatal(err)
	}
	return cases
}

// helperDigestCases are cases 20 to 24 of args-digests.json (numbered from 1, section 6.8.3):
// the requests the ask and trial helpers write, which journal_fixtures.py pins for every
// binding. They are the ask of echo-trial-ask.jsonl, the ask without fields, the fork, the
// patch on the fork and the fork's discard.
func helperDigestCases(t *testing.T) []map[string]json.RawMessage {
	t.Helper()
	cases := argsDigestCases(t)
	if len(cases) < 24 {
		t.Fatalf("args-digests.json has %d cases, not cases 20 to 24", len(cases))
	}
	helper := cases[19:24]
	for index, want := range []string{"model planner", "model planner", "tool workspace.fork", "tool workspace.apply_patch", "tool workspace.discard"} {
		var kind, name string
		_ = json.Unmarshal(helper[index]["type"], &kind)
		_ = json.Unmarshal(helper[index]["name"], &name)
		if kind+" "+name != want {
			t.Fatalf("case %d of args-digests.json is %s %s, not %s", index+20, kind, name, want)
		}
	}
	return helper
}

// pendingIs checks that the decision's state asks for the action of the digest case: the
// pending args is the case's digest, and the action's args and workspace are the case's.
func pendingIs(t *testing.T, what string, state, action []byte, c map[string]json.RawMessage) {
	t.Helper()
	var pending struct {
		Pending struct {
			Args string `json:"args"`
		} `json:"pending"`
	}
	var digest string
	if err := json.Unmarshal(state, &pending); err != nil || json.Unmarshal(c["digest"], &digest) != nil {
		t.Fatalf("%s: the state %s or the case %v", what, state, c)
	}
	if pending.Pending.Args != digest {
		t.Errorf("%s: the pending digest %s, args-digests.json says %s", what, pending.Pending.Args, digest)
	}
	var asked struct {
		Args      json.RawMessage `json:"args"`
		Workspace json.RawMessage `json:"workspace"`
	}
	if err := json.Unmarshal(action, &asked); err != nil {
		t.Fatal(err)
	}
	equalJSON(t, what+": the args", asked.Args, c["args"])
	if string(asked.Workspace) != string(c["workspace"]) {
		t.Errorf("%s: the workspace %s, args-digests.json says %s", what, asked.Workspace, c["workspace"])
	}
}

// TestAskMatchesPythonAndTypeScriptBytes: the request Ask journals is the one Python's
// ctx.model(role).<method>(**fields) and TypeScript's ctx.ask write: its args and digest are
// cases 20 and 21 of args-digests.json, which every binding is held to.
func TestAskMatchesPythonAndTypeScriptBytes(t *testing.T) {
	cases := helperDigestCases(t)
	for _, c := range []struct {
		method string
		fields any
		digest map[string]json.RawMessage
	}{
		{"plan", askFields, cases[0]},
		{"verdict", nil, cases[1]},
	} {
		script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			answer, err := ctx.Ask("planner", c.method, c.fields)
			if err != nil {
				return reins.Outcome{}, err
			}
			return ctx.Success(map[string]any{"answer": answer})
		})
		run := newScriptRun(t, script, nil)
		action := run.must("")
		want, err := reins.AskRequestArgs(c.method, c.fields)
		if err != nil {
			t.Fatal(err)
		}
		equalJSON(t, "the ask args", mustMarshal(t, action["args"]), mustMarshal(t, want))
		pendingIs(t, c.method, run.state, mustMarshal(t, action), c.digest)
		done := run.must(modelEvent("planner", map[string]any{"text": "", "stop": "tool_use", "usage": map[string]any{"input_tokens": 1, "output_tokens": 1},
			"tool_calls": []any{
				map[string]any{"id": "call_1", "name": "other", "args": map[string]any{"wrong": true}},
				map[string]any{"id": "call_2", "name": c.method, "args": map[string]any{"steps": []string{"rename"}}},
				map[string]any{"id": "call_3", "name": c.method, "args": map[string]any{"steps": []string{}}},
			}}))
		equalJSON(t, "the answer", mustMarshal(t, done["output"]), []byte(`{"answer":{"steps":["rename"]}}`))
	}
}

// askAnswer is the answer Ask reads from the output, or the error.
func askAnswer(t *testing.T, output map[string]any) (json.RawMessage, string) {
	t.Helper()
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		answer, err := ctx.Ask("planner", "plan", map[string]any{"task": "rename"})
		var failure *reins.Error
		if errors.As(err, &failure) {
			return ctx.Success(map[string]any{"code": failure.Code, "message": failure.Message, "data": failure.Data})
		}
		return ctx.Success(map[string]any{"answer": answer})
	})
	run := newScriptRun(t, script, nil)
	run.must("")
	done := run.must(modelEvent("planner", output))
	var result struct {
		Answer  json.RawMessage `json:"answer"`
		Code    string          `json:"code"`
		Message string          `json:"message"`
		Data    json.RawMessage `json:"data"`
	}
	if err := json.Unmarshal(mustMarshal(t, done["output"]), &result); err != nil {
		t.Fatal(err)
	}
	if result.Code != "" {
		if result.Message != "the model role planner did not call plan" || string(result.Data) != "null" {
			t.Errorf("the error %s %q %s", result.Code, result.Message, result.Data)
		}
		return nil, result.Code
	}
	return result.Answer, ""
}

// TestAskNoCall: an output without a call of the method is validation_failed.
func TestAskNoCall(t *testing.T) {
	for _, output := range []map[string]any{
		{"text": "the plan is to rename", "tool_calls": []any{}, "stop": "end", "usage": map[string]any{"input_tokens": 1, "output_tokens": 1}},
		{"text": "", "tool_calls": []any{map[string]any{"id": "call_1", "name": "planned", "args": map[string]any{}}}, "stop": "tool_use", "usage": map[string]any{"input_tokens": 1, "output_tokens": 1}},
	} {
		if answer, code := askAnswer(t, output); code != string(reins.CodeValidationFailed) {
			t.Errorf("%v: the answer %s, the error %q", output, answer, code)
		}
	}
}

// TestAskStringArgs: arguments sent as a JSON string are parsed; a string that is not JSON is
// the answer as it is.
func TestAskStringArgs(t *testing.T) {
	for args, want := range map[string]string{
		`{"steps":["rename"]}`: `{"steps":["rename"]}`,
		`[1, 2]`:               `[1,2]`,
		`not json`:             `"not json"`,
		``:                     `""`,
	} {
		answer, code := askAnswer(t, map[string]any{"text": "", "stop": "tool_use", "usage": map[string]any{"input_tokens": 1, "output_tokens": 1},
			"tool_calls": []any{map[string]any{"id": "call_1", "name": "plan", "args": args}}})
		if code != "" {
			t.Fatalf("%q: %s", args, code)
		}
		equalJSON(t, fmt.Sprintf("the answer of %q", args), answer, []byte(want))
	}
}

// TestAskRefusesBadArguments: fields that are not an object and a method that is not a name
// fail the decide call with bad_arguments.
func TestAskRefusesBadArguments(t *testing.T) {
	for what, call := range map[string]func(ctx *reins.ScriptContext) error{
		"array fields": func(ctx *reins.ScriptContext) error {
			_, err := ctx.Ask("planner", "plan", []string{"rename"})
			return err
		},
		"a method with a space": func(ctx *reins.ScriptContext) error {
			_, err := ctx.Ask("planner", "the plan", nil)
			return err
		},
		"fields that are not JSON": func(ctx *reins.ScriptContext) error {
			_, err := ctx.Ask("planner", "plan", map[string]any{"ratio": math.Inf(1)})
			return err
		},
	} {
		script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			if err := call(ctx); err != nil {
				return reins.Outcome{}, err
			}
			return ctx.Success(nil)
		})
		_, err := newScriptRun(t, script, nil).decide("")
		if reason := reins.ScriptErrorReason(err); reason != reins.ScriptBadArguments {
			t.Errorf("%s: %v (%q)", what, err, reason)
		}
	}
}

// trialScript forks with a patch, runs the check in the fork with a deferred Close, and
// finishes in the trial (selected) or in the default workspace.
func trialScript(selected bool) *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		trial, err := ctx.Trial("--- a/x\n+++ b/x\n")
		if err != nil {
			return ctx.Blocked("the patch does not apply", nil)
		}
		defer trial.Close()
		if _, err := trial.Tool("check.run", nil); err != nil {
			return ctx.Blocked("the checks fail", nil)
		}
		if selected {
			return trial.Success(map[string]any{"selected": trial.Workspace})
		}
		return ctx.Success(map[string]any{"tried": trial.Workspace})
	})
}

// trialUntilCheck plays the fork, the patch and the check, and returns the decision after the
// check.
func trialUntilCheck(t *testing.T, run *scriptRun) map[string]any {
	t.Helper()
	fork := run.must("")
	equalJSON(t, "the fork", mustMarshal(t, fork), []byte(`{"type":"tool","name":"workspace.fork","args":{}}`))
	apply := run.must(toolEvent("workspace.fork", map[string]any{"workspace": "ws_2"}))
	equalJSON(t, "the patch", mustMarshal(t, apply), []byte(`{"type":"tool","name":"workspace.apply_patch","args":{"patch":"--- a/x\n+++ b/x\n"},"workspace":"ws_2"}`))
	check := run.must(toolEvent("workspace.apply_patch", map[string]any{"files": []string{"x"}}))
	// The check is the decision while a deferred Close runs during the suspension.
	equalJSON(t, "the check", mustMarshal(t, check), []byte(`{"type":"tool","name":"check.run","args":{},"workspace":"ws_2"}`))
	return run.must(toolEvent("check.run", map[string]any{"passed": true}))
}

// TestTrialForksAndApplies: fork, the patch on the fork, a tool in the fork, then the finish in
// the default workspace; the journal holds exactly these steps. Without run information the
// trial is not discarded (TestTrialWithoutRunInfoKeepsTheFork).
func TestTrialForksAndApplies(t *testing.T) {
	run := newScriptRun(t, trialScript(false), nil)
	finish := trialUntilCheck(t, run)
	equalJSON(t, "the finish", mustMarshal(t, finish), []byte(`{"type":"finish","output":{"tried":"ws_2"}}`))
	if steps := run.steps(); !slices.Equal(steps, []string{"tool workspace.fork", "tool workspace.apply_patch", "tool check.run"}) {
		t.Fatalf("the journal %v", steps)
	}
}

// TestTrialWithoutRunInfoKeepsTheFork: run information without workspace.discard keeps the
// fork too, as Python and TypeScript do.
func TestTrialWithoutRunInfoKeepsTheFork(t *testing.T) {
	for _, info := range []*reins.RunInfo{nil, readRunInfo(t, "workspace.fork", "workspace.apply_patch", "check.run")} {
		run := newScriptRun(t, trialScript(false), info)
		if finish := trialUntilCheck(t, run); finish["type"] != reins.ActionFinish {
			t.Fatalf("with %v the trial was closed with %v", info.ToolNames(), finish)
		}
	}
}

// TestTrialCloseDiscardsWhenOffered: with workspace.discard in the run's tools, the deferred
// Close discards the fork once the script returns, and then the finish follows.
func TestTrialCloseDiscardsWhenOffered(t *testing.T) {
	run := newScriptRun(t, trialScript(false), readRunInfo(t, "workspace.fork", "workspace.apply_patch", "workspace.discard", "check.run"))
	discard := trialUntilCheck(t, run)
	equalJSON(t, "the discard", mustMarshal(t, discard), []byte(`{"type":"tool","name":"workspace.discard","args":{},"workspace":"ws_2"}`))
	finish := run.must(toolEvent("workspace.discard", map[string]any{}))
	equalJSON(t, "the finish", mustMarshal(t, finish), []byte(`{"type":"finish","output":{"tried":"ws_2"}}`))
	if steps := run.steps(); !slices.Equal(steps, []string{"tool workspace.fork", "tool workspace.apply_patch", "tool check.run", "tool workspace.discard"}) {
		t.Fatalf("the journal %v", steps)
	}
}

// TestTrialDiscardedByTheScriptIsNotDiscardedAgain: a script that discards the fork itself
// with the tool workspace.discard (through Trial.Tool or ctx.ToolIn, not Trial.Discard) is not
// asked for a second discard by the deferred Close, whether its discard succeeded or failed:
// the journal holds one discard, the one Python's and TypeScript's trials record for the same
// script (test_a_trial_discarded_by_the_script_is_not_discarded_again).
func TestTrialDiscardedByTheScriptIsNotDiscardedAgain(t *testing.T) {
	for _, through := range []string{"trial.Tool", "ctx.ToolIn"} {
		for _, answer := range []string{
			toolEvent("workspace.discard", map[string]any{"discarded": "ws_2"}),
			`{"type":"tool","name":"workspace.discard","error":{"code":"not_found","message":"no workspace ws_2"}}`,
		} {
			script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
				trial, err := ctx.Trial("--- a/x\n+++ b/x\n")
				if err != nil {
					return ctx.Blocked("the patch does not apply", nil)
				}
				defer trial.Close()
				if _, err := trial.Tool("check.run", nil); err != nil {
					return ctx.Blocked("the checks fail", nil)
				}
				if through == "trial.Tool" {
					_, err = trial.Tool("workspace.discard", nil)
				} else {
					_, err = ctx.ToolIn(trial.Workspace, "workspace.discard", nil)
				}
				return ctx.Success(map[string]any{"tried": trial.Workspace, "discarded": err == nil})
			})
			run := newScriptRun(t, script, readRunInfo(t, "workspace.fork", "workspace.apply_patch", "workspace.discard", "check.run"))
			discard := trialUntilCheck(t, run)
			equalJSON(t, "the explicit discard", mustMarshal(t, discard), []byte(`{"type":"tool","name":"workspace.discard","args":{},"workspace":"ws_2"}`))
			finish := run.must(answer)
			if finish["type"] != reins.ActionFinish {
				t.Fatalf("%s: after the explicit discard (%s) the deferred Close asked for %v", through, answer, finish)
			}
			if steps := run.steps(); !slices.Equal(steps, []string{"tool workspace.fork", "tool workspace.apply_patch", "tool check.run", "tool workspace.discard"}) {
				t.Fatalf("%s: the journal %v", through, steps)
			}
			// The discard is the journal entry Python and TypeScript write: its arguments are
			// the digest of the empty arguments keyed with the workspace.
			var state struct {
				Journal []struct {
					Args string `json:"args"`
				} `json:"journal"`
			}
			if err := json.Unmarshal(run.state, &state); err != nil {
				t.Fatal(err)
			}
			if want := "sha256:" + hexDigestOf(t, map[string]any{"\u0000workspace": "ws_2"}); state.Journal[3].Args != want {
				t.Fatalf("%s: the discard entry's arguments %s, want %s", through, state.Journal[3].Args, want)
			}
			if strings.Contains(answer, `"value"`) {
				equalJSON(t, through+": the journal", run.state, []byte(explicitDiscardJournal))
			}
		}
	}
}

// explicitDiscardJournal is the journal of a trial whose script discards the fork itself
// (TestTrialDiscardedByTheScriptIsNotDiscardedAgain): in canonical JSON, the journal the Python and
// TypeScript trials write for the same script and answers (EXPLICIT_DISCARD_JOURNAL in
// bindings/python/tests/test_script_helpers.py and bindings/typescript/test/script-helpers.test.ts).
const explicitDiscardJournal = `{"journal":[` +
	`{"type":"tool","name":"workspace.fork","args":"sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a","value":{"workspace":"ws_2"}},` +
	`{"type":"tool","name":"workspace.apply_patch","args":"sha256:3952bb12b4ea202e221b3404c9cdfa19181870b70357b6b85a4b28755d699811","value":{"files":["x"]}},` +
	`{"type":"tool","name":"check.run","args":"sha256:38295601ef5e7527d9e18fd176d12bba03191ad378037cce241a3aa3186772ac","value":{"passed":true}},` +
	`{"type":"tool","name":"workspace.discard","args":"sha256:38295601ef5e7527d9e18fd176d12bba03191ad378037cce241a3aa3186772ac","value":{"discarded":"ws_2"}}]}`

// TestTrialSelectedForSuccessIsNotDiscarded: a trial the run finishes with is not discarded.
func TestTrialSelectedForSuccessIsNotDiscarded(t *testing.T) {
	run := newScriptRun(t, trialScript(true), readRunInfo(t, "workspace.discard"))
	finish := trialUntilCheck(t, run)
	equalJSON(t, "the finish", mustMarshal(t, finish), []byte(`{"type":"finish","output":{"selected":"ws_2"},"workspace":"ws_2"}`))
}

// TestTrialCloseFollowsTheJournal: the run information is not journaled. A journal that
// records the discard replays it when the request carries no run information, and one that
// does not record it replays without it when the request newly lists workspace.discard; only
// at the end of the journal does the run information decide.
func TestTrialCloseFollowsTheJournal(t *testing.T) {
	offered := readRunInfo(t, "workspace.discard")
	run := newScriptRun(t, trialScript(false), offered)
	trialUntilCheck(t, run)
	run.info = nil
	finish, err := run.decide(toolEvent("workspace.discard", map[string]any{}))
	if err != nil || finish["type"] != reins.ActionFinish {
		t.Fatalf("a journal with the discard, replayed without run information: %v %v", finish, err)
	}

	// A script that closes the trial before its next step: the journal without the discard
	// continues with the next step when a later request offers the tool.
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		trial, err := ctx.Trial("")
		if err != nil {
			return reins.Outcome{}, err
		}
		if err := trial.Close(); err != nil {
			return reins.Outcome{}, err
		}
		if _, err := ctx.Tool("check.run", nil); err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(nil)
	})
	run = newScriptRun(t, script, nil)
	run.must("")
	check := run.must(toolEvent("workspace.fork", map[string]any{"workspace": "ws_2"}))
	if check["name"] != "check.run" {
		t.Fatalf("without run information the trial was closed with %v", check)
	}
	run.info = offered
	finish, err = run.decide(toolEvent("check.run", map[string]any{}))
	if err != nil || finish["type"] != reins.ActionFinish {
		t.Fatalf("a journal without the discard, replayed with workspace.discard offered: %v %v", finish, err)
	}
}

// TestTrialForkWithoutWorkspace: a fork that returns no workspace is tool_failed; Close and
// Discard after Discard do nothing more.
func TestTrialForkWithoutWorkspace(t *testing.T) {
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		trial, err := ctx.Trial("")
		var failure *reins.Error
		if errors.As(err, &failure) {
			return ctx.Success(map[string]any{"code": failure.Code, "message": failure.Message, "trial": trial != nil})
		}
		if err := trial.Discard(); err != nil {
			return reins.Outcome{}, err
		}
		if err := trial.Close(); err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(map[string]any{"discarded": trial.Workspace})
	})
	run := newScriptRun(t, script, nil)
	run.must("")
	done := run.must(toolEvent("workspace.fork", map[string]any{"workspace": ""}))
	equalJSON(t, "a fork without a workspace", mustMarshal(t, done["output"]),
		[]byte(`{"code":"tool_failed","message":"workspace.fork returned no workspace","trial":false}`))

	run = newScriptRun(t, script, readRunInfo(t, "workspace.discard"))
	run.must("")
	discard := run.must(toolEvent("workspace.fork", map[string]any{"workspace": "ws_3"}))
	equalJSON(t, "the explicit discard", mustMarshal(t, discard), []byte(`{"type":"tool","name":"workspace.discard","args":{},"workspace":"ws_3"}`))
	done = run.must(toolEvent("workspace.discard", map[string]any{}))
	equalJSON(t, "the finish", mustMarshal(t, done["output"]), []byte(`{"discarded":"ws_3"}`))
	var nilTrial *reins.Trial
	if nilTrial.Close() != nil {
		t.Fatal("Close of a nil trial")
	}
}

// trialAskPatch is the patch of the trial in echo-trial-ask.jsonl.
const trialAskPatch = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-pub fn parse() {}\n+pub fn read() {}\n"

// trialAskScript is the conversation of echo-trial-ask.jsonl written with the script helpers
// rather than journal-echo's steps: Ask the planner for a plan, a Trial with the patch, the
// check in the fork, and the fork discarded once the check fails, by Trial.Discard (explicit)
// or by the deferred Close.
func trialAskScript(explicit bool) *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		answer, err := ctx.Ask("planner", "plan", askFields)
		if err != nil {
			return reins.Outcome{}, err
		}
		trial, err := ctx.Trial(trialAskPatch)
		if err != nil {
			return reins.Outcome{}, err
		}
		defer trial.Close()
		_, err = trial.Tool("check", nil)
		var failure *reins.Error
		if !errors.As(err, &failure) {
			return ctx.Blocked("the check did not fail", nil)
		}
		if explicit {
			if err := trial.Discard(); err != nil {
				return reins.Outcome{}, err
			}
		}
		return ctx.Success(map[string]any{"answer": answer, "trial": trial.Workspace, "check": failure.Code})
	})
}

// TestTrialAndAskWriteTheJournalFixture: the conversation of echo-trial-ask.jsonl (section
// 6.8.3, the cross-binding recording of the ask tool convention and of a trial that
// discards), played through Ask and Trial instead of journal-echo, writes every recorded
// decision. The state of each reply (the journal and the pending action) is the recorded one
// as RFC 8785 bytes. The action of each reply but the last is the recorded one too; the last
// is this script's own finish. The pending action of lines 1, 2, 3 and 5 is digest case 20,
// 22, 23 and 24 of args-digests.json. The fork is discarded both ways: by Trial.Discard with
// the requests as recorded, and by the deferred Close when every request carries run
// information that lists workspace.discard (never journaled, so the replies are the same).
func TestTrialAndAskWriteTheJournalFixture(t *testing.T) {
	data := readFixture(t, filepath.Join(protocolDir(), "fixtures", "journal", "echo-trial-ask.jsonl"))
	cases := helperDigestCases(t)
	pendingCase := map[int]map[string]json.RawMessage{0: cases[0], 1: cases[2], 2: cases[3], 4: cases[4]}
	for _, variant := range []struct {
		name     string
		explicit bool
		info     *reins.RunInfo
	}{
		{"Trial.Discard", true, nil},
		{"the deferred Close", false, readRunInfo(t, "workspace.fork", "workspace.apply_patch", "check", "workspace.discard")},
	} {
		script := trialAskScript(variant.explicit)
		scanner := bufio.NewScanner(bytes.NewReader(data))
		scanner.Buffer(make([]byte, 1<<20), 1<<22)
		lines := 0
		for ; scanner.Scan(); lines++ {
			at := fmt.Sprintf("%s, line %d", variant.name, lines+1)
			var line struct {
				Request struct {
					ID    string                `json:"id"`
					Run   string                `json:"run"`
					Input json.RawMessage       `json:"input"`
					State json.RawMessage       `json:"state"`
					Event reins.ControllerEvent `json:"event"`
				} `json:"request"`
				Reply struct {
					State  json.RawMessage `json:"state"`
					Action json.RawMessage `json:"action"`
				} `json:"reply"`
			}
			if err := json.Unmarshal(scanner.Bytes(), &line); err != nil {
				t.Fatalf("%s: %v", at, err)
			}
			request := line.Request
			decision, err := script.DecideNow(reins.DecideCall{ID: request.ID, Run: request.Run, Input: request.Input,
				State: request.State, Event: request.Event, RunInfo: variant.info})
			if err != nil {
				t.Fatalf("%s: %v", at, err)
			}
			state, action := mustMarshal(t, decision.State), mustMarshal(t, decision.Action)
			equalJSON(t, at+": the state", state, line.Reply.State)
			if decision.Action.Type == reins.ActionFinish {
				equalJSON(t, at+": the finish", action,
					[]byte(`{"type":"finish","output":{"answer":{"steps":["rename","test"]},"trial":"ws_2","check":"tool_failed"}}`))
				continue
			}
			equalJSON(t, at+": the action", action, line.Reply.Action)
			if c, ok := pendingCase[lines]; ok {
				pendingIs(t, at, state, action, c)
			}
		}
		if err := scanner.Err(); err != nil || lines != 6 {
			t.Fatalf("%s: %d lines, %v", variant.name, lines, err)
		}
	}
}
