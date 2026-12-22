package reins_test

// Journals shared with Rust: a small Rust program and a Go script take the same decisions from journals
// that either of them wrote. Skipped without cargo.

import (
	"bufio"
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// decodeAny decodes JSON with numbers kept as json.Number, the way serde_json keeps them.
func decodeAny(data json.RawMessage) any {
	value, err := jsonx.Decode(data)
	if err != nil {
		return nil
	}
	return value
}

func field(value any, key string) any {
	object, _ := value.(map[string]any)
	return object[key]
}

// asI64 is serde_json's as_i64.
func asI64(value any) (int64, bool) {
	number, ok := value.(json.Number)
	if !ok {
		return 0, false
	}
	n, err := number.Int64()
	return n, err == nil
}

// repairScript is core/tests/script.rs's repair_script, line for line.
func repairScript() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		input := decodeAny(ctx.Task())
		task := field(input, "task")
		maxAttempts, ok := asI64(field(input, "max_attempts"))
		if !ok {
			maxAttempts = 1
		}
		args := map[string]any{"task": task}
		attempt := int64(1)
		for {
			proposal, err := ctx.Model("coder", args)
			if err != nil {
				return ctx.Blocked("model action failed", map[string]any{"cause": err})
			}
			patch := field(decodeAny(proposal), "patch")
			report, err := ctx.Tool("check_patch", map[string]any{"patch": patch})
			if err != nil {
				return ctx.Blocked("tool action failed", map[string]any{"cause": err})
			}
			value := decodeAny(report.Value)
			if field(value, "passed") == true {
				return ctx.Success(map[string]any{"patch": patch, "attempts": attempt})
			}
			failure := field(value, "failure")
			if attempt < maxAttempts {
				attempt++
				args = map[string]any{"task": task, "feedback": failure}
				continue
			}
			return ctx.Blocked(fmt.Sprintf("check_patch still fails after %d attempts", attempt),
				map[string]any{"failure": failure})
		}
	})
}

// probeScript is the probe script of testdata/scriptjournal/src/main.rs, line for line.
func probeScript() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		n, ok := asI64(field(decodeAny(ctx.Task()), "n"))
		if !ok {
			n = 1
		}
		ctx.Emit("x_begin", map[string]any{"n": n})
		notes := []any{}
		for i := int64(0); i < n; i++ {
			ctx.Emit("x_step", i)
			out, err := ctx.Model("coder", map[string]any{"i": i, "ratio": 0.5, "text": "é\u2028<&>\U0001F600"})
			if err != nil {
				return reins.Outcome{}, err
			}
			notes = append(notes, field(decodeAny(out), "note"))
		}
		ctx.Emit("x_models_done")
		read, err := ctx.Tool("workspace.read", nil)
		if err != nil {
			return reins.Outcome{}, err
		}
		var other any
		if output, err := ctx.ToolIn("ws_2", "workspace.read", map[string]any{"path": "a.txt"}); err != nil {
			other = map[string]any{"code": reins.CodeOf(err)}
		} else {
			other = decodeAny(output.Value)
		}
		if err := ctx.Checkpoint("half"); err != nil {
			return reins.Outcome{}, err
		}
		if err := ctx.Checkpoint(); err != nil {
			return reins.Outcome{}, err
		}
		answerValue, err := ctx.Input("which ending?")
		if err != nil {
			return reins.Outcome{}, err
		}
		answer := decodeAny(answerValue)
		switch answer {
		case "blocked":
			return ctx.Blocked("asked to stop", "a detail that is not an object")
		case "workspace":
			return ctx.SuccessIn("ws_2", map[string]any{"notes": notes})
		case "fail":
			var failure reins.Error
			if err := json.Unmarshal([]byte(`{"code":"x_probe","message":"asked to fail","retryable":false,"data":{}}`), &failure); err != nil {
				return reins.Outcome{}, err
			}
			return ctx.Fail(&failure)
		case "tool error":
			if _, err := ctx.Tool("missing", map[string]any{}); err != nil {
				return reins.Outcome{}, err
			}
		}
		return ctx.Success(map[string]any{
			"notes":    notes,
			"read":     decodeAny(read.Value),
			"evidence": read.Evidence,
			"other":    other,
			"answer":   answer,
		})
	})
}

var scripts = map[string]func() *reins.ScriptController{"repair": repairScript, "probe": probeScript}

// decideRequest is a decide request as the runtime sends it.
type decideRequest struct {
	V     int             `json:"v"`
	Op    string          `json:"op"`
	ID    string          `json:"id"`
	Run   string          `json:"run"`
	Input json.RawMessage `json:"input"`
	State json.RawMessage `json:"state"`
	Event json.RawMessage `json:"event"`
}

func (r decideRequest) call(t testing.TB) reins.DecideCall {
	t.Helper()
	var event reins.ControllerEvent
	if err := json.Unmarshal(r.Event, &event); err != nil {
		t.Fatalf("event %s: %v", r.Event, err)
	}
	return reins.DecideCall{ID: r.ID, Run: r.Run, Input: r.Input, State: r.State, Event: event}
}

// decided is a decision or an error, in wire form, from either language.
type decided struct {
	Reply *struct {
		State  json.RawMessage `json:"state"`
		Action json.RawMessage `json:"action"`
		Emit   json.RawMessage `json:"emit"`
	} `json:"reply"`
	Error *reins.Error `json:"error"`
}

func (d decided) String() string {
	data, _ := json.Marshal(d)
	return string(data)
}

// goDecide runs the Go script and returns the outcome in the helper's form.
func goDecide(t testing.TB, script string, request decideRequest) decided {
	t.Helper()
	decision, err := scripts[script]().DecideNow(request.call(t))
	var out decided
	if err != nil {
		var failure *reins.Error
		if !asReinsError(err, &failure) {
			t.Fatalf("a script error that is not an *Error: %v", err)
		}
		out.Error = failure
		return out
	}
	reply := map[string]any{"v": 1, "id": request.ID, "state": decision.State, "action": decision.Action}
	if len(decision.Emit) > 0 {
		reply["emit"] = decision.Emit
	}
	line, err := json.Marshal(map[string]any{"reply": reply})
	if err != nil {
		t.Fatal(err)
	}
	if err := validateOutbound(mustMarshal(t, reply)); err != nil {
		t.Fatalf("the Go decision does not validate: %v\n%s", err, line)
	}
	if err := json.Unmarshal(line, &out); err != nil {
		t.Fatal(err)
	}
	return out
}

func asReinsError(err error, target **reins.Error) bool {
	failure, ok := err.(*reins.Error)
	if ok {
		*target = failure
	}
	return ok
}

func mustMarshal(t testing.TB, value any) []byte {
	t.Helper()
	data, err := json.Marshal(value)
	if err != nil {
		t.Fatal(err)
	}
	return data
}

func sameJSON(a, b json.RawMessage) bool {
	if len(a) == 0 {
		a = json.RawMessage("null")
	}
	if len(b) == 0 {
		b = json.RawMessage("null")
	}
	return jsonx.EqualJSON(a, b)
}

// sameDecision reports whether two decisions are the same: the same reply, or errors with the
// same code and data (data.reason and its members, section 6.8.7), each with a message.
// Messages are for people and differ between languages.
func sameDecision(a, b decided) bool {
	if (a.Error == nil) != (b.Error == nil) || (a.Reply == nil) != (b.Reply == nil) {
		return false
	}
	if a.Error != nil {
		return a.Error.Code == b.Error.Code && a.Error.Message != "" && b.Error.Message != "" &&
			sameJSON(mustJSONData(a.Error.Data), mustJSONData(b.Error.Data))
	}
	return sameJSON(a.Reply.State, b.Reply.State) && sameJSON(a.Reply.Action, b.Reply.Action) &&
		sameJSON(a.Reply.Emit, b.Reply.Emit)
}

func mustJSONData(data map[string]any) json.RawMessage {
	if data == nil {
		return nil
	}
	encoded, _ := json.Marshal(data)
	return encoded
}

// rustHelper is the Rust script runner of testdata/scriptjournal.
type rustHelper struct {
	cmd    *exec.Cmd
	stdin  *bufio.Writer
	stdout *bufio.Scanner
}

// startRustHelper builds testdata/scriptjournal against the workspace's reins-core (in
// target/reins-go-journal-check, outside the source tree) and starts it.
func startRustHelper(t *testing.T) *rustHelper {
	t.Helper()
	cargo, err := exec.LookPath("cargo")
	if err != nil {
		t.Skip("cargo is not available: the cross-language journal test needs it to build the Rust script runner")
	}
	root, err := filepath.Abs(filepath.Join("..", ".."))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Join(root, "core", "Cargo.toml")); err != nil {
		t.Skip("the Rust workspace is not at ../..: " + err.Error())
	}
	source, err := filepath.Abs(filepath.Join("testdata", "scriptjournal", "src", "main.rs"))
	if err != nil {
		t.Fatal(err)
	}
	dir := filepath.Join(root, "target", "reins-go-journal-check")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	manifest := fmt.Sprintf(`[package]
name = "reins-go-journal-check"
version = "0.0.0"
edition = "2021"
publish = false

[workspace]

[[bin]]
name = "reins-go-journal-check"
path = %q

[dependencies]
reins-core = { path = %q }
reins-protocol = { path = %q }
serde_json = "1"
`, source, filepath.Join(root, "core"), filepath.Join(root, "protocol"))
	writeIfChanged(t, filepath.Join(dir, "Cargo.toml"), []byte(manifest))
	lock, err := os.ReadFile(filepath.Join(root, "Cargo.lock"))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Join(dir, "Cargo.lock")); err != nil {
		writeIfChanged(t, filepath.Join(dir, "Cargo.lock"), lock)
	}
	build := exec.Command(cargo, "build", "--quiet", "--offline", "--manifest-path", filepath.Join(dir, "Cargo.toml"))
	build.Env = append(os.Environ(), "CARGO_TARGET_DIR="+filepath.Join(root, "target"))
	if output, err := build.CombinedOutput(); err != nil {
		t.Fatalf("building the Rust script runner failed: %v\n%s", err, output)
	}
	helper := exec.Command(filepath.Join(root, "target", "debug", "reins-go-journal-check"))
	stdin, err := helper.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	stdout, err := helper.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	helper.Stderr = testWriter{t}
	if err := helper.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_ = stdin.Close()
		_ = helper.Wait()
	})
	scanner := bufio.NewScanner(stdout)
	scanner.Buffer(make([]byte, 0, 1<<20), 64<<20)
	return &rustHelper{cmd: helper, stdin: bufio.NewWriter(stdin), stdout: scanner}
}

func writeIfChanged(t *testing.T, path string, content []byte) {
	t.Helper()
	if existing, err := os.ReadFile(path); err == nil && bytes.Equal(existing, content) {
		return
	}
	if err := os.WriteFile(path, content, 0o644); err != nil {
		t.Fatal(err)
	}
}

func (h *rustHelper) decide(t testing.TB, script string, request decideRequest) decided {
	t.Helper()
	line := mustMarshal(t, map[string]any{"script": script, "request": request})
	if _, err := h.stdin.Write(append(line, '\n')); err != nil {
		t.Fatal(err)
	}
	if err := h.stdin.Flush(); err != nil {
		t.Fatal(err)
	}
	if !h.stdout.Scan() {
		t.Fatalf("the Rust script runner stopped: %v", h.stdout.Err())
	}
	var out decided
	if err := json.Unmarshal(h.stdout.Bytes(), &out); err != nil {
		t.Fatalf("%v: %s", err, h.stdout.Bytes())
	}
	return out
}

// responder answers an action with the event of its outcome.
type responder func(step int, action map[string]any) string

// journalScenario drives a script through decide requests. At every step Rust and Go decide on
// the same request and must agree exactly; the next state is taken from Rust on even steps and
// from Go on odd ones, so each language continues the other's journal.
func journalScenario(t *testing.T, rust *rustHelper, script, input string, respond responder) []decided {
	t.Helper()
	state := json.RawMessage(`{}`)
	event := `{"type":"start"}`
	var decisions []decided
	for step := 0; step < 40; step++ {
		request := decideRequest{
			V: 1, Op: "decide", ID: fmt.Sprintf("run/%d", step), Run: "run",
			Input: json.RawMessage(input), State: state, Event: json.RawMessage(event),
		}
		fromRust := rust.decide(t, script, request)
		fromGo := goDecide(t, script, request)
		if !sameDecision(fromRust, fromGo) {
			t.Fatalf("%s step %d: the languages disagree\nRust: %s\nGo:   %s", script, step, fromRust, fromGo)
		}
		decisions = append(decisions, fromRust)
		if fromRust.Error != nil {
			return decisions
		}
		var action map[string]any
		if err := json.Unmarshal(fromRust.Reply.Action, &action); err != nil {
			t.Fatal(err)
		}
		if action["type"] == "finish" || action["type"] == "fail" {
			return decisions
		}
		if step%2 == 0 {
			state = fromRust.Reply.State
		} else {
			state = fromGo.Reply.State
		}
		event = respond(step, action)
	}
	t.Fatalf("%s did not end", script)
	return nil
}

const shoutFailure = "test_empty_input: expected '' but got '!'"

// repairResponder answers like the repair exchange: the first patch fails its check, the
// second passes.
func repairResponder(models []string) responder {
	attempt := 0
	return func(step int, action map[string]any) string {
		switch action["type"] {
		case "model":
			patch := models[attempt%len(models)]
			attempt++
			return fmt.Sprintf(`{"type":"model","name":"coder","value":{"patch":%q}}`, patch)
		default:
			args, _ := action["args"].(map[string]any)
			if args["patch"] == "second" {
				return `{"type":"tool","name":"check_patch","value":{"passed":true},"evidence":[{"name":"check_patch","passed":true,"summary":"2 of 2 passed","call":"call_4","effect":"run/3","tool":"check_patch","workspace":"ws_1","revision":"rev_1"}]}`
			}
			return fmt.Sprintf(`{"type":"tool","name":"check_patch","value":{"passed":false,"failure":%q},"evidence":[{"name":"check_patch","passed":false,"call":"call_2","effect":"run/1","tool":"check_patch","data":null}]}`, shoutFailure)
		}
	}
}

// probeResponder answers every action of the probe script; the input request gets answer.
func probeResponder(answer string) responder {
	return func(step int, action map[string]any) string {
		switch action["type"] {
		case "model":
			args, _ := action["args"].(map[string]any)
			return fmt.Sprintf(`{"type":"model","name":"coder","value":{"note":"note %v","float":1.50,"big":12345678901234567890,"tiny":-0,"exp":1E-7,"text":"\u0001\u007fé\u2028\"\\"}}`, args["i"])
		case "tool":
			if action["name"] == "missing" {
				return `{"type":"tool","name":"missing","error":{"code":"x_missing","message":"there is no such tool","data":{"tool":"missing"}}}`
			}
			if action["workspace"] == "ws_2" {
				return `{"type":"tool","name":"workspace.read","error":{"code":"not_found","message":"no a.txt","retryable":false,"data":{}}}`
			}
			return `{"type":"tool","name":"workspace.read","value":{"text":"hello"},"evidence":[{"name":"read","passed":true,"call":"c1","effect":"run/3","tool":"workspace.read","data":null}]}`
		case "checkpoint":
			return `{"type":"checkpoint","value":{}}`
		case "input":
			return fmt.Sprintf(`{"type":"input","value":%q}`, answer)
		}
		panic(fmt.Sprintf("an unexpected action %v", action))
	}
}

// TestScriptJournalsAreSharedWithRust checks that the Go script controller writes and reads
// the journal of reins_core::script exactly: in every scenario the Rust and the Go controller
// decide each request identically (state, action and custom events, or the same error), each
// continuing from the other's state.
func TestScriptJournalsAreSharedWithRust(t *testing.T) {
	rust := startRustHelper(t)

	repairInput := `{"task":"Return an empty string if the input is empty.","max_attempts":2}`
	decisions := journalScenario(t, rust, "repair", repairInput, repairResponder([]string{"first", "second"}))
	last := decisions[len(decisions)-1]
	if last.Reply == nil || !strings.Contains(string(last.Reply.Action), `"finish"`) || len(decisions) != 5 {
		t.Fatalf("repair: %v", decisions)
	}
	decisions = journalScenario(t, rust, "repair", `{"task":"t","max_attempts":1}`, repairResponder([]string{"first"}))
	if last := decisions[len(decisions)-1]; !strings.Contains(string(last.Reply.Action), "still fails after 1 attempts") {
		t.Fatalf("repair-blocked: %v", last)
	}
	decisions = journalScenario(t, rust, "repair", `{"task":"t","max_attempts":2.0}`, func(int, map[string]any) string {
		return `{"type":"model","name":"coder","error":{"code":"model_failed","message":"overloaded","retryable":true}}`
	})
	if last := decisions[len(decisions)-1]; !strings.Contains(string(last.Reply.Action), "model action failed") {
		t.Fatalf("repair with a failing model: %v", last)
	}

	for _, answer := range []string{"done", "blocked", "workspace", "fail", "tool error"} {
		decisions := journalScenario(t, rust, "probe", `{"n":2}`, probeResponder(answer))
		if last := decisions[len(decisions)-1]; last.Reply == nil {
			t.Fatalf("probe %s: %v", answer, last)
		}
	}
	journalScenario(t, rust, "probe", `{"n":0}`, probeResponder("done"))
	journalScenario(t, rust, "probe", `null`, probeResponder("done"))

	// What each language rejects, with the same reason.
	digest := func(args map[string]any) string { return jsonx.Digest([]byte(jsonx.CanonicalValue(args))) }
	firstModel := digest(map[string]any{"i": 0, "ratio": 0.5, "text": "é\u2028<&>\U0001F600"})
	request := func(input, state, event string) decideRequest {
		return decideRequest{V: 1, Op: "decide", ID: "run/9", Run: "run", Input: json.RawMessage(input),
			State: json.RawMessage(state), Event: json.RawMessage(event)}
	}
	probe := func(state, event string) decideRequest { return request(`{"n":1}`, state, event) }
	pending := `{"type":"model","name":"coder","args":"` + firstModel + `"}`
	otherPending := `{"type":"model","name":"coder","args":"sha256:0000"}`
	modelEvent := `{"type":"model","name":"coder","value":{"note":"x"}}`
	repairModel := digest(map[string]any{"task": "t"})
	repairTool := digest(map[string]any{"patch": "p"})
	type rejected struct {
		script  string
		request decideRequest
	}
	cases := map[string]rejected{
		"no journal":            {"probe", probe(`{"journal":{"not":"an array"}}`, `{"type":"start"}`)},
		"null journal":          {"probe", probe(`{"journal":null}`, `{"type":"start"}`)},
		"start twice":           {"probe", probe(`{"journal":[],"pending":`+pending+`}`, `{"type":"start"}`)},
		"no pending":            {"probe", probe(`{"journal":[]}`, modelEvent)},
		"wrong outcome":         {"probe", probe(`{"journal":[],"pending":`+pending+`}`, `{"type":"checkpoint","value":{}}`)},
		"pending not an object": {"probe", probe(`{"journal":[],"pending":7}`, modelEvent)},
		"other arguments":       {"probe", probe(`{"journal":[],"pending":`+otherPending+`}`, modelEvent)},
		"other name":            {"probe", probe(`{"journal":[{"type":"model","name":"writer","args":"`+firstModel+`","value":1}]}`, `{"type":"start"}`)},
		"entry not an object":   {"probe", probe(`{"journal":[5]}`, `{"type":"start"}`)},
		"error outcome": {"probe", probe(`{"journal":[],"pending":`+pending+`}`,
			`{"type":"model","name":"coder","error":{"code":"x_fine","message":"m","data":{"big":12345678901234567890}}}`)},
		"unreadable error": {"probe", probe(`{"journal":[{"type":"model","name":"coder","args":"`+firstModel+`","error":{"code":"bogus","message":"m"}}]}`,
			`{"type":"start"}`)},
		"ended early": {"repair", request(`{"task":"t"}`, `{"journal":[`+
			`{"type":"model","name":"coder","args":"`+repairModel+`","value":{"patch":"p"}},`+
			`{"type":"tool","name":"check_patch","args":"`+repairTool+`","value":{"passed":true}},`+
			`{"type":"tool","name":"check_patch","args":"`+repairTool+`","value":{"passed":true}}]}`, `{"type":"start"}`)},
	}
	for name, rejected := range cases {
		fromRust := rust.decide(t, rejected.script, rejected.request)
		fromGo := goDecide(t, rejected.script, rejected.request)
		if !sameDecision(fromRust, fromGo) {
			t.Errorf("%s: the languages disagree\nRust: %s\nGo:   %s", name, fromRust, fromGo)
		}
	}

	// With several stray state members, each language names the same one (the first in code
	// point order), whatever order Go's map iteration takes.
	stray := probe(`{"journal":[],"zeta":1,"é":2,"alpha":3,"mu":4,"Zed":5}`, `{"type":"start"}`)
	strayFromRust := rust.decide(t, "probe", stray)
	for i := 0; i < 32; i++ {
		fromGo := goDecide(t, "probe", stray)
		if !sameDecision(strayFromRust, fromGo) || strayFromRust.Error == nil || fromGo.Error.Message != strayFromRust.Error.Message {
			t.Fatalf("several stray members: the languages disagree\nRust: %s\nGo:   %s", strayFromRust, fromGo)
		}
	}

	// The journal bound is measured identically (the RFC 8785 length): a model output that puts
	// the state just over 1 MiB fails both with the same data.size, and one just under passes
	// both.
	first := rust.decide(t, "probe", probe(`{}`, `{"type":"start"}`))
	for _, size := range []int{1<<20 - 520, 1<<20 - 260, 1 << 20} {
		text := strings.Repeat("é\u2028\"x", size/8)
		request := probe(string(first.Reply.State), fmt.Sprintf(`{"type":"model","name":"coder","value":{"note":%s,"n":[1.0,1e21,1.5e-7,100000000000000000000]}}`, mustMarshal(t, text)))
		fromRust := rust.decide(t, "probe", request)
		fromGo := goDecide(t, "probe", request)
		if !sameDecision(fromRust, fromGo) {
			t.Errorf("journal bound at %d: the languages disagree\nRust: %.300s\nGo:   %.300s", size, fromRust, fromGo)
		}
	}
}

// TestScriptRepairMatchesTheRecordedExchange replays the events of
// protocol/fixtures/exchanges/repair*.jsonl (recorded with the hand-written repair controller)
// through the Go repair script: it proposes the same actions in the same order.
func TestScriptRepairMatchesTheRecordedExchange(t *testing.T) {
	for _, name := range []string{"repair", "repair-blocked", "repair-denied"} {
		path := filepath.Join("..", "..", "protocol", "fixtures", "exchanges", name+".jsonl")
		data, err := os.ReadFile(path)
		if err != nil {
			t.Skipf("the exchanges are not at %s: %v", path, err)
		}
		script := repairScript()
		state := json.RawMessage(`{}`)
		var request decideRequest
		lines := strings.Split(strings.TrimSpace(string(data)), "\n")
		for index, line := range lines {
			if index%2 == 0 {
				if err := json.Unmarshal([]byte(line), &request); err != nil {
					t.Fatal(err)
				}
				request.State = state
				continue
			}
			var recorded struct {
				Action json.RawMessage `json:"action"`
				Emit   json.RawMessage `json:"emit"`
			}
			if err := json.Unmarshal([]byte(line), &recorded); err != nil {
				t.Fatal(err)
			}
			decision, err := script.DecideNow(request.call(t))
			if err != nil {
				t.Fatalf("%s line %d: %v", name, index, err)
			}
			if action := mustMarshal(t, decision.Action); !jsonx.EqualJSON(action, recorded.Action) {
				t.Fatalf("%s line %d: the script proposes %s, the recording %s", name, index, action, recorded.Action)
			}
			if len(decision.Emit) != 0 || len(recorded.Emit) != 0 {
				t.Fatalf("%s line %d: emit", name, index)
			}
			state = mustMarshal(t, decision.State)
		}
	}
}
