package reins_test

// Every conversation of protocol/fixtures/journal, played to a served script, and the digests of its
// actions computed again.

import (
	"bufio"
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// The script controller against the protocol's journal fixtures (sections 6.8 and 14): every
// conversation of protocol/fixtures/journal that MANIFEST.json lists is played to a client
// serving the reference script journal-echo (section 6.8.8), one decide request at a time, and
// every reply the binding writes must equal the recorded one as a JSON value; every recorded
// error must match by code and data, with a message. The digests of args-digests.json are
// recomputed by asking for each action.

func protocolDir() string { return filepath.Join("..", "..", "protocol") }

// manifestJournal is the member journal of MANIFEST.json.
func manifestJournal(t *testing.T) map[string]map[string]any {
	t.Helper()
	data, err := os.ReadFile(filepath.Join(protocolDir(), "fixtures", "MANIFEST.json"))
	if err != nil {
		t.Fatal(err)
	}
	var manifest struct {
		Journal map[string]map[string]any `json:"journal"`
	}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	if err := decoder.Decode(&manifest); err != nil || len(manifest.Journal) == 0 {
		t.Fatalf("MANIFEST.json has no member journal: %v", err)
	}
	return manifest.Journal
}

// journalEcho is the reference script journal-echo (section 6.8.8).
func journalEcho() *reins.ScriptController {
	return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		var task struct {
			Steps []map[string]json.RawMessage `json:"steps"`
		}
		if err := ctx.DecodeTask(&task); err != nil {
			return ctx.Blocked("journal-echo cannot read its task: "+err.Error(), nil)
		}
		results := []any{}
		for _, step := range task.Steps {
			text := func(name string) string {
				var value string
				_ = json.Unmarshal(step[name], &value)
				return value
			}
			// optional is the member, or nil when the step does not have it.
			optional := func(name string) any {
				if value, present := step[name]; present {
					return value
				}
				return nil
			}
			str := func(name string) (string, bool) {
				var value string
				return value, json.Unmarshal(step[name], &value) == nil && step[name] != nil
			}
			// record adds an action's outcome to the results, or returns the error to raise.
			record := func(result map[string]any, err error) error {
				switch {
				case err == nil:
					results = append(results, result)
				case text("on_error") == "raise":
					return err
				default:
					results = append(results, map[string]any{"error": err})
				}
				return nil
			}
			var err error
			switch text("do") {
			case "model":
				value, failure := ctx.Model(text("name"), optional("args"))
				err = record(map[string]any{"value": value}, failure)
			case "tool":
				var output reins.ToolOutcome
				var failure error
				if workspace, ok := str("workspace"); ok {
					output, failure = ctx.ToolIn(workspace, text("name"), optional("args"))
				} else {
					output, failure = ctx.Tool(text("name"), optional("args"))
				}
				result := map[string]any{"value": output.Value}
				if output.Evidence != nil {
					result["evidence"] = output.Evidence
				}
				err = record(result, failure)
			case "input":
				var value json.RawMessage
				var failure error
				if schema, present := step["schema"]; present && string(schema) != "null" {
					value, failure = ctx.InputWith(text("prompt"), schema)
				} else {
					value, failure = ctx.Input(text("prompt"))
				}
				err = record(map[string]any{"value": value}, failure)
			case "checkpoint":
				var failure error
				if label, ok := str("label"); ok {
					failure = ctx.Checkpoint(label)
				} else {
					failure = ctx.Checkpoint()
				}
				err = record(map[string]any{"value": map[string]any{}}, failure)
			case "spawn":
				var children []reins.ChildSpec
				if err := json.Unmarshal(step["children"], &children); err != nil {
					return ctx.Blocked("journal-echo: a spawn step without children", nil)
				}
				if children == nil {
					children = []reins.ChildSpec{}
				}
				spawned, failure := ctx.Spawn(children...)
				err = record(map[string]any{"value": map[string]any{"children": spawned}}, failure)
			case "join":
				var runs []string
				if listed, present := step["runs"]; present && string(listed) != "null" {
					if err := json.Unmarshal(listed, &runs); err != nil {
						return ctx.Blocked("journal-echo: a join step whose runs are not strings", nil)
					}
					if runs == nil {
						runs = []string{}
					}
				}
				joined, failure := ctx.Join(runs...)
				err = record(map[string]any{"value": map[string]any{"children": joined}}, failure)
			case "mcp_call":
				rounds := reins.DefaultMCPRounds
				if value, present := step["max_rounds"]; present {
					if err := json.Unmarshal(value, &rounds); err != nil {
						return ctx.Blocked("journal-echo: max_rounds is not a number", nil)
					}
				}
				output, failure := ctx.MCPCallWithRounds(text("server"), text("tool"), optional("args"), rounds)
				result := map[string]any{"value": output.Value}
				if output.Evidence != nil {
					result["evidence"] = output.Evidence
				}
				err = record(result, failure)
			case "emit":
				if value, present := step["value"]; present {
					ctx.Emit(text("name"), value)
				} else {
					ctx.Emit(text("name"))
				}
			case "success":
				if workspace, ok := str("workspace"); ok {
					return ctx.SuccessIn(workspace, optional("output"))
				}
				return ctx.Success(optional("output"))
			case "blocked":
				return ctx.Blocked(text("reason"), optional("data"))
			case "fail":
				var failure reins.Error
				if err := json.Unmarshal(step["error"], &failure); err != nil {
					return ctx.Blocked("journal-echo: a fail step without an error", nil)
				}
				return ctx.Fail(&failure)
			default:
				return ctx.Blocked("journal-echo has no step "+text("do"), nil)
			}
			if err != nil {
				return reins.Outcome{}, err
			}
		}
		return ctx.Success(map[string]any{"results": results})
	})
}

func canonicalText(t *testing.T, data []byte, at string) string {
	t.Helper()
	canonical, err := jsonx.Canonical(data)
	if err != nil {
		t.Fatalf("%s: %v: %s", at, err, data)
	}
	return string(canonical)
}

// playJournal plays one conversation to a client serving journal-echo; the number of request
// lines checked.
func playJournal(t *testing.T, file string, limit int) int {
	data, err := os.ReadFile(filepath.Join(protocolDir(), file))
	if err != nil {
		t.Fatal(err)
	}
	script := journalEcho()
	if limit > 0 {
		script = script.WithJournalLimit(limit)
		if script.JournalLimit() != limit {
			t.Fatalf("the journal limit %d became %d", limit, script.JournalLimit())
		}
	}
	// The fake never closes its side: Close stops waiting for it at once.
	_, fake := attachWire(t, reins.Options{Controllers: map[string]reins.Controller{"journal-echo": script}, ShutdownTimeout: time.Millisecond})
	checked := 0
	scanner := bufio.NewScanner(bytes.NewReader(data))
	scanner.Buffer(make([]byte, 1<<20), 1<<26)
	from := 0
	for index := 0; scanner.Scan(); index++ {
		at := fmt.Sprintf("%s:%d", file, index+1)
		var line struct {
			Request json.RawMessage `json:"request"`
			Reply   json.RawMessage `json:"reply"`
			Error   json.RawMessage `json:"error"`
		}
		if err := json.Unmarshal(scanner.Bytes(), &line); err != nil || line.Request == nil || (line.Reply == nil) == (line.Error == nil) {
			t.Fatalf("%s: not a request with a reply or an error: %v", at, err)
		}
		var request struct {
			ID string `json:"id"`
		}
		if err := json.Unmarshal(line.Request, &request); err != nil {
			t.Fatalf("%s: %v", at, err)
		}
		fake.sendLine(string(line.Request))
		_, position := fake.await(from, 10*time.Second, replyTo(request.ID))
		from = position + 1
		sent := []byte(fake.line(position))
		var reply struct {
			Error *struct {
				Code    string          `json:"code"`
				Message string          `json:"message"`
				Data    json.RawMessage `json:"data"`
			} `json:"error"`
		}
		if err := json.Unmarshal(sent, &reply); err != nil {
			t.Fatalf("%s: %v", at, err)
		}
		switch {
		case line.Reply != nil && reply.Error == nil:
			if got, want := canonicalText(t, sent, at), canonicalText(t, line.Reply, at); got != want {
				t.Errorf("%s: the reply differs from the fixture\ngot:  %.2000s\nwant: %.2000s", at, got, want)
			}
		case line.Error != nil && reply.Error != nil:
			var expected struct {
				Code string          `json:"code"`
				Data json.RawMessage `json:"data"`
			}
			if err := json.Unmarshal(line.Error, &expected); err != nil {
				t.Fatalf("%s: %v", at, err)
			}
			if reply.Error.Code != expected.Code || reply.Error.Message == "" ||
				canonicalText(t, nonNull(reply.Error.Data), at) != canonicalText(t, nonNull(expected.Data), at) {
				t.Errorf("%s: the error %s differs from the fixture's %s", at, sent, line.Error)
			}
		case line.Reply != nil:
			t.Errorf("%s: expected a reply, failed with %s", at, sent)
		default:
			t.Errorf("%s: expected an error, decided %.2000s", at, sent)
		}
		checked++
	}
	if err := scanner.Err(); err != nil {
		t.Fatal(err)
	}
	return checked
}

func nonNull(data json.RawMessage) json.RawMessage {
	if data == nil {
		return json.RawMessage("null")
	}
	return data
}

func TestScriptControllerReplaysEveryJournalConversation(t *testing.T) {
	journal := manifestJournal(t)
	files := make([]string, 0, len(journal))
	for file := range journal {
		files = append(files, file)
	}
	sort.Strings(files)
	conversations := 0
	for _, file := range files {
		entry := journal[file]
		if entry["kind"] == "args-digests" {
			continue
		}
		if entry["script"] != "journal-echo" {
			t.Fatalf("%s: the script %v is not journal-echo", file, entry["script"])
		}
		limit := 0
		if value, ok := entry["journal_limit"].(json.Number); ok {
			parsed, err := value.Int64()
			if err != nil {
				t.Fatalf("%s: journal_limit %v", file, value)
			}
			limit = int(parsed)
		}
		pairs, _ := entry["pairs"].(json.Number)
		t.Run(filepath.Base(file), func(t *testing.T) {
			if checked := playJournal(t, file, limit); pairs.String() != fmt.Sprint(checked) {
				t.Fatalf("%d request lines, MANIFEST.json says %s", checked, pairs)
			}
		})
		conversations++
	}
	if conversations < 27 {
		t.Fatalf("only %d journal conversations", conversations)
	}
}

// TestScriptActionDigestsOfTheFixture asks for each action of args-digests.json and compares
// the args digest the pending action records.
func TestScriptActionDigestsOfTheFixture(t *testing.T) {
	data, err := os.ReadFile(filepath.Join(protocolDir(), "fixtures", "journal", "args-digests.json"))
	if err != nil {
		t.Fatal(err)
	}
	var cases []map[string]json.RawMessage
	if err := json.Unmarshal(data, &cases); err != nil || len(cases) < 19 {
		t.Fatalf("args-digests.json: %d cases, %v", len(cases), err)
	}
	for index, c := range cases {
		text := func(name string) (string, bool) {
			var value string
			return value, c[name] != nil && json.Unmarshal(c[name], &value) == nil
		}
		kind, _ := text("type")
		name, _ := text("name")
		var args any
		if value, present := c["args"]; present {
			args = value
		}
		script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			var err error
			switch kind {
			case "model":
				_, err = ctx.Model(name, args)
			case "tool":
				if workspace, ok := text("workspace"); ok {
					_, err = ctx.ToolIn(workspace, name, args)
				} else {
					_, err = ctx.Tool(name, args)
				}
			case "input":
				prompt, _ := text("prompt")
				if schema, present := c["schema"]; present {
					_, err = ctx.InputWith(prompt, schema)
				} else {
					_, err = ctx.Input(prompt)
				}
			case "checkpoint":
				if label, ok := text("label"); ok {
					err = ctx.Checkpoint(label)
				} else {
					err = ctx.Checkpoint()
				}
			case "spawn":
				var children []reins.ChildSpec
				if err := json.Unmarshal(c["children"], &children); err != nil {
					t.Fatalf("case %d: %v", index, err)
				}
				_, err = ctx.Spawn(children...)
			case "join":
				var runs []string
				if listed, present := c["runs"]; present {
					if err := json.Unmarshal(listed, &runs); err != nil {
						t.Fatalf("case %d: %v", index, err)
					}
				}
				_, err = ctx.Join(runs...)
			default:
				t.Fatalf("case %d: the action type %s", index, kind)
			}
			if err != nil {
				return reins.Outcome{}, err
			}
			return ctx.Success(nil)
		})
		decision, err := script.DecideNow(reins.DecideCall{ID: "run/0", Run: "run", Input: json.RawMessage(`{}`),
			State: json.RawMessage(`{}`), Event: reins.ControllerEvent{Type: reins.EventTypeStart}})
		if err != nil {
			t.Fatalf("case %d: %v", index, err)
		}
		var want string
		_ = json.Unmarshal(c["digest"], &want)
		pending, _ := decision.State.(map[string]any)["pending"].(map[string]any)
		if pending["args"] != want || pending["type"] != kind {
			t.Errorf("case %d (%s): pending %v, want the digest %s", index, c["args"], pending, want)
		}
	}
}
