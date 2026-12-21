package harness_test

import (
	"context"
	"encoding/json"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/tools"
	"github.com/aryehlev/reins/examples/port/harness"
	"github.com/aryehlev/reins/examples/port/internal/porttest"
)

// setup composes a harness on the repository's runtime, with its own state directory and the
// runtime's diagnostics kept for a failure report.
func setup(t *testing.T, opts harness.Options) *harness.Harness {
	t.Helper()
	programs := porttest.Need(t)
	if opts.Dir == "" {
		opts.Dir = porttest.Dir(t)
	}
	opts.Runtime = porttest.Runtime(t)
	for _, program := range []struct {
		given *string
		found string
	}{
		{&opts.Python, programs.Python}, {&opts.Go, programs.Go}, {&opts.Cargo, programs.Cargo},
	} {
		if *program.given == "" {
			*program.given = program.found
		}
	}
	if opts.StateDir == "" {
		opts.StateDir = t.TempDir()
	}
	log := &porttest.Log{}
	log.Attach(t, "runtime diagnostics")
	opts.Stderr = log
	opts.RuntimeArgs = []string{"--log"}
	h, err := harness.New(opts)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := h.Close(); err != nil {
			t.Errorf("closing the harness: %v", err)
		}
	})
	return h
}

// recordingEditor keeps the chat requests the editor answered.
type recordingEditor struct {
	inner    reins.Model
	mu       sync.Mutex
	requests []reins.ChatRequest
}

func (r *recordingEditor) Call(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
	if request, err := call.Chat(); err == nil {
		r.mu.Lock()
		r.requests = append(r.requests, request)
		r.mu.Unlock()
	}
	return r.inner.Call(ctx, call, delta)
}

func (r *recordingEditor) seen() []reins.ChatRequest {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]reins.ChatRequest(nil), r.requests...)
}

// editor serves the scripted editor with these replies of testdata/editor, recording requests.
func editor(t *testing.T, names ...string) (*reins.ModelBinding, *recordingEditor) {
	t.Helper()
	replies, err := harness.LoadEditorReplies(filepath.Join(porttest.Dir(t), filepath.FromSlash(harness.EditorDir)), names...)
	if err != nil {
		t.Fatal(err)
	}
	recorder := &recordingEditor{inner: harness.NewScriptedEditor(replies...)}
	binding := reins.ServedModel(harness.EditorProvider, recorder)
	return &binding, recorder
}

// allEvents reads every durable event of the run.
func allEvents(t *testing.T, ctx context.Context, run *reins.Run) []map[string]any {
	t.Helper()
	var all []map[string]any
	after := int64(0)
	for {
		page, err := run.Client.EventsPage(ctx, run.ID, after)
		if err != nil {
			t.Fatal(err)
		}
		for _, event := range page.Events {
			var decoded map[string]any
			if err := json.Unmarshal(event.Raw, &decoded); err != nil {
				t.Fatal(err)
			}
			all = append(all, decoded)
		}
		if len(page.Events) == 0 || page.Next <= after {
			return all
		}
		after = page.Next
	}
}

func customEvents(events []map[string]any, name string) []map[string]any {
	var found []map[string]any
	for _, event := range events {
		if event["type"] == reins.EventCustom && event["name"] == name {
			data, _ := event["data"].(map[string]any)
			found = append(found, data)
		}
	}
	return found
}

// treeDigests are the digests of the regular files under root, build output left out.
func treeDigests(t *testing.T, root string) map[string]string {
	t.Helper()
	digests := map[string]string{}
	err := filepath.WalkDir(root, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if entry.IsDir() && entry.Name() == "target" {
			return filepath.SkipDir
		}
		if !entry.Type().IsRegular() {
			return nil
		}
		content, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		relative, err := filepath.Rel(root, path)
		if err != nil {
			return err
		}
		digests[filepath.ToSlash(relative)] = harness.Digest(content)
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	return digests
}

func readFile(t *testing.T, path string) []byte {
	t.Helper()
	content, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return content
}

func timeout(t *testing.T) context.Context {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	t.Cleanup(cancel)
	return ctx
}

// TestPortsThePackage runs the whole migration: the baseline of the Go command, a first
// proposal that mismatches on control characters, feedback with the smallest mismatch, a second
// proposal that passes, each patch approved in code, finish in the second trial, the
// verification gate, and the delivery of the verified diff to a copy of the project.
func TestPortsThePackage(t *testing.T) {
	ctx := timeout(t)
	binding, recorder := editor(t, "attempt1", "attempt2")
	h := setup(t, harness.Options{Editor: binding})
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
		t.Fatalf("the run is %s: %v", result.Status, result.Error)
	}
	var output harness.Output
	if err := result.DecodeOutput(&output); err != nil {
		t.Fatal(err)
	}
	if output.Package != harness.Package || output.Attempts != 2 || output.Compared != 22 || !strings.HasPrefix(output.Baseline, "sha256:") {
		t.Fatalf("output %+v", output)
	}

	// Two approvals, one per proposal, each in its own trial and only for the crate's file.
	if len(approvals) != 2 {
		t.Fatalf("%d approval requests, want 2: %+v", len(approvals), approvals)
	}
	for _, approval := range approvals {
		if approval.Kind != reins.PendingApproval || approval.Tool != tools.ApplyPatch ||
			!reflect.DeepEqual(approval.Paths, []string{"rust/src/lib.rs"}) || approval.ArgsHash == "" || approval.PatchRef == "" {
			t.Fatalf("approval request %+v", approval)
		}
	}
	if approvals[0].Workspace == approvals[1].Workspace || approvals[0].WorkspaceRevision != approvals[1].WorkspaceRevision {
		t.Fatalf("the trials are not two forks of one base revision: %+v", approvals)
	}

	// The verified diff and the parity evidence, at the candidate revision of the second trial.
	if len(result.Diffs) != 1 {
		t.Fatalf("diffs %+v", result.Diffs)
	}
	diff := result.Diffs[0]
	if diff.Workspace != output.Workspace || diff.Workspace != approvals[1].Workspace || diff.BaseRevision != approvals[1].WorkspaceRevision ||
		!reflect.DeepEqual(diff.Files, []reins.FileChange{{Path: "rust/src/lib.rs", Change: "modified"}}) {
		t.Fatalf("diff %+v, output %+v", diff, output)
	}
	if len(result.Evidence) != 1 || result.Evidence[0].Name != harness.ParityTool || !result.Evidence[0].Passed ||
		result.Evidence[0].Revision != diff.Revision || result.Evidence[0].Workspace != diff.Workspace {
		t.Fatalf("evidence %+v for diff %+v", result.Evidence, diff)
	}

	// One parity.checked event per trial: the first with the two control-character cases.
	events := allEvents(t, ctx, run)
	checks := customEvents(events, harness.ParityChecked)
	if len(checks) != 2 {
		t.Fatalf("%d parity.checked events, want 2", len(checks))
	}
	if checks[0]["passed"] != false || checks[0]["matched"] != float64(20) ||
		!reflect.DeepEqual(checks[0]["mismatched"], []any{"controls.ini", "controls_more.ini"}) {
		t.Fatalf("first check %v", checks[0])
	}
	if checks[1]["passed"] != true || checks[1]["matched"] != float64(22) {
		t.Fatalf("second check %v", checks[1])
	}
	// The runtime negotiated the worker capability artifacts with the parity worker: capture_go
	// put the baseline as an artifact, and each parity check got its reference, not the baseline.
	var byRef int
	for _, event := range events {
		if event["type"] != reins.EventToolStarted || event["tool"] != harness.ParityTool {
			continue
		}
		args, _ := event["args"].(map[string]any)
		ref, _ := args["baseline_ref"].(string)
		if _, inline := args["baseline"]; inline || ref == "" {
			t.Fatalf("a parity check without the baseline's reference: %v", event)
		}
		byRef++
	}
	if byRef != 2 {
		t.Fatalf("%d parity checks started, want 2", byRef)
	}

	// The second request carries the first proposal and its feedback: the smallest mismatch.
	requests := recorder.seen()
	if len(requests) != 2 {
		t.Fatalf("%d editor requests, want 2", len(requests))
	}
	second := requests[1].Messages
	if len(second) != 3 || second[1].Role != reins.RoleAssistant || second[2].Role != reins.RoleUser || len(second[2].Blocks) != 1 {
		t.Fatalf("second request messages %+v", second)
	}
	var feedback string
	if err := json.Unmarshal(second[2].Blocks[0].Content, &feedback); err != nil {
		t.Fatal(err)
	}
	if second[2].Blocks[0].Type != reins.BlockToolResult || !strings.Contains(feedback, "smallest mismatched input is controls.ini (byte 9") ||
		!strings.Contains(feedback, `bell = "\x07"`) || !strings.Contains(feedback, "controls_more.ini") {
		t.Fatalf("feedback %q", feedback)
	}

	// The host applies the verified diff to a copy: the result is the second proposal, every
	// other file is the project's, and the project itself is unchanged.
	dest := filepath.Join(t.TempDir(), "ported")
	delivery, err := harness.Deliver(ctx, run, result, h.Project(), dest)
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(delivery.Files, []string{"rust/src/lib.rs"}) || delivery.Diff.Ref != diff.Ref {
		t.Fatalf("delivery %+v", delivery)
	}
	want := readFile(t, filepath.Join(porttest.Dir(t), filepath.FromSlash(harness.EditorDir), "attempt2.rs"))
	if got := readFile(t, filepath.Join(dest, "rust", "src", "lib.rs")); string(got) != string(want) {
		t.Fatal("the delivered rust/src/lib.rs is not the second proposal")
	}
	delivered := treeDigests(t, dest)
	expected := map[string]string{}
	for path, digest := range before {
		expected[path] = digest
	}
	expected["rust/src/lib.rs"] = harness.Digest(want)
	if !reflect.DeepEqual(delivered, expected) {
		t.Fatalf("the copy differs from the project beyond the crate's file:\n%v\n%v", delivered, expected)
	}
	if after := treeDigests(t, h.Project()); !reflect.DeepEqual(after, before) {
		t.Fatal("the run changed the project directory")
	}
	if _, err := harness.Deliver(ctx, run, result, h.Project(), dest); err == nil {
		t.Fatal("Deliver wrote over an existing directory")
	}
}

// TestBlocksWhenParityKeepsFailing gives the editor only the first proposal: after the attempts
// run out the run fails with blocked, naming the unresolved cases and the smallest mismatch.
func TestBlocksWhenParityKeepsFailing(t *testing.T) {
	ctx := timeout(t)
	binding, recorder := editor(t, "attempt1")
	h := setup(t, harness.Options{Editor: binding, MaxAttempts: 2})
	run, err := h.Start(ctx, "")
	if err != nil {
		t.Fatal(err)
	}
	approvals := 0
	result, err := harness.Drive(ctx, run, func(request reins.PendingRequest) (reins.Response, bool) {
		approvals++
		return harness.ApproveCrateEdits(request)
	})
	if err != nil {
		t.Fatal(err)
	}
	if result.Status != reins.StatusFailed || result.Error == nil || result.Error.Code != reins.CodeBlocked {
		t.Fatalf("the run is %s with %+v, want failed with blocked", result.Status, result.Error)
	}
	data := result.Error.Data
	// Error data are decoded by the binding, numbers as json.Number: compare their text.
	if data["reason"] != "parity_failed" || fmt.Sprint(data["attempts"]) != "2" ||
		!reflect.DeepEqual(data["unresolved"], []any{"controls.ini", "controls_more.ini"}) {
		t.Fatalf("error data %v", data)
	}
	smallest, _ := data["smallest_mismatch"].(map[string]any)
	if smallest["case"] != "controls.ini" || fmt.Sprint(smallest["offset"]) != "9" {
		t.Fatalf("smallest mismatch %v", smallest)
	}
	if approvals != 2 || len(recorder.seen()) != 2 {
		t.Fatalf("%d approvals and %d editor requests, want 2 and 2", approvals, len(recorder.seen()))
	}
	if len(customEvents(allEvents(t, ctx, run), harness.ParityChecked)) != 2 {
		t.Fatal("want one parity.checked event per attempt")
	}
	for _, evidence := range result.Evidence {
		if evidence.Passed {
			t.Fatalf("passing evidence in a blocked run: %+v", evidence)
		}
	}
}

// TestBlocksWhenThePatchIsDenied denies the first patch: the controller stops with blocked, and
// no parity check runs in the trial.
func TestBlocksWhenThePatchIsDenied(t *testing.T) {
	ctx := timeout(t)
	binding, recorder := editor(t, "attempt1", "attempt2")
	h := setup(t, harness.Options{Editor: binding})
	run, err := h.Start(ctx, "")
	if err != nil {
		t.Fatal(err)
	}
	result, err := harness.Drive(ctx, run, func(request reins.PendingRequest) (reins.Response, bool) {
		return reins.Deny().WithReason("not today").WithIdentity("host:test"), false
	})
	if err != nil {
		t.Fatal(err)
	}
	if result.Status != reins.StatusFailed || result.Error == nil || result.Error.Code != reins.CodeBlocked {
		t.Fatalf("the run is %s with %+v, want failed with blocked", result.Status, result.Error)
	}
	cause, _ := result.Error.Data["cause"].(map[string]any)
	if result.Error.Data["reason"] != "patch_not_approved" || cause["code"] != string(reins.CodeDenied) {
		t.Fatalf("error data %v", result.Error.Data)
	}
	events := allEvents(t, ctx, run)
	if len(customEvents(events, harness.ParityChecked)) != 0 || len(recorder.seen()) != 1 {
		t.Fatal("work went on after the denial")
	}
	for _, event := range events {
		if event["type"] == reins.EventToolStarted && event["tool"] == tools.ApplyPatch {
			t.Fatal("the denied patch started")
		}
	}
}
