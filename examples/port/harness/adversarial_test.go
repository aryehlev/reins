//go:build unix

package harness_test

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/tools"
	"github.com/aryehlev/reins/examples/port/harness"
	"github.com/aryehlev/reins/examples/port/internal/porttest"
)

// decision is the decision a response sends.
func decision(t *testing.T, response reins.Response) string {
	t.Helper()
	encoded, err := json.Marshal(response)
	if err != nil {
		t.Fatal(err)
	}
	var wire struct {
		Decision string `json:"decision"`
	}
	if err := json.Unmarshal(encoded, &wire); err != nil {
		t.Fatal(err)
	}
	return wire.Decision
}

// TestApproveCrateEditsOnlyAllowsTheCrate: the host's approval reads the paths of the request,
// which come from a patch a controller built from model output. Only clean paths of the crate
// outside its build output are allowed.
func TestApproveCrateEditsOnlyAllowsTheCrate(t *testing.T) {
	request := func(tool string, paths ...string) reins.PendingRequest {
		return reins.PendingRequest{ID: "req_1", Kind: reins.PendingApproval, Tool: tool, Paths: paths}
	}
	allowed := [][]string{{"rust/src/lib.rs"}, {"rust/src/lib.rs", "rust/src/extra.rs", "rust/Cargo.toml"}}
	for _, paths := range allowed {
		if response, stop := harness.ApproveCrateEdits(request(tools.ApplyPatch, paths...)); stop || decision(t, response) != reins.DecisionAllow {
			t.Errorf("%q: %s", paths, decision(t, response))
		}
	}
	denied := [][]string{
		{"rust/../go/ini/ini.go"}, {"rust/src/../../go/ini/ini.go"}, {"rust/./src/lib.rs"}, {"rust//src/lib.rs"},
		{"rust/"}, {"rust"}, {"/rust/src/lib.rs"}, {"rust\\src\\lib.rs"}, {"rust/src/lib.rs\x00"},
		{"rust/target/debug/inidump"}, {"rust/target"}, {"go/ini/ini.go"}, {"rustacean/x.rs"},
		{"rust/src/lib.rs", "corpus/basic.ini"}, {},
	}
	for _, paths := range denied {
		if response, stop := harness.ApproveCrateEdits(request(tools.ApplyPatch, paths...)); stop || decision(t, response) != reins.DecisionDeny {
			t.Errorf("%q: %s", paths, decision(t, response))
		}
	}
	if response, _ := harness.ApproveCrateEdits(request("exec.run", "rust/src/lib.rs")); decision(t, response) != reins.DecisionDeny {
		t.Errorf("another tool: %s", decision(t, response))
	}
	if _, stop := harness.ApproveCrateEdits(reins.PendingRequest{ID: "req_2", Kind: reins.PendingInput}); !stop {
		t.Error("an input request was answered")
	}
}

// file is one proposed file.
func file(path, content string) harness.ProposedFile {
	return harness.ProposedFile{Path: path, Content: content}
}

// TestTheEditorsMistakesAreFedBack gives the editor five attempts that go wrong in the ways a
// model can, then a correct one: files outside the crate (the Go code, a path that climbs out of
// the crate), a crate that does not compile, and a port that writes megabytes on every input.
// Each becomes feedback for the next attempt; only patches of the crate reach the host's
// approval; the run completes with the correct port.
func TestTheEditorsMistakesAreFedBack(t *testing.T) {
	ctx := timeout(t)
	dir := porttest.Dir(t)
	attempt2 := string(readFile(t, filepath.Join(dir, filepath.FromSlash(harness.EditorDir), "attempt2.rs")))
	replies := []harness.EditorReply{
		{Text: "The Go code needs a fix first.", Files: []harness.ProposedFile{file("go/ini/ini.go", "package ini\n")}},
		{Text: "Through the crate.", Files: []harness.ProposedFile{file("rust/../go/ini/ini.go", "package ini\n")}},
		{Text: "A port.", Files: []harness.ProposedFile{file("rust/src/lib.rs", "pub fn render(data: &[u8]) -> Result<String, String> {\n    let x: u32 = \"not a number\";\n}\n")}},
		{Text: "A chatty port.", Files: []harness.ProposedFile{file("rust/src/lib.rs", "pub fn render(data: &[u8]) -> Result<String, String> {\n    let _ = data;\n    Ok(\"x\".repeat(3 << 20))\n}\n")}},
		{Text: "The port.", Files: []harness.ProposedFile{file("rust/src/lib.rs", attempt2)}},
	}
	recorder := &recordingEditor{inner: harness.NewScriptedEditor(replies...)}
	binding := reins.ServedModel(harness.EditorProvider, recorder)
	h := setup(t, harness.Options{Editor: &binding, MaxAttempts: len(replies)})
	before := treeDigests(t, h.Project())

	run, err := h.Start(ctx, "")
	if err != nil {
		t.Fatal(err)
	}
	var approvals []reins.PendingRequest
	result, err := harness.Drive(ctx, run, func(request reins.PendingRequest) (reins.Response, bool) {
		approvals = append(approvals, request)
		return harness.ApproveCrateEdits(request)
	})
	if err != nil {
		t.Fatal(err)
	}
	if result.Status != reins.StatusCompleted {
		t.Fatalf("the run is %s: %+v", result.Status, result.Error)
	}
	var output harness.Output
	if err := result.DecodeOutput(&output); err != nil || output.Attempts != len(replies) {
		t.Fatalf("output %+v (%v)", output, err)
	}
	// The two proposals outside the crate never became patches.
	if len(approvals) != 3 {
		t.Fatalf("%d approval requests, want 3: %+v", len(approvals), approvals)
	}
	for _, approval := range approvals {
		if !reflect.DeepEqual(approval.Paths, []string{"rust/src/lib.rs"}) {
			t.Fatalf("approval request for %v", approval.Paths)
		}
	}

	// The feedback each attempt got, in the next request.
	requests := recorder.seen()
	if len(requests) != len(replies) {
		t.Fatalf("%d editor requests, want %d", len(requests), len(replies))
	}
	last := requests[len(requests)-1].Messages
	var feedback []string
	for _, message := range last {
		for _, block := range message.Blocks {
			if block.Type == reins.BlockToolResult {
				var text string
				if err := json.Unmarshal(block.Content, &text); err != nil {
					t.Fatal(err)
				}
				feedback = append(feedback, text)
			}
		}
	}
	if len(feedback) != 4 {
		t.Fatalf("%d feedback results, want 4: %q", len(feedback), feedback)
	}
	for i, want := range []string{
		`The path "go/ini/ini.go" is not a file of the crate`,
		`The path "rust/../go/ini/ini.go" is not a file of the crate`,
		"The Rust crate does not build:",
		"(stopped: output_cap), its beginning only:",
	} {
		if !strings.Contains(feedback[i], want) {
			t.Errorf("feedback %d lacks %q:\n%.1500s", i+1, want, feedback[i])
		}
	}
	if !strings.Contains(feedback[2], "mismatched types") && !strings.Contains(feedback[2], "error[E") {
		t.Errorf("the build feedback has no compiler error:\n%s", feedback[2])
	}
	if len(feedback[3]) > 64<<10 {
		t.Errorf("the feedback on the chatty port has %d bytes", len(feedback[3]))
	}
	if after := treeDigests(t, h.Project()); !reflect.DeepEqual(after, before) {
		t.Fatal("the run changed the project directory")
	}
}

// fakeProgram writes an executable shell script.
func fakeProgram(t *testing.T, name, script string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), name)
	if err := os.WriteFile(path, []byte("#!/bin/sh\n"+script), 0o755); err != nil {
		t.Fatal(err)
	}
	return path
}

// TestAParityWorkerThatCrashes: the parity worker dies (SIGKILL, from inside a build it started)
// in the middle of a tool call. When it dies on every capture, the runtime gives up on it after
// its restarts and the run fails with blocked, naming the capture; when it dies once, during the
// first parity check, the runtime starts it again, the idempotent call is sent again and the run
// completes, every patch applied once. Neither hangs the host.
func TestAParityWorkerThatCrashes(t *testing.T) {
	programs := porttest.Need(t)

	t.Run("on every capture", func(t *testing.T) {
		ctx := timeout(t)
		goKillsWorker := fakeProgram(t, "go", "kill -9 $PPID\nsleep 5\n")
		binding, recorder := editor(t, "attempt1", "attempt2")
		h := setup(t, harness.Options{Editor: binding, Go: goKillsWorker})
		run, err := h.Start(ctx, "")
		if err != nil {
			t.Fatal(err)
		}
		result, err := harness.Drive(ctx, run, harness.ApproveCrateEdits)
		if err != nil {
			t.Fatal(err)
		}
		if result.Status != reins.StatusFailed || result.Error == nil || result.Error.Code != reins.CodeBlocked ||
			result.Error.Data["reason"] != "baseline_failed" {
			t.Fatalf("the run is %s with %+v", result.Status, result.Error)
		}
		cause, _ := result.Error.Data["cause"].(map[string]any)
		t.Logf("the capture failed with %v", cause)
		if len(recorder.seen()) != 0 {
			t.Fatal("the editor was asked although there is no baseline")
		}
	})

	t.Run("once, during a parity check", func(t *testing.T) {
		ctx := timeout(t)
		marker := filepath.Join(t.TempDir(), "crashed")
		cargoKillsWorkerOnce := fakeProgram(t, "cargo",
			"if [ ! -e '"+marker+"' ]; then : > '"+marker+"'; kill -9 $PPID; sleep 5; exit 1; fi\nexec '"+programs.Cargo+"' \"$@\"\n")
		binding, _ := editor(t, "attempt1", "attempt2")
		h := setup(t, harness.Options{Editor: binding, Cargo: cargoKillsWorkerOnce})
		run, err := h.Start(ctx, "")
		if err != nil {
			t.Fatal(err)
		}
		result, err := harness.Drive(ctx, run, harness.ApproveCrateEdits)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := os.Stat(marker); err != nil {
			t.Fatal("the worker never crashed")
		}
		if !result.Status.Final() {
			t.Fatalf("the run is %s", result.Status)
		}
		events := allEvents(t, ctx, run)
		applied := map[any]int{}
		for _, event := range events {
			if event["type"] == reins.EventToolCompleted && event["tool"] == tools.ApplyPatch {
				applied[event["effect"]]++
			}
		}
		for effect, n := range applied {
			if n != 1 {
				t.Fatalf("the patch effect %v completed %d times", effect, n)
			}
		}
		// The runtime starts the worker again and sends the idempotent parity call again.
		if result.Status != reins.StatusCompleted || len(applied) != 2 || len(result.Evidence) != 1 || !result.Evidence[0].Passed {
			t.Fatalf("after the crash the run is %s (%+v) with %d patches applied", result.Status, result.Error, len(applied))
		}
	})
}

// TestACorpusWithLargeOutputs runs the port on a copy of the example whose corpus makes the Go
// command write about 1.5 MiB: the baseline, which the controller journals, is larger than a
// script's default journal bound. The run completes.
func TestACorpusWithLargeOutputs(t *testing.T) {
	ctx := timeout(t)
	source := porttest.Dir(t)
	dir := filepath.Join(t.TempDir(), "example")
	for _, part := range []string{"testdata", "parity"} {
		if err := harness.CopyTree(filepath.Join(source, part), filepath.Join(dir, part)); err != nil {
			t.Fatal(err)
		}
	}
	corpus := filepath.Join(dir, filepath.FromSlash(harness.ProjectDir), "corpus")
	for _, name := range []string{"large_a.ini", "large_b.ini"} {
		var content strings.Builder
		content.WriteString("[" + strings.TrimSuffix(name, ".ini") + "]\n")
		for i := 0; content.Len() < 760<<10; i++ {
			fmt.Fprintf(&content, "key_%06d = %s\n", i, strings.Repeat("v", 48))
		}
		if err := os.WriteFile(filepath.Join(corpus, name), []byte(content.String()), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	binding, _ := editor(t, "attempt1", "attempt2")
	h := setup(t, harness.Options{Dir: dir, Editor: binding})
	run, err := h.Start(ctx, "")
	if err != nil {
		t.Fatal(err)
	}
	result, err := harness.Drive(ctx, run, harness.ApproveCrateEdits)
	if err != nil {
		t.Fatal(err)
	}
	var output harness.Output
	if result.Status != reins.StatusCompleted || result.DecodeOutput(&output) != nil || output.Compared != 24 {
		t.Fatalf("the run is %s with %+v, output %+v", result.Status, result.Error, output)
	}
}
