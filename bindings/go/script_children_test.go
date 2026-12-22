package reins_test

// Spawn, Join and MCPCall of a script, one decision at a time: what is recorded, what is refused, and how
// an MCP server's requests are answered.

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// childStep is one decide call of a script driven by playChildren: the action it proposed (as
// JSON) or the error it failed with.
type childStep struct {
	action map[string]any
	state  json.RawMessage
	err    error
}

// playChildren drives script from the start: each action that is not finish or fail is
// answered with the event respond gives (wire JSON), until the script ends, a decide call fails
// or limit decisions were made.
func playChildren(t *testing.T, script *reins.ScriptController, input string, respond func(step int, action map[string]any) string) []childStep {
	t.Helper()
	state := json.RawMessage(`{}`)
	eventText := `{"type":"start"}`
	var steps []childStep
	for step := 0; step < 400; step++ {
		var event reins.ControllerEvent
		if err := json.Unmarshal([]byte(eventText), &event); err != nil {
			t.Fatalf("step %d: the event %s: %v", step, eventText, err)
		}
		decision, err := script.DecideNow(reins.DecideCall{ID: fmt.Sprintf("r/%d", step), Run: "r", Input: json.RawMessage(input), State: state, Event: event})
		if err != nil {
			return append(steps, childStep{err: err})
		}
		actionData, err := json.Marshal(decision.Action)
		if err != nil {
			t.Fatalf("step %d: %v", step, err)
		}
		var action map[string]any
		decoder := json.NewDecoder(strings.NewReader(string(actionData)))
		decoder.UseNumber()
		if err := decoder.Decode(&action); err != nil {
			t.Fatal(err)
		}
		stateData, err := json.Marshal(decision.State)
		if err != nil {
			t.Fatal(err)
		}
		steps = append(steps, childStep{action: action, state: stateData})
		if action["type"] == "finish" || action["type"] == "fail" {
			return steps
		}
		state = stateData
		eventText = respond(step, action)
	}
	t.Fatal("the script did not end")
	return nil
}

// pendingArgs is the args digest of the pending action of a state.
func pendingArgs(t *testing.T, state json.RawMessage) string {
	t.Helper()
	var decoded struct {
		Pending struct {
			Args string `json:"args"`
		} `json:"pending"`
	}
	if err := json.Unmarshal(state, &decoded); err != nil {
		t.Fatal(err)
	}
	return decoded.Pending.Args
}

func dollars(amount float64) *float64 { return &amount }

func digestOf(t *testing.T, value string) string {
	t.Helper()
	canonical, err := jsonx.Canonical([]byte(value))
	if err != nil {
		t.Fatal(err)
	}
	return jsonx.Digest(canonical)
}

func finishOutput(t *testing.T, steps []childStep) string {
	t.Helper()
	last := steps[len(steps)-1]
	if last.err != nil || last.action["type"] != "finish" {
		t.Fatalf("the script did not finish: %+v", last)
	}
	data, err := json.Marshal(last.action["output"])
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

const joinedTwo = `{"type":"join","value":{"children":[` +
	`{"key":"lexer","run":"r/0/lexer","status":"completed","output":{"tokens":12345678901234567890},"diffs":[{"ref":"diff_4","workspace":"ws_1","base_revision":"rev_1","revision":"rev_2","bytes":120,"files":[{"path":"lexer.py","change":"modified"}]}],"evidence":[{"name":"tests","passed":true,"call":"call_1","effect":"r/3","tool":"exec.run","workspace":"ws_1","revision":"rev_2"}]},` +
	`{"key":"ast","run":"r/0/ast","status":"failed","error":{"code":"blocked","message":"no plan"},"diffs":[],"evidence":[]}]}}`

func TestScriptSpawnsAndJoinsChildren(t *testing.T) {
	var spawnedSeen []reins.SpawnedChild
	var joinedSeen []reins.ChildResult
	var refused error
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		spawned, err := ctx.Spawn(
			reins.ChildSpec{Key: "lexer", Input: map[string]any{"part": "lexer"}, Grants: []string{}},
			reins.ChildSpec{Key: "ast", Controller: "reviewer", Input: json.RawMessage(`[1,"\u00e9"]`),
				Budget: &reins.Budget{MaxSteps: 20, MaxCostUSD: dollars(0.5)}, Grants: []string{"fs.read"}},
		)
		if err != nil {
			return reins.Outcome{}, err
		}
		spawnedSeen = spawned
		// The refusal of a join is an error the script handles.
		if _, err := ctx.Join(spawned[0].Run); err != nil {
			refused = err
		}
		rest, err := ctx.Join()
		if err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(map[string]any{"rest": len(rest)})
	})
	steps := playChildren(t, script, `{}`, func(step int, action map[string]any) string {
		switch step {
		case 0:
			return `{"type":"spawn","value":{"children":[{"key":"lexer","run":"r/0/lexer"},{"key":"ast","run":"r/0/ast"}]}}`
		case 1:
			return `{"type":"join","error":{"code":"validation_failed","message":"later","data":{"reason":"not_a_child"}}}`
		default:
			return joinedTwo
		}
	})
	if len(steps) != 4 {
		t.Fatalf("%d decisions: %+v", len(steps), steps)
	}
	// The spawn: an empty grants list is written (no grants), a nil one is not (the parent's).
	spawnAction, _ := json.Marshal(steps[0].action)
	wantChildren := `[{"key":"lexer","input":{"part":"lexer"},"grants":[]},{"key":"ast","controller":"reviewer","input":[1,"é"],"budget":{"max_steps":20,"max_cost_usd":0.5},"grants":["fs.read"]}]`
	if !jsonx.EqualJSON(spawnAction, []byte(`{"type":"spawn","children":`+wantChildren+`}`)) {
		t.Fatalf("the spawn action %s", spawnAction)
	}
	if got, want := pendingArgs(t, steps[0].state), digestOf(t, `{"children":`+wantChildren+`}`); got != want {
		t.Fatalf("the spawn digest %s, want %s", got, want)
	}
	// The join of one run names it; its digest is over {"runs"}.
	if got := fmt.Sprint(steps[1].action["runs"]); got != "[r/0/lexer]" {
		t.Fatalf("the first join %v", steps[1].action)
	}
	if got, want := pendingArgs(t, steps[1].state), digestOf(t, `{"runs":["r/0/lexer"]}`); got != want {
		t.Fatalf("the join digest %s, want %s", got, want)
	}
	if failure, ok := refused.(*reins.Error); !ok || failure.Code != reins.CodeValidationFailed || failure.Data["reason"] != "not_a_child" {
		t.Fatalf("the refused join: %#v", refused)
	}
	if steps[2].action["type"] != "join" || finishOutput(t, steps) != `{"rest":2}` {
		t.Fatalf("after the refusal: %v, %v", steps[2].action, steps[3].action)
	}
	if len(spawnedSeen) != 2 || spawnedSeen[1] != (reins.SpawnedChild{Key: "ast", Run: "r/0/ast"}) {
		t.Fatalf("spawned %+v", spawnedSeen)
	}

	// A join of every child: {} is the digest, and the results keep their numbers exact.
	script2 := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		if _, err := ctx.Spawn(reins.ChildSpec{Key: "lexer"}); err != nil {
			return reins.Outcome{}, err
		}
		joined, err := ctx.Join()
		if err != nil {
			return reins.Outcome{}, err
		}
		joinedSeen = joined
		return ctx.Success(map[string]any{"joined": joined})
	})
	steps = playChildren(t, script2, `{}`, func(step int, action map[string]any) string {
		if step == 0 {
			if !jsonx.EqualJSON(mustMarshal(t, action), []byte(`{"type":"spawn","children":[{"key":"lexer","input":null}]}`)) {
				t.Errorf("a child without input: %v", action)
			}
			return `{"type":"spawn","value":{"children":[{"key":"lexer","run":"r/0/lexer"}]}}`
		}
		if _, present := action["runs"]; present {
			t.Errorf("a join of every child names runs: %v", action)
		}
		return joinedTwo
	})
	if got, want := pendingArgs(t, steps[1].state), digestOf(t, `{}`); got != want {
		t.Fatalf("the digest of a join without runs %s, want %s", got, want)
	}
	if len(joinedSeen) != 2 || joinedSeen[0].Status != reins.StatusCompleted || string(joinedSeen[0].Output) != `{"tokens":12345678901234567890}` ||
		len(joinedSeen[0].Diffs) != 1 || *joinedSeen[0].Diffs[0].Bytes != 120 || joinedSeen[0].Evidence[0].Revision != "rev_2" ||
		joinedSeen[1].Error == nil || joinedSeen[1].Error.Code != reins.CodeBlocked || joinedSeen[1].Output != nil {
		t.Fatalf("joined %+v", joinedSeen)
	}
	if output := finishOutput(t, steps); !strings.Contains(output, `12345678901234567890`) {
		t.Fatalf("the output lost the number: %s", output)
	}
}

func TestScriptChildActionsWithBadArguments(t *testing.T) {
	cases := []struct {
		name string
		call func(ctx *reins.ScriptContext) error
	}{
		{"spawn of no children", func(ctx *reins.ScriptContext) error { _, err := ctx.Spawn(); return err }},
		{"spawn of an empty list", func(ctx *reins.ScriptContext) error { _, err := ctx.Spawn([]reins.ChildSpec{}...); return err }},
		{"a key that is not a name", func(ctx *reins.ScriptContext) error {
			_, err := ctx.Spawn(reins.ChildSpec{Key: "no spaces"})
			return err
		}},
		{"a controller that is not a name", func(ctx *reins.ScriptContext) error {
			_, err := ctx.Spawn(reins.ChildSpec{Key: "a", Controller: ".hidden"})
			return err
		}},
		{"a grant that is not an effect class", func(ctx *reins.ScriptContext) error {
			_, err := ctx.Spawn(reins.ChildSpec{Key: "a", Grants: []string{"fs.everything"}})
			return err
		}},
		{"a negative cost", func(ctx *reins.ScriptContext) error {
			_, err := ctx.Spawn(reins.ChildSpec{Key: "a", Budget: &reins.Budget{MaxCostUSD: dollars(-1)}})
			return err
		}},
		{"an input that is not JSON", func(ctx *reins.ScriptContext) error {
			_, err := ctx.Spawn(reins.ChildSpec{Key: "a", Input: json.RawMessage(`{`)})
			return err
		}},
		{"a join of an empty list", func(ctx *reins.ScriptContext) error { _, err := ctx.Join([]string{}...); return err }},
		{"a join that names a run twice", func(ctx *reins.ScriptContext) error { _, err := ctx.Join("r/0/a", "r/0/b", "r/0/a"); return err }},
		{"a join of a value that is not a run ID", func(ctx *reins.ScriptContext) error { _, err := ctx.Join("r/0/a b"); return err }},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			handled := false
			script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
				if err := c.call(ctx); err != nil {
					handled = true
				}
				return ctx.Success(nil)
			})
			steps := playChildren(t, script, `{}`, func(int, map[string]any) string { return `{}` })
			last := steps[len(steps)-1]
			if last.err == nil || reins.ScriptErrorReason(last.err) != reins.ScriptBadArguments || handled {
				t.Fatalf("decided %+v (handled %v), want bad_arguments", last, handled)
			}
		})
	}
}

// replayChildren decides once with a journal that records entry and a script that spawns one
// child and joins it.
func replayChildren(t *testing.T, script *reins.ScriptController, journal string, pending string, event string) error {
	t.Helper()
	var decoded reins.ControllerEvent
	if err := json.Unmarshal([]byte(event), &decoded); err != nil {
		t.Fatal(err)
	}
	state := `{"journal":` + journal + `,"pending":` + pending + `}`
	_, err := script.DecideNow(reins.DecideCall{ID: "r/9", Run: "r", Input: json.RawMessage(`{}`), State: json.RawMessage(state), Event: decoded})
	return err
}

func spawnOneAndJoin(key string) *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		if _, err := ctx.Spawn(reins.ChildSpec{Key: key, Input: map[string]any{"n": 1}}); err != nil {
			return reins.Outcome{}, err
		}
		if _, err := ctx.Join(); err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(nil)
	})
}

func TestScriptChildEntriesAreReadAsRecorded(t *testing.T) {
	spawnDigest := digestOf(t, `{"children":[{"key":"a","input":{"n":1}}]}`)
	joinDigest := digestOf(t, `{}`)
	spawnEntry := func(value string) string {
		return `[{"type":"spawn","value":` + value + `,"args":"` + spawnDigest + `"}]`
	}
	pendingJoin := `{"type":"join","args":"` + joinDigest + `"}`
	pendingSpawn := `{"type":"spawn","args":"` + spawnDigest + `"}`
	spawnedA := `{"children":[{"key":"a","run":"r/0/a"}]}`

	// A replay that spawns other children is not deterministic, at the spawn's step.
	err := replayChildren(t, spawnOneAndJoin("b"), spawnEntry(spawnedA), pendingJoin, `{"type":"join","value":{"children":[]}}`)
	if reins.ScriptErrorReason(err) != reins.ScriptNotDeterministic || fmt.Sprint(err.(*reins.Error).Data["step"]) != "0" {
		t.Fatalf("a replay with another child: %v", err)
	}
	// The same script replays the journal and ends.
	if err := replayChildren(t, spawnOneAndJoin("a"), spawnEntry(spawnedA), pendingJoin, `{"type":"join","value":{"children":[]}}`); err != nil {
		t.Fatalf("a faithful replay: %v", err)
	}
	// A spawn entry whose value is not the children of a spawn is a bad journal.
	for _, value := range []string{`{"children":[{"key":"a"}]}`, `{"children":"a"}`, `null`, `{"children":[],"more":1}`} {
		err := replayChildren(t, spawnOneAndJoin("a"), spawnEntry(value), pendingJoin, `{"type":"join","value":{"children":[]}}`)
		if reins.ScriptErrorReason(err) != reins.ScriptBadJournal {
			t.Errorf("the spawn value %s: %v", value, err)
		}
	}
	// A join value that is not the results of a join is a bad journal; null optional members
	// inside one count as absent.
	result := func(extra string, member ...string) string {
		run, status := "r/0/a", "completed"
		if len(member) == 2 {
			run, status = member[0], member[1]
		}
		return `{"type":"join","value":{"children":[{"key":"a","run":"` + run + `","status":"` + status + `","diffs":[{"ref":"d","workspace":"w","base_revision":"r1","revision":"r2","bytes":null,"digest":null,"files":null}],"evidence":[{"name":"t","passed":true,"call":"c","effect":"e","tool":"x","summary":null,"workspace":null,"revision":null}]` + extra + `}]}}`
	}
	if err := replayChildren(t, spawnOneAndJoin("a"), spawnEntry(spawnedA), pendingJoin, result(`,"error":null`)); err != nil {
		t.Fatalf("a join result with null optional members: %v", err)
	}
	for _, event := range []string{result("", "r/0/a", "done"), result("", "has space", "completed"), `{"type":"join","value":{"children":[{"key":"a"}]}}`, `{"type":"join","value":{}}`} {
		if err := replayChildren(t, spawnOneAndJoin("a"), spawnEntry(spawnedA), pendingJoin, event); reins.ScriptErrorReason(err) != reins.ScriptBadJournal {
			t.Errorf("the join event %s: %v", event, err)
		}
	}
	// A pending spawn and a spawn entry are recordable (section 6.8.2): the outcome completes it.
	if err := replayChildren(t, spawnOneAndJoin("a"), `[]`, pendingSpawn, `{"type":"spawn","value":`+spawnedA+`}`); err != nil {
		t.Fatalf("a pending spawn: %v", err)
	}
	// An entry of an unknown type is not.
	if err := replayChildren(t, spawnOneAndJoin("a"), `[{"type":"fork","args":"`+spawnDigest+`"}]`, pendingJoin, `{"type":"join","value":{"children":[]}}`); reins.ScriptErrorReason(err) != reins.ScriptBadJournal {
		t.Fatalf("an entry of type fork: %v", err)
	}
}

func TestScriptCapabilitiesIncludeChildren(t *testing.T) {
	found := false
	for _, capability := range reins.Script(nil).Capabilities() {
		found = found || capability == reins.CapChildren
	}
	if !found {
		t.Fatalf("the script capabilities %v lack children", reins.ScriptCapabilities)
	}
}

// inputRequired is the event of an MCP tool that needs input; requests is the JSON object of
// data.input_requests.
func inputRequired(name, continuation, requests string) string {
	return `{"type":"tool","name":"` + name + `","error":{"code":"tool_failed","message":"needs input","data":{"reason":"input_required","continuation":"` + continuation + `","input_requests":` + requests + `}}}`
}

func mcpScript(rounds int, results *[]any) *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		outcome, err := ctx.MCPCallWithRounds("tracker", "create_issue", map[string]any{"title": "t"}, rounds)
		if err != nil {
			*results = append(*results, err)
			return ctx.Success(map[string]any{"error": err})
		}
		*results = append(*results, outcome)
		return ctx.Success(map[string]any{"value": outcome.Value, "evidence": outcome.Evidence})
	})
}

func TestMCPCallAnswersRequestsInUTF16Order(t *testing.T) {
	// U+1F600 is a surrogate pair (0xD83D 0xDE00) and sorts before U+E000 in UTF-16, after it
	// in code points and in UTF-8 bytes; "b" sorts after both "B" and "a".
	requests := `{"\ue000":{"kind":"elicitation","prompt":"private use"},"\ud83d\ude00":{"kind":"elicitation","prompt":"emoji","schema":true},"b":{"kind":"sampling","role":"writer","request":{"n":1}},"B":{"kind":"elicitation","prompt":"upper","schema":null}}`
	var results []any
	var asked []string
	steps := playChildren(t, mcpScript(reins.DefaultMCPRounds, &results), `{}`, func(step int, action map[string]any) string {
		switch action["type"] {
		case "tool":
			if action["name"] == "mcp.tracker.create_issue" {
				return inputRequired("mcp.tracker.create_issue", "mc_1", requests)
			}
			if action["name"] != "mcp.tracker" {
				t.Fatalf("the tool %v", action["name"])
			}
			args, _ := json.Marshal(action["args"])
			want := `{"continuation":"mc_1","responses":{"B":"upper!","b":{"text":"drafted"},"\ue000":"private use!","\ud83d\ude00":"emoji!"}}`
			if !jsonx.EqualJSON(args, []byte(want)) {
				t.Fatalf("the companion's arguments %s", args)
			}
			return `{"type":"tool","name":"mcp.tracker","value":{"issue":42},"evidence":[{"name":"filed","passed":true,"call":"c","effect":"e","tool":"mcp.tracker"}]}`
		case "input":
			prompt := action["prompt"].(string)
			asked = append(asked, prompt)
			_, hasSchema := action["schema"]
			if hasSchema != (prompt == "emoji") {
				t.Errorf("the input %v", action)
			}
			return `{"type":"input","value":"` + prompt + `!"}`
		case "model":
			asked = append(asked, "model "+action["name"].(string))
			return `{"type":"model","name":"writer","value":{"text":"drafted"}}`
		}
		t.Fatalf("the action %v", action)
		return ""
	})
	if got := strings.Join(asked, ","); got != "upper,model writer,emoji,private use" {
		t.Fatalf("asked in the order %s", got)
	}
	if output := finishOutput(t, steps); !strings.Contains(output, `"issue":42`) || !strings.Contains(output, `"filed"`) {
		t.Fatalf("the output %s", output)
	}
}

func TestMCPCallRoundsAreBounded(t *testing.T) {
	for _, c := range []struct{ asked, answered int }{{0, 1}, {1, 1}, {3, 3}, {moreThanMaxRounds(), reins.MaxMCPRounds}} {
		t.Run(fmt.Sprint(c.asked), func(t *testing.T) {
			var results []any
			companions := 0
			steps := playChildren(t, mcpScript(c.asked, &results), `{}`, func(step int, action map[string]any) string {
				switch action["type"] {
				case "tool":
					if action["name"] == "mcp.tracker" {
						companions++
					}
					return inputRequired(action["name"].(string), fmt.Sprintf("mc_%d", step), `{"q":{"kind":"elicitation","prompt":"again?"}}`)
				case "input":
					return `{"type":"input","value":"yes"}`
				}
				t.Fatalf("the action %v", action)
				return ""
			})
			finishOutput(t, steps)
			failure, ok := results[len(results)-1].(*reins.Error)
			want := fmt.Sprintf("the MCP server tracker kept asking for input after %d rounds", c.answered)
			if !ok || failure.Code != reins.CodeBlocked || failure.Message != want || failure.Data != nil || companions != c.answered {
				t.Fatalf("ended with %#v after %d companion calls, want %q", results[len(results)-1], companions, want)
			}
		})
	}
}

// moreThanMaxRounds is more rounds than MCPCallWithRounds answers.
func moreThanMaxRounds() int { return reins.MaxMCPRounds + 1 }

func TestMCPCallReturnsWhatItCannotAnswer(t *testing.T) {
	unreadable := []struct{ name, data string }{
		{"no continuation", `{"reason":"input_required","input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}`},
		{"a continuation that is not text", `{"reason":"input_required","continuation":7,"input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}`},
		{"no requests", `{"reason":"input_required","continuation":"c","input_requests":{}}`},
		{"requests that are a list", `{"reason":"input_required","continuation":"c","input_requests":[{"kind":"elicitation","prompt":"p"}]}`},
		{"a request that is not an object", `{"reason":"input_required","continuation":"c","input_requests":{"q":"p"}}`},
		{"an unknown kind", `{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"url","prompt":"p"}}}`},
		{"an elicitation without a prompt", `{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"elicitation"}}}`},
		{"a schema that is text", `{"reason":"input_required","continuation":"c","input_requests":{"a":{"kind":"elicitation","prompt":"p"},"q":{"kind":"elicitation","prompt":"p","schema":"object"}}}`},
		{"a role that is not a name", `{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"sampling","role":"no role","request":{}}}}`},
		{"a sampling request that is not an object", `{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"sampling","role":"writer","request":[]}}}`},
		{"another reason", `{"reason":"not_found","continuation":"c","input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}`},
		{"no data", `null`},
	}
	for _, c := range unreadable {
		t.Run(c.name, func(t *testing.T) {
			var results []any
			event := `{"type":"tool","name":"mcp.tracker.create_issue","error":{"code":"tool_failed","message":"cannot","data":` + c.data + `}}`
			steps := playChildren(t, mcpScript(reins.DefaultMCPRounds, &results), `{}`, func(step int, action map[string]any) string {
				if step > 0 {
					t.Fatalf("asked again: %v", action)
				}
				return event
			})
			finishOutput(t, steps)
			failure, ok := results[0].(*reins.Error)
			if len(steps) != 2 || !ok || failure.Code != reins.CodeToolFailed || failure.Message != "cannot" {
				t.Fatalf("ended with %#v after %d decisions", results[0], len(steps))
			}
		})
	}
	// Another error code with input_required data is the tool's error too.
	var results []any
	playChildren(t, mcpScript(reins.DefaultMCPRounds, &results), `{}`, func(step int, action map[string]any) string {
		if step > 0 {
			t.Fatalf("asked again: %v", action)
		}
		return `{"type":"tool","name":"mcp.tracker.create_issue","error":{"code":"blocked","message":"no","data":{"reason":"input_required","continuation":"c","input_requests":{"q":{"kind":"elicitation","prompt":"p"}}}}}`
	})
	if failure, ok := results[0].(*reins.Error); !ok || failure.Code != reins.CodeBlocked {
		t.Fatalf("ended with %#v", results[0])
	}
}

func TestMCPCallOfAServerThatIsNotAName(t *testing.T) {
	var results []any
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		_, err := ctx.MCPCall("bad server", "tool", nil)
		results = append(results, err)
		return ctx.Success(nil)
	})
	steps := playChildren(t, script, `{}`, func(int, map[string]any) string { return `{}` })
	if last := steps[len(steps)-1]; reins.ScriptErrorReason(last.err) != reins.ScriptBadArguments || len(results) != 0 {
		t.Fatalf("decided %+v", last)
	}
}

// The scripts of testdata/scriptjournal/src/main.rs for child runs and MCP input.
func init() {
	scripts["children"] = childrenScript
	scripts["mcp"] = mcpRoundsScript
}

// childrenScript is the children script of testdata/scriptjournal/src/main.rs, line for line.
func childrenScript() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		var task struct {
			Children []reins.ChildSpec `json:"children"`
		}
		_ = ctx.DecodeTask(&task)
		spawned, err := ctx.Spawn(task.Children...)
		if err != nil {
			return ctx.Blocked("the spawn failed", map[string]any{"cause": err})
		}
		var first any
		if results, err := ctx.Join(spawned[0].Run); err != nil {
			first = map[string]any{"error": err}
		} else {
			first = map[string]any{"ok": results}
		}
		rest, err := ctx.Join()
		if err != nil {
			return ctx.Blocked("the join failed", map[string]any{"cause": err})
		}
		return ctx.Success(map[string]any{"spawned": spawned, "first": first, "rest": rest})
	})
}

// mcpRoundsScript is the mcp script of testdata/scriptjournal/src/main.rs.
func mcpRoundsScript() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		var task struct {
			Rounds *int            `json:"rounds"`
			Args   json.RawMessage `json:"args"`
		}
		_ = ctx.DecodeTask(&task)
		rounds := reins.DefaultMCPRounds
		if task.Rounds != nil {
			rounds = *task.Rounds
		}
		var args any
		if task.Args != nil {
			args = task.Args
		}
		output, err := ctx.MCPCallWithRounds("tracker", "create_issue", args, rounds)
		if err != nil {
			return ctx.Success(map[string]any{"error": err})
		}
		return ctx.Success(map[string]any{"value": output.Value, "evidence": output.Evidence})
	})
}

// TestScriptChildAndMCPJournalsAreSharedWithRust extends TestScriptJournalsAreSharedWithRust to
// spawn, join and mcp_call: Rust and Go decide every request identically, each continuing the
// other's journal.
func TestScriptChildAndMCPJournalsAreSharedWithRust(t *testing.T) {
	rust := startRustHelper(t)
	children := `{"children":[{"key":"lexer","input":{"part":"lexer","big":12345678901234567890}},` +
		`{"key":"ast","controller":"reviewer","input":[1,"\u00e9"],"budget":{"max_steps":20,"max_cost_usd":0.5},"grants":[]}]}`
	for _, refuseFirst := range []bool{false, true} {
		decisions := journalScenario(t, rust, "children", children, func(step int, action map[string]any) string {
			switch {
			case action["type"] == "spawn":
				return `{"type":"spawn","value":{"children":[{"key":"lexer","run":"run/0/lexer"},{"key":"ast","run":"run/0/ast"}]}}`
			case action["runs"] != nil && refuseFirst:
				return `{"type":"join","error":{"code":"validation_failed","message":"run/0/lexer is not a child of this run","data":{"stage":"input","path":"/runs/0","reason":"not_a_child"}}}`
			case action["runs"] != nil:
				return `{"type":"join","value":{"children":[{"key":"lexer","run":"run/0/lexer","status":"completed","output":{"tokens":12},"diffs":[{"ref":"diff_4","workspace":"ws_1","base_revision":"rev_1","revision":"rev_2","bytes":120,"digest":"sha256:786176297c9eeed3eb1b3836e365ccbad88407049c07bb6e5484e1c80dcd9c9f","files":[{"path":"lexer.py","change":"modified"}]}],"evidence":[{"name":"tests","passed":true,"summary":"3 passed","data":{"n":3},"call":"call_1","effect":"run/0/lexer/3","tool":"exec.run","workspace":"ws_1","revision":"rev_2"}]}]}}`
			default:
				return `{"type":"join","value":{"children":[{"key":"ast","run":"run/0/ast","status":"failed","diffs":[],"evidence":[],"error":{"code":"blocked","message":"no plan","data":{"why":1.50}}}]}}`
			}
		})
		if last := decisions[len(decisions)-1]; last.Reply == nil || !strings.Contains(string(last.Reply.Action), `"finish"`) {
			t.Fatalf("children (refused %v): %v", refuseFirst, last)
		}
	}
	// What each language rejects, with the same reason. (A budget below a schema minimum, such
	// as a negative max_cost_usd, is bad_arguments in Go, as section 6.8.7 says; the Rust types
	// do not check those minimums, so Rust proposes the spawn and the runtime refuses it.)
	for name, input := range map[string]string{
		"no children":    `{"children":[]}`,
		"a bad grant":    `{"children":[{"key":"a","input":1,"grants":["everything"]}]}`,
		"a bad key":      `{"children":[{"key":"no key","input":1}]}`,
		"duplicate keys": `{"children":[{"key":"a","input":1},{"key":"a","input":2}]}`,
	} {
		request := decideRequest{V: 1, Op: "decide", ID: "run/0", Run: "run", Input: json.RawMessage(input), State: json.RawMessage(`{}`), Event: json.RawMessage(`{"type":"start"}`)}
		if fromRust, fromGo := rust.decide(t, "children", request), goDecide(t, "children", request); !sameDecision(fromRust, fromGo) {
			t.Errorf("%s: the languages disagree\nRust: %s\nGo:   %s", name, fromRust, fromGo)
		}
	}

	requests := `{"\ue000":{"kind":"elicitation","mode":"form","prompt":"File it now?","schema":{"type":"object"}},` +
		`"\ud83d\ude00":{"kind":"elicitation","prompt":"Add a label?","schema":null},` +
		`"draft":{"kind":"sampling","role":"writer","request":{"messages":[{"role":"user","content":"Describe it."}],"max_tokens":256}}}`
	for _, c := range []struct {
		input string
		ends  string
	}{
		{`{"args":{"title":"Crash"}}`, `"issue":42`},
		{`{"args":{"title":"Crash"},"rounds":1}`, `kept asking for input after 1 rounds`},
		{`{"rounds":0}`, `kept asking for input after 1 rounds`},
	} {
		decisions := journalScenario(t, rust, "mcp", c.input, func(step int, action map[string]any) string {
			switch action["type"] {
			case "tool":
				if action["name"] == "mcp.tracker.create_issue" || step < 6 {
					return inputRequired(action["name"].(string), fmt.Sprintf("mc_%d", step), requests)
				}
				return `{"type":"tool","name":"mcp.tracker","value":{"issue":42},"evidence":[{"name":"filed","passed":true,"call":"c","effect":"run/9","tool":"mcp.tracker"}]}`
			case "input":
				return `{"type":"input","value":{"action":"accept","content":{"n":1.50}}}`
			default:
				return `{"type":"model","name":"writer","value":{"text":"drafted"}}`
			}
		})
		if last := decisions[len(decisions)-1]; last.Reply == nil || !strings.Contains(string(last.Reply.Action), c.ends) {
			t.Fatalf("mcp %s: %v", c.input, last)
		}
	}
	unreadable := `{"q":{"kind":"elicitation","prompt":"p","schema":"text"}}`
	journalScenario(t, rust, "mcp", `{}`, func(step int, action map[string]any) string {
		return inputRequired(action["name"].(string), "mc_1", unreadable)
	})
}
