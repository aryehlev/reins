// Command reins-ts-journal-go is a test helper of the TypeScript binding: it runs the Go binding's
// script controller with the scripts of bindings/go/script_journal_test.go,
// bindings/go/script_edge_test.go and bindings/go/script_children_test.go (repair, probe, echo,
// unstable, deferred, children, mcp), so that
// test/journal.test.ts can check that a journal written by TypeScript, Go or Rust is replayed
// identically by the others. It speaks the protocol of the Rust helper
// (bindings/go/testdata/scriptjournal), one JSON object per line:
//
//   - in: {"script": "repair" | "probe" | "echo" | "unstable" | "deferred" | "children" | "mcp", "request": <DecideRequest>}
//   - out: {"reply": <DecideReply>} or {"error": <ErrorObject>}
//
// The scripts are those of the Go tests, line for line. decodeAny uses encoding/json with
// UseNumber (numbers kept as their literals, as serde_json keeps them), because the Go tests'
// jsonx package is internal to the Go binding.
package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"sync/atomic"

	reins "github.com/aryehlev/reins/bindings/go"
)

// decodeAny decodes JSON with numbers kept as json.Number.
func decodeAny(data json.RawMessage) any {
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	var value any
	if err := decoder.Decode(&value); err != nil {
		return nil
	}
	return value
}

func field(value any, key string) any {
	object, _ := value.(map[string]any)
	return object[key]
}

func member(value any, key string) (any, bool) {
	object, _ := value.(map[string]any)
	found, ok := object[key]
	return found, ok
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

// repairScript is repairScript of bindings/go/script_journal_test.go.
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

// probeScript is probeScript of bindings/go/script_journal_test.go.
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
			out, err := ctx.Model("coder", map[string]any{"i": i, "ratio": 0.5, "text": "é <&>\U0001F600"})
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

// echoScript is echoScript of bindings/go/script_edge_test.go.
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

// unstableRuns is the Go counterpart of UNSTABLE_RUNS in the Rust helper: per process.
var unstableRuns atomic.Int64

// deferredScript is the deferred script of the Rust helper. Rust, Python and TypeScript create
// the actions a and b, then await b first; an action is asked for when it is awaited, so b comes
// first. A Go call blocks (it is its own await), so the Go script calls b, then a.
func deferredScript() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		second, err := ctx.Tool("b", map[string]any{"n": 2})
		if err != nil {
			return reins.Outcome{}, err
		}
		first, err := ctx.Tool("a", map[string]any{"n": 1})
		if err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(map[string]any{"a": decodeAny(first.Value), "b": decodeAny(second.Value)})
	})
}

// unstableScript is unstableScript of bindings/go/script_edge_test.go.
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

// childrenScript is the children script of bindings/go/testdata/scriptjournal/src/main.rs (and of
// bindings/go/script_children_test.go): spawn the task's children, join the first, then the rest.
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

// mcpScript is the mcp script of bindings/go/testdata/scriptjournal/src/main.rs: MCPCallWithRounds
// with the task's rounds and arguments.
func mcpScript() *reins.ScriptController {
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

var scripts = map[string]func() *reins.ScriptController{
	"repair": repairScript, "probe": probeScript, "echo": echoScript, "unstable": unstableScript,
	"deferred": deferredScript, "children": childrenScript, "mcp": mcpScript,
}

type decideRequest struct {
	ID    string          `json:"id"`
	Run   string          `json:"run"`
	Input json.RawMessage `json:"input"`
	State json.RawMessage `json:"state"`
	Event json.RawMessage `json:"event"`
}

type line struct {
	Script  string        `json:"script"`
	Request decideRequest `json:"request"`
}

func decide(input []byte) (any, error) {
	var message line
	if err := json.Unmarshal(input, &message); err != nil {
		return nil, fmt.Errorf("a line that is not a request: %w", err)
	}
	build, ok := scripts[message.Script]
	if !ok {
		return nil, fmt.Errorf("unknown script %q", message.Script)
	}
	var event reins.ControllerEvent
	if err := json.Unmarshal(message.Request.Event, &event); err != nil {
		return nil, fmt.Errorf("event %s: %w", message.Request.Event, err)
	}
	request := message.Request
	decision, err := build().DecideNow(reins.DecideCall{ID: request.ID, Run: request.Run, Input: request.Input, State: request.State, Event: event})
	if err != nil {
		failure, ok := err.(*reins.Error)
		if !ok {
			return nil, fmt.Errorf("a script error that is not an *Error: %w", err)
		}
		return map[string]any{"error": failure}, nil
	}
	reply := map[string]any{"v": 1, "id": request.ID, "state": decision.State, "action": decision.Action}
	if len(decision.Emit) > 0 {
		reply["emit"] = decision.Emit
	}
	return map[string]any{"reply": reply}, nil
}

func main() {
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 0, 1<<20), 64<<20)
	out := bufio.NewWriter(os.Stdout)
	for scanner.Scan() {
		if len(bytes.TrimSpace(scanner.Bytes())) == 0 {
			continue
		}
		result, err := decide(scanner.Bytes())
		if err != nil {
			fmt.Fprintln(os.Stderr, "reins-ts-journal-go:", err)
			os.Exit(1)
		}
		encoded, err := json.Marshal(result)
		if err != nil {
			fmt.Fprintln(os.Stderr, "reins-ts-journal-go:", err)
			os.Exit(1)
		}
		out.Write(encoded)
		out.WriteByte('\n')
		if err := out.Flush(); err != nil {
			os.Exit(1)
		}
	}
	if err := scanner.Err(); err != nil {
		fmt.Fprintln(os.Stderr, "reins-ts-journal-go:", err)
		os.Exit(1)
	}
}
