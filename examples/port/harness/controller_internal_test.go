package harness

import (
	"encoding/json"
	"strings"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
)

func chatWith(t *testing.T, name string, args any) reins.ChatOutput {
	t.Helper()
	encoded, err := json.Marshal(args)
	if err != nil {
		t.Fatal(err)
	}
	return reins.ChatOutput{ToolCalls: []reins.ProposedCall{{ID: "toolu_1", Name: name, Args: encoded}}}
}

// TestProposalRefusesUntrustedFiles: a model's proposal is untrusted. Only files of the crate,
// each once, of bounded size, are turned into a patch; anything else becomes feedback.
func TestProposalRefusesUntrustedFiles(t *testing.T) {
	file := func(path, content string) map[string]any { return map[string]any{"path": path, "content": content} }
	accepted := chatWith(t, ProposeTool, map[string]any{"files": []any{file("rust/src/lib.rs", "pub fn render() {}\n"), file("rust/src/extra.rs", "")}})
	if files, problem := proposal(accepted, "rust/"); problem != "" || len(files) != 2 {
		t.Fatalf("a valid proposal: %v %q", files, problem)
	}
	for name, chat := range map[string]reins.ChatOutput{
		"no call":      {Text: "I would rather not."},
		"another tool": chatWith(t, "exec.run", map[string]any{"files": []any{file("rust/src/lib.rs", "x")}}),
		"no files":     chatWith(t, ProposeTool, map[string]any{"files": []any{}}),
		"not files":    chatWith(t, ProposeTool, map[string]any{"files": "rust/src/lib.rs"}),
		"go code":      chatWith(t, ProposeTool, map[string]any{"files": []any{file("go/ini/ini.go", "package ini")}}),
		"corpus":       chatWith(t, ProposeTool, map[string]any{"files": []any{file("corpus/basic.ini", "")}}),
		"escape":       chatWith(t, ProposeTool, map[string]any{"files": []any{file("rust/../go/ini/ini.go", "")}}),
		"dot dot":      chatWith(t, ProposeTool, map[string]any{"files": []any{file("rust/src/..x/lib.rs", "")}}),
		"unclean":      chatWith(t, ProposeTool, map[string]any{"files": []any{file("rust//src/lib.rs", "")}}),
		"absolute":     chatWith(t, ProposeTool, map[string]any{"files": []any{file("/rust/src/lib.rs", "")}}),
		"build output": chatWith(t, ProposeTool, map[string]any{"files": []any{file("rust/target/debug/inidump", "")}}),
		"backslash":    chatWith(t, ProposeTool, map[string]any{"files": []any{file("rust\\src\\lib.rs", "")}}),
		"twice":        chatWith(t, ProposeTool, map[string]any{"files": []any{file("rust/src/lib.rs", "a"), file("rust/src/lib.rs", "b")}}),
		"too large":    chatWith(t, ProposeTool, map[string]any{"files": []any{file("rust/src/lib.rs", strings.Repeat("x", maxProposedBytes+1))}}),
	} {
		if files, problem := proposal(chat, "rust/"); problem == "" || files != nil {
			t.Errorf("%s: accepted %v", name, files)
		}
	}
}

// TestDescribeMismatch: the feedback names the smallest mismatch with both outputs, or the
// build log when the crate does not build.
func TestDescribeMismatch(t *testing.T) {
	report := Report{Compared: 22, Matched: 20, Mismatched: []string{"controls.ini", "controls_more.ini"},
		SmallestMismatch: json.RawMessage(`{"kind":"output","case":"controls.ini","input":"bell = \"\\x07\"\n","input_encoding":"utf-8","offset":9,
			"expected":{"exit_code":0,"stdout":"bell = \"\\x07\"\n"},"actual":{"exit_code":0,"stdout":"bell = \"\\u{7}\"\n","stderr":""}}`)}
	feedback := describeMismatch(report)
	for _, want := range []string{"20 of 22", "controls.ini (byte 9 of the output differs)", `bell = "\u{7}"`, "exit status 0", "Other mismatched inputs: controls_more.ini."} {
		if !strings.Contains(feedback, want) {
			t.Errorf("the feedback lacks %q:\n%s", want, feedback)
		}
	}
	build := describeMismatch(Report{SmallestMismatch: json.RawMessage(`{"kind":"build","log":"error[E0425]: cannot find value"}`)})
	if !strings.HasPrefix(build, "The Rust crate does not build:") || !strings.Contains(build, "E0425") {
		t.Errorf("build feedback %q", build)
	}
	if describeMismatch(Report{SmallestMismatch: json.RawMessage(`[]`)}) == "" {
		t.Error("an unreadable report has no feedback")
	}
}
