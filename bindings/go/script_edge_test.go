package reins_test

// Scripts in Rust and Go that must agree on hard cases: Unicode, numbers at their limits, journals written
// by hand, the bound of the journal, actions that change between two replays. And mistakes that only Go
// allows.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// The scripts of testdata/scriptjournal/src/main.rs that only these tests use.
func init() {
	scripts["echo"] = echoScript
	scripts["unstable"] = unstableScript
}

// member is the member key of an object and whether it is there.
func member(value any, key string) (any, bool) {
	object, _ := value.(map[string]any)
	found, ok := object[key]
	return found, ok
}

// echoScript is the echo script of testdata/scriptjournal/src/main.rs, line for line: it
// performs the calls its input lists and returns what each gave.
func echoScript() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		calls, _ := field(decodeAny(ctx.Task()), "calls").([]any)
		results := []any{}
		for _, call := range calls {
			kind, _ := field(call, "kind").(string)
			name, _ := field(call, "name").(string)
			args := field(call, "args")
			var value any
			var err error
			switch kind {
			case "model":
				var out json.RawMessage
				out, err = ctx.Model(name, args)
				value = decodeAny(out)
			case "tool", "tool_in":
				var out reins.ToolOutcome
				if kind == "tool" {
					out, err = ctx.Tool(name, args)
				} else {
					workspace, _ := field(call, "workspace").(string)
					out, err = ctx.ToolIn(workspace, name, args)
				}
				value = map[string]any{"value": decodeAny(out.Value), "evidence": out.Evidence}
			case "input":
				prompt, _ := field(call, "prompt").(string)
				var out json.RawMessage
				out, err = ctx.Input(prompt)
				value = decodeAny(out)
			case "checkpoint":
				if label, ok := field(call, "label").(string); ok {
					err = ctx.Checkpoint(label)
				} else {
					err = ctx.Checkpoint()
				}
			case "emit":
				if data, present := member(call, "data"); present {
					ctx.Emit(name, data)
				} else {
					ctx.Emit(name)
				}
			default:
				return ctx.Blocked("unknown kind "+kind, nil)
			}
			if err != nil {
				results = append(results, map[string]any{"error": err})
			} else {
				results = append(results, map[string]any{"ok": value})
			}
		}
		return ctx.Success(map[string]any{"results": results})
	})
}

// unstableRuns is the Go counterpart of UNSTABLE_RUNS in the Rust helper.
var unstableRuns atomic.Int64

// unstableScript is the unstable script of the Rust helper: on every other run it breaks the
// determinism rule in the way its input's mode names.
func unstableScript() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		odd := (unstableRuns.Add(1)-1)%2 == 1
		mode, _ := field(decodeAny(ctx.Task()), "mode").(string)
		tool := func(name string, args map[string]any) error {
			_, err := ctx.Tool(name, args)
			return err
		}
		var err error
		switch {
		case mode == "order" && odd:
			if err = tool("b", map[string]any{"n": 2}); err == nil {
				err = tool("a", map[string]any{"n": 1})
			}
		case mode == "args" && odd:
			if err = tool("a", map[string]any{"n": 1, "at": "second run"}); err == nil {
				err = tool("b", map[string]any{"n": 2})
			}
		case mode == "fewer" && odd:
		case mode == "extra" && odd:
			if err = ctx.Checkpoint("extra"); err == nil {
				if err = tool("a", map[string]any{"n": 1}); err == nil {
					err = tool("b", map[string]any{"n": 2})
				}
			}
		default:
			if err = tool("a", map[string]any{"n": 1}); err == nil {
				err = tool("b", map[string]any{"n": 2})
			}
		}
		if err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(nil)
	})
}

// edgeText holds every character class that the escaping rules treat differently: controls,
// quotes, the line separators that JavaScript and Go's encoder escape, HTML characters, a
// combining sequence, the last BMP character, a surrogate pair and right-to-left text.
const edgeText = "\u0000\u0001\u001f\u007f\"\\/\b\f\n\r\t  <&>é" + "é￿\U0001F600שלום"

// edgeKeys are object member names whose order differs between UTF-8 (serde_json's maps), code
// points and UTF-16 (RFC 8785): U+1F600 sorts before U+E000 and U+FFFF in UTF-16 only.
var edgeKeys = map[string]any{
	"": 0, "\u0000": 1, "\u0000workspace": "not the workspace", "a": 2, "A": 3, "é": 4,
	"é": 5, "": 6, "￿": 7, "\U0001F600": 8, " ": 9, "שלום": 10, "~": 11,
}

// edgeNumbers are number literals at the edges of what both languages keep exactly. A double
// is written in its shortest form: serde_json keeps a double, not its literal, and the runtime
// sends values as serde_json writes them.
const edgeNumbers = `{"u64max":18446744073709551615,"i64min":-9223372036854775808,` +
	`"two53plus1":9007199254740993,"negzero":-0,"negzerof":-0.0,"one":1.0,"onefifty":1.50,` +
	`"e21":1e21,"E21":1E+21,"tiny":5e-324,"max":1.7976931348623157e308,"sum":0.30000000000000004,` +
	`"small":1.5e-7,"frac":123456789.12345679,"neg":-1.5e300}`

// nested is depth levels of {"a":[...]} around a string: within serde_json's recursion limit
// of 128 with the request around it.
func nested(depth int) string {
	return strings.Repeat(`{"a":[`, depth) + `"bottom"` + strings.Repeat(`]}`, depth)
}

// echoResponder answers every action of the echo script with edge-case values.
func echoResponder(t *testing.T) responder {
	return func(step int, action map[string]any) string {
		name, _ := action["name"].(string)
		switch action["type"] {
		case "model":
			return fmt.Sprintf(`{"type":"model","name":%q,"value":{"text":%s,"keys":%s,"numbers":%s,"deep":%s,"step":%d}}`,
				name, mustMarshal(t, edgeText), mustMarshal(t, edgeKeys), edgeNumbers, nested(40), step)
		case "tool":
			if strings.HasPrefix(name, "fails") {
				return fmt.Sprintf(`{"type":"tool","name":%q,"error":{"code":"x_tool_broke","message":%s,"retryable":false,"data":{"text":%s,"numbers":%s}}}`,
					name, mustMarshal(t, "it broke: "+edgeText), mustMarshal(t, edgeText), edgeNumbers)
			}
			return fmt.Sprintf(`{"type":"tool","name":%q,"value":{"text":%s,"numbers":%s},"evidence":[`+
				`{"name":"check","passed":true,"summary":%s,"call":"c_1","effect":"run/1","tool":%q,"data":{"keys":%s}},`+
				`{"name":"check.2","passed":false,"call":"c_2","effect":"run/2","tool":%q,"workspace":"ws_2","revision":"rev_9","data":null}]}`,
				name, mustMarshal(t, edgeText), edgeNumbers, mustMarshal(t, edgeText), name, mustMarshal(t, edgeKeys), name)
		case "checkpoint":
			return `{"type":"checkpoint","value":{}}`
		case "input":
			return fmt.Sprintf(`{"type":"input","value":%s}`, mustMarshal(t, edgeText))
		}
		t.Fatalf("an unexpected action %v", action)
		return ""
	}
}

// echoInput is the echo script's input for these calls.
func echoInput(t *testing.T, calls ...map[string]any) string {
	return string(mustMarshal(t, map[string]any{"calls": calls}))
}

// finalOutput is the output of the finish action that ends a scenario.
func finalOutput(t *testing.T, decisions []decided) map[string]any {
	t.Helper()
	last := decisions[len(decisions)-1]
	if last.Reply == nil {
		t.Fatalf("the scenario ended with %s", last)
	}
	action, _ := decodeAny(last.Reply.Action).(map[string]any)
	if action["type"] != "finish" {
		t.Fatalf("the scenario ended with %s", last.Reply.Action)
	}
	output, _ := action["output"].(map[string]any)
	return output
}

// resultMessages are the error messages of the echo results, in order ("" for a success).
func resultMessages(output map[string]any) []string {
	results, _ := output["results"].([]any)
	var messages []string
	for _, result := range results {
		message, _ := field(field(result, "error"), "message").(string)
		messages = append(messages, message)
	}
	return messages
}

// TestScriptEdgeCasesMatchRust drives the echo script of both languages through the same
// requests, each continuing the other's journal, with the inputs where they could part:
// Unicode in names, keys and values, numbers at the edges of 64 bits and doubles, deep nesting,
// long strings, custom events with and without data, and every argument that a context call
// rejects. At every step the decisions must be identical.
func TestScriptEdgeCasesMatchRust(t *testing.T) {
	rust := startRustHelper(t)
	var numbers map[string]any
	if err := json.Unmarshal([]byte(edgeNumbers), &numbers); err != nil {
		t.Fatal(err)
	}
	long := strings.Repeat("abé\U0001F600 \"", 20000)

	t.Run("unicode, numbers and nesting", func(t *testing.T) {
		args := map[string]any{"keys": edgeKeys, "text": edgeText, "deep": json.RawMessage(nested(40)), "numbers": json.RawMessage(edgeNumbers)}
		decisions := journalScenario(t, rust, "echo", echoInput(t,
			map[string]any{"kind": "emit", "name": "x_before", "data": map[string]any{"text": edgeText}},
			map[string]any{"kind": "model", "name": "coder", "args": args},
			map[string]any{"kind": "tool", "name": "fs.read-1", "args": args},
			map[string]any{"kind": "tool_in", "name": "fs.read-1", "workspace": "ws_2", "args": args},
			map[string]any{"kind": "tool", "name": "fails.too", "args": map[string]any{"\u0000workspace": "ws_2"}},
			map[string]any{"kind": "input", "prompt": edgeText},
			map[string]any{"kind": "checkpoint", "label": "חצי \U0001F600"},
			map[string]any{"kind": "checkpoint"},
			map[string]any{"kind": "model", "name": "coder", "args": map[string]any{"long": long}},
		), echoResponder(t))
		if len(decisions) != 9 {
			t.Fatalf("%d decisions, want 9", len(decisions))
		}
		output := finalOutput(t, decisions)
		if messages := resultMessages(output); messages[4] != "it broke: "+edgeText {
			t.Fatalf("the tool error came back as %q", messages[4])
		}
	})

	t.Run("custom events", func(t *testing.T) {
		decisions := journalScenario(t, rust, "echo", echoInput(t,
			map[string]any{"kind": "emit", "name": "x_none"},
			map[string]any{"kind": "emit", "name": "x_null", "data": nil},
			map[string]any{"kind": "emit", "name": "x_text", "data": edgeText},
			map[string]any{"kind": "emit", "name": "x_numbers", "data": json.RawMessage(edgeNumbers)},
			map[string]any{"kind": "checkpoint", "label": ""},
			map[string]any{"kind": "emit", "name": "x_after", "data": []any{}},
		), echoResponder(t))
		first := decisions[0]
		var emitted []map[string]json.RawMessage
		if err := json.Unmarshal(first.Reply.Emit, &emitted); err != nil || len(emitted) != 4 {
			t.Fatalf("the first decision emitted %s (%v)", first.Reply.Emit, err)
		}
		if _, ok := emitted[0]["data"]; ok {
			t.Fatalf("an emit without data carries data: %s", first.Reply.Emit)
		}
		if data, ok := emitted[1]["data"]; !ok || string(data) != "null" {
			t.Fatalf("an emit with null data lost it: %s", first.Reply.Emit)
		}
		if len(decisions) != 2 || !strings.Contains(string(decisions[1].Reply.Emit), "x_after") ||
			strings.Contains(string(decisions[1].Reply.Emit), "x_none") {
			t.Fatalf("the emits of the replayed steps were repeated or lost: %v", decisions)
		}
	})

	t.Run("rejected arguments", func(t *testing.T) {
		// Each call the script cannot describe fails the decide call with bad_arguments in both
		// languages: the script does not get an error it could handle (section 6.8.7).
		var calls []map[string]any
		names := []string{
			"", "a b", "é", "é", "\u0000", "a​b", "­", "aা", "ﾞ",
			"x\U0001F3FB", "͸", "a\"b\\c\n", "x" + strings.Repeat("y", 128), "-a",
		}
		for _, name := range names {
			calls = append(calls, map[string]any{"kind": "model", "name": name})
			calls = append(calls, map[string]any{"kind": "tool", "name": name})
		}
		for _, workspace := range []string{"", "ws 1", "ws_é", "\u007f", strings.Repeat("w", 201), "á"} {
			calls = append(calls, map[string]any{"kind": "tool_in", "name": "read", "workspace": workspace})
		}
		for _, args := range []any{json.Number("5"), json.Number("1.0"), json.Number("1e21"), json.Number("-0"),
			"é \u0001", []any{1, "x"}, true, false, json.RawMessage(`[{"a":{}}]`)} {
			calls = append(calls, map[string]any{"kind": "model", "name": "coder", "args": args})
			calls = append(calls, map[string]any{"kind": "tool", "name": "read", "args": args})
		}
		for _, call := range calls {
			// A valid call first: the refusal comes on the second step, after a replay.
			decisions := journalScenario(t, rust, "echo", echoInput(t,
				map[string]any{"kind": "model", "name": "_ok"}, call), echoResponder(t))
			last := decisions[len(decisions)-1]
			if len(decisions) != 2 || last.Error == nil || reins.ScriptErrorReason(last.Error) != reins.ScriptBadArguments {
				t.Fatalf("%v: %d decisions, the last %s; want bad_arguments", call, len(decisions), last)
			}
		}
		// "_ok" as a model and as a tool are valid calls.
		decisions := journalScenario(t, rust, "echo", echoInput(t,
			map[string]any{"kind": "model", "name": "_ok"}, map[string]any{"kind": "tool", "name": "_ok"}), echoResponder(t))
		if messages := resultMessages(finalOutput(t, decisions)); len(messages) != 2 || messages[0] != "" || messages[1] != "" {
			t.Fatalf("valid calls: %q", messages)
		}
	})

	t.Run("an invalid custom event name fails the decision", func(t *testing.T) {
		for _, name := range []string{"x é", "", "x́"} {
			journalScenario(t, rust, "echo", echoInput(t,
				map[string]any{"kind": "emit", "name": name, "data": 1},
				map[string]any{"kind": "checkpoint"},
			), echoResponder(t))
		}
	})

	t.Run("hand-written journals", func(t *testing.T) {
		digest := func(args map[string]any) string { return jsonx.Digest([]byte(jsonx.CanonicalValue(args))) }
		toolArgs := digest(map[string]any{})
		inputArgs := digest(map[string]any{"prompt": "p"})
		// With one tool call the script finishes on the recorded entry, so the output shows what
		// each language read from it; with an input after it, how the second entry matched.
		toolOnly := echoInput(t, map[string]any{"kind": "tool", "name": "read"})
		toolThenInput := echoInput(t,
			map[string]any{"kind": "tool", "name": "read"},
			map[string]any{"kind": "input", "prompt": "p"},
		)
		start := `{"type":"start"}`
		withInput := func(input, state string) decideRequest {
			return decideRequest{V: 1, Op: "decide", ID: "run/5", Run: "run", Input: json.RawMessage(input),
				State: json.RawMessage(state), Event: json.RawMessage(start)}
		}
		request := func(state string) decideRequest { return withInput(toolThenInput, state) }
		entry := func(rest string) decideRequest {
			return withInput(toolOnly, `{"journal":[{"type":"tool","name":"read","args":"`+toolArgs+`",`+rest+`}]}`)
		}
		cases := map[string]decideRequest{
			"error with null retryable": (entry(`"error":{"code":"x_a","message":"m","retryable":null}`)),
			"error with null data":      (entry(`"error":{"code":"x_a","message":"m","data":null}`)),
			"error with a stray member": (entry(`"error":{"code":"x_a","message":"m","x_extra":1}`)),
			"error without a message":   (entry(`"error":{"code":"x_a"}`)),
			"error with a bad code":     (entry(`"error":{"code":"x_","message":"m"}`)),
			"error that is a string":    (entry(`"error":"broken"`)),
			"evidence with null members": (entry(`"value":1,"evidence":[{"name":"c","passed":true,"call":"c1",` +
				`"effect":"run/1","tool":"read","summary":null,"workspace":null,"revision":null}]`)),
			"evidence with a stray member": (entry(`"value":1,"evidence":[{"name":"c","passed":true,` +
				`"call":"c1","effect":"run/1","tool":"read","x_more":1}]`)),
			"evidence that is not a list": (entry(`"value":1,"evidence":{"name":"c"}`)),
			"evidence with a workspace but no revision": (entry(`"value":1,"evidence":[{"name":"c","passed":true,` +
				`"call":"c1","effect":"run/1","tool":"read","workspace":"ws_2"}]`)),
			"evidence with a revision but no workspace": (entry(`"value":1,"evidence":[{"name":"c","passed":true,` +
				`"call":"c1","effect":"run/1","tool":"read","revision":"rev_2"}]`)),
			"evidence with a workspace and its revision": (entry(`"value":1,"evidence":[{"name":"c","passed":true,` +
				`"call":"c1","effect":"run/1","tool":"read","workspace":"ws_2","revision":"rev_2"}]`)),
			"no value": (entry(`"evidence":[]`)),
			"input with a name": request(`{"journal":[{"type":"tool","name":"read","args":"` + toolArgs + `","value":1},` +
				`{"type":"input","name":"p","args":"` + inputArgs + `","value":2}]}`),
			"input with a null name": request(`{"journal":[{"type":"tool","name":"read","args":"` + toolArgs + `","value":1},` +
				`{"type":"input","name":null,"args":"` + inputArgs + `","value":2}]}`),
			"name that is a number":  request(`{"journal":[{"type":"tool","name":7,"args":"` + toolArgs + `","value":1}]}`),
			"args that are a number": request(`{"journal":[{"type":"tool","name":"read","args":7,"value":1}]}`),
		}
		for name, request := range cases {
			fromRust := rust.decide(t, "echo", request)
			fromGo := goDecide(t, "echo", request)
			if !sameDecision(fromRust, fromGo) {
				t.Errorf("%s: the languages disagree\nRust: %s\nGo:   %s", name, fromRust, fromGo)
			}
		}
	})

	t.Run("the journal bound to the byte", func(t *testing.T) {
		input := echoInput(t, map[string]any{"kind": "model", "name": "coder"})
		first := rust.decide(t, "echo", decideRequest{V: 1, Op: "decide", ID: "run/0", Run: "run",
			Input: json.RawMessage(input), State: json.RawMessage(`{}`), Event: json.RawMessage(`{"type":"start"}`)})
		if first.Reply == nil {
			t.Fatalf("the first decision: %s", first)
		}
		outcome := func(padding int) decided {
			value := fmt.Sprintf(`{"text":%s,"keys":%s,"numbers":%s,"pad":"%s"}`,
				mustMarshal(t, edgeText), mustMarshal(t, edgeKeys), edgeNumbers, strings.Repeat("a", padding))
			request := decideRequest{V: 1, Op: "decide", ID: "run/1", Run: "run", Input: json.RawMessage(input),
				State: first.Reply.State, Event: json.RawMessage(`{"type":"model","name":"coder","value":` + value + `}`)}
			fromRust := rust.decide(t, "echo", request)
			fromGo := goDecide(t, "echo", request)
			if !sameDecision(fromRust, fromGo) {
				t.Fatalf("padding %d: the languages disagree\nRust: %.400s\nGo:   %.400s", padding, fromRust, fromGo)
			}
			return fromRust
		}
		over := outcome(1 << 20)
		if over.Error == nil {
			t.Fatalf("a journal over 1 MiB was accepted")
		}
		if limit, _ := asInt(field(over.Error.Data, "limit")); reins.ScriptErrorReason(over.Error) != reins.ScriptJournalLimit || limit != 1<<20 {
			t.Fatalf("a journal over 1 MiB: %s", over)
		}
		size, ok := asInt(field(over.Error.Data, "size"))
		if !ok || size <= 1<<20 {
			t.Fatalf("a journal over 1 MiB has the size %v", field(over.Error.Data, "size"))
		}
		exact := 2<<20 - size
		if fits := outcome(exact); fits.Reply == nil {
			t.Fatalf("a journal of exactly 1 MiB was refused: %s", fits)
		}
		one := outcome(exact + 1)
		if one.Error == nil {
			t.Fatalf("a journal one byte over 1 MiB was accepted")
		}
		if size, _ := asInt(field(one.Error.Data, "size")); reins.ScriptErrorReason(one.Error) != reins.ScriptJournalLimit || size != 1<<20+1 {
			t.Fatalf("a journal one byte over 1 MiB: %s", one)
		}
	})
}

// asInt is a JSON number of an error's data as an int.
func asInt(value any) (int, bool) {
	switch value := value.(type) {
	case int:
		return value, true
	case float64:
		return int(value), value == float64(int(value))
	case json.Number:
		n, err := value.Int64()
		return int(n), err == nil
	}
	return 0, false
}

func errorMessage(d decided) string {
	if d.Error == nil {
		return ""
	}
	return d.Error.Message
}

// TestUnstableScriptsFailTheSameWayInBothLanguages runs scripts that break the determinism rule
// on their second run: effects in another order, other arguments, fewer or more actions. Both
// languages must fail the second decision with not_deterministic at the same step instead of
// continuing from a wrong position.
func TestUnstableScriptsFailTheSameWayInBothLanguages(t *testing.T) {
	digest := func(args map[string]any) string { return jsonx.Digest([]byte(jsonx.CanonicalValue(args))) }
	a := digest(map[string]any{"n": 1})
	// Each mode, the step data.step names and what the message mentions.
	modes := map[string]struct {
		step    int
		mention string
	}{
		"order": {0, "asked for tool b"},
		"args":  {0, digest(map[string]any{"n": 1, "at": "second run"})},
		"fewer": {0, "ended after 0 steps"},
		"extra": {0, "asked for checkpoint"},
	}
	for mode, want := range modes {
		t.Run(mode, func(t *testing.T) {
			rust := startRustHelper(t)
			unstableRuns.Store(0)
			decisions := journalScenario(t, rust, "unstable", fmt.Sprintf(`{"mode":%q}`, mode),
				func(step int, action map[string]any) string {
					return fmt.Sprintf(`{"type":"tool","name":%q,"value":null}`, action["name"])
				})
			last := decisions[len(decisions)-1]
			if len(decisions) != 2 || last.Error == nil || reins.ScriptErrorReason(last.Error) != reins.ScriptNotDeterministic {
				t.Fatalf("%d decisions, the last %s; want not_deterministic", len(decisions), last)
			}
			if step, _ := asInt(field(last.Error.Data, "step")); step != want.step || !strings.Contains(last.Error.Message, want.mention) {
				t.Fatalf("the error %s, want step %d and a message with %q", last, want.step, want.mention)
			}
		})
	}

	t.Run("an outcome for another action", func(t *testing.T) {
		rust := startRustHelper(t)
		unstableRuns.Store(0)
		state := `{"journal":[],"pending":{"type":"tool","name":"a","args":"` + a + `"}}`
		for event, unexpected := range map[string]bool{
			`{"type":"model","name":"a","value":1}`:   true,
			`{"type":"tool","name":"b","value":1}`:    true,
			`{"type":"input","value":1}`:              true,
			`{"type":"checkpoint","value":{}}`:        true,
			`{"type":"tool","name":"a","value":"é "}`: false,
		} {
			request := decideRequest{V: 1, Op: "decide", ID: "run/1", Run: "run", Input: json.RawMessage(`{"mode":"order"}`),
				State: json.RawMessage(state), Event: json.RawMessage(event)}
			fromRust := rust.decide(t, "unstable", request)
			fromGo := goDecide(t, "unstable", request)
			if !sameDecision(fromRust, fromGo) {
				t.Fatalf("%s: the languages disagree\nRust: %s\nGo:   %s", event, fromRust, fromGo)
			}
			if unexpected != (reins.ScriptErrorReason(fromRust.Error) == reins.ScriptUnexpectedEvent) || unexpected == (fromRust.Error == nil) {
				t.Fatalf("%s: %s, want unexpected_event: %v", event, fromRust, unexpected)
			}
		}
	})
}

// TestScriptsThatMisuseTheirContext covers what only Go scripts can do wrong: panic, call the
// context from another goroutine, block, encode nothing or give an output that is not JSON.
// Each fails the decide call with internal (or the decide context's error) and never hangs the
// caller.
func TestScriptsThatMisuseTheirContext(t *testing.T) {
	start := reins.DecideCall{ID: "run/0", Run: "run", Input: json.RawMessage(`{}`), State: json.RawMessage(`{}`),
		Event: reins.ControllerEvent{Type: reins.EventTypeStart}}
	decide := func(t *testing.T, script reins.ScriptFunc) (reins.Decision, error) {
		t.Helper()
		ctx, cancel := context.WithTimeout(context.Background(), 500*time.Millisecond)
		defer cancel()
		began := time.Now()
		decision, err := reins.Script(script).Decide(ctx, start)
		if elapsed := time.Since(began); elapsed > 2*time.Second {
			t.Fatalf("Decide took %v", elapsed)
		}
		return decision, err
	}
	internal := func(t *testing.T, err error, contains string) {
		t.Helper()
		var failure *reins.Error
		if !errors.As(err, &failure) || failure.Code != reins.CodeInternal || !strings.Contains(failure.Message, contains) {
			t.Fatalf("got %v, want internal containing %q", err, contains)
		}
	}

	t.Run("panics", func(t *testing.T) {
		_, err := decide(t, func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			panic("a script bug")
		})
		internal(t, err, "the script panicked: a script bug")
	})
	t.Run("panics after its action", func(t *testing.T) {
		decision, err := decide(t, func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			defer func() { _ = recover() }()
			if _, err := ctx.Model("coder", nil); err != nil {
				return reins.Outcome{}, err
			}
			panic("unreachable on the first run")
		})
		if err != nil || decision.Action.Type != reins.ActionModel {
			t.Fatalf("a script that recovers around its suspension: %v %v", decision, err)
		}
	})
	t.Run("returns no outcome", func(t *testing.T) {
		_, err := decide(t, func(ctx *reins.ScriptContext) (reins.Outcome, error) { return reins.Outcome{}, nil })
		internal(t, err, "the script returned no outcome")
	})
	t.Run("an output that is not JSON", func(t *testing.T) {
		// Success reports it like any failed script call: the run fails with blocked.
		decision, err := decide(t, func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			return ctx.Success(json.RawMessage(`{"open":`))
		})
		if err != nil || decision.Action.Type != reins.ActionFail || decision.Action.Error.Code != reins.CodeBlocked ||
			!strings.Contains(decision.Action.Error.Message, "the output cannot be encoded") {
			t.Fatalf("%+v %v", decision.Action, err)
		}
	})
	t.Run("event data that is not JSON", func(t *testing.T) {
		_, err := decide(t, func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			ctx.Emit("x_bad", json.RawMessage(`nope`))
			return ctx.Success(nil)
		})
		internal(t, err, "the data of the custom event x_bad cannot be encoded")
	})
	// What a script cannot describe fails the decide call with bad_arguments: the script never
	// sees an error it could handle, and its code after the call does not run.
	badArguments := func(t *testing.T, contains string, script reins.ScriptFunc) {
		t.Helper()
		_, err := decide(t, script)
		internal(t, err, contains)
		if reason := reins.ScriptErrorReason(err); reason != reins.ScriptBadArguments {
			t.Fatalf("the reason is %q, want bad_arguments: %v", reason, err)
		}
	}
	t.Run("arguments that are not JSON", func(t *testing.T) {
		badArguments(t, "the arguments of a tool call cannot be encoded", func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			_, err := ctx.Tool("read", json.RawMessage(`[1,`))
			return ctx.Success(map[string]any{"error": err})
		})
	})
	t.Run("arguments that cannot be encoded", func(t *testing.T) {
		badArguments(t, "the arguments of a model call cannot be encoded", func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			_, err := ctx.Model("coder", map[string]any{"f": func() {}})
			return ctx.Success(map[string]any{"error": err})
		})
	})
	t.Run("an input schema that is not a schema", func(t *testing.T) {
		for _, schema := range []any{"a string", 7, []any{}, nil, json.RawMessage(`{"open":`)} {
			badArguments(t, "the schema of an input", func(ctx *reins.ScriptContext) (reins.Outcome, error) {
				_, err := ctx.InputWith("which?", schema)
				return ctx.Success(map[string]any{"error": err})
			})
		}
	})
	t.Run("an input schema is shown quoted, and cut after 80 characters", func(t *testing.T) {
		for want, schema := range map[string]any{
			`invalid JSON Schema "\"caf\u{e9}\"": expected a JSON object or a boolean`:                            "caf\u00e9",
			`invalid JSON Schema "\"` + strings.Repeat("x", 79) + "\"\u2026: expected a JSON object or a boolean": strings.Repeat("x", 100),
		} {
			badArguments(t, want, func(ctx *reins.ScriptContext) (reins.Outcome, error) {
				_, err := ctx.InputWith("which?", schema)
				return ctx.Success(map[string]any{"error": err})
			})
		}
	})
	t.Run("a workspace that is not a workspace ID", func(t *testing.T) {
		badArguments(t, "is not a workspace ID", func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			return ctx.SuccessIn("not a workspace", nil)
		})
		badArguments(t, "is not a workspace ID", func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			_, err := ctx.ToolIn("", "read", nil)
			return ctx.Success(map[string]any{"error": err})
		})
	})
	t.Run("ends its goroutine", func(t *testing.T) {
		_, err := decide(t, func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			runtime.Goexit()
			return ctx.Success(nil)
		})
		internal(t, err, "without asking its context")
		if reason := reins.ScriptErrorReason(err); reason != reins.ScriptAwaitedOutside {
			t.Fatalf("the reason is %q, want awaited_outside", reason)
		}
	})
	t.Run("calls its context from another goroutine", func(t *testing.T) {
		decision, err := decide(t, func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			done := make(chan struct{})
			go func() {
				defer close(done)
				_, _ = ctx.Model("coder", nil)
			}()
			<-done
			// The other goroutine asked for the model action; the script itself must stop here.
			_, err := ctx.Tool("read", nil)
			return reins.Outcome{}, err
		})
		if err != nil || decision.Action.Type != reins.ActionModel {
			t.Fatalf("%v %v", decision, err)
		}
	})
	t.Run("blocks", func(t *testing.T) {
		release := make(chan struct{})
		defer close(release)
		_, err := decide(t, func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			<-release
			return ctx.Success(nil)
		})
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("a blocked script: %v", err)
		}
	})
}
