//go:build unix

package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/tools"
	"github.com/aryehlev/reins/examples/port/harness"
	"github.com/aryehlev/reins/examples/port/internal/porttest"
)

// hostProcess is set in the environment of the host processes the exit test starts: the test
// binary then runs the command instead of the tests.
const hostProcess = "PORT_HOST_PROCESS"

func TestMain(m *testing.M) {
	if os.Getenv(hostProcess) == "1" {
		ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
		code := run(ctx, os.Args[1:], os.Stdout, os.Stderr)
		stop()
		os.Exit(code)
	}
	os.Exit(m.Run())
}

// runID is the run of the exit test, the same in both variants so that their results compare.
const runID = "port-ini"

// TestResumeInAnotherProcess is the exit test of weeks 4-5: two OS processes on one SQLite
// store. Process A, a Go host with its own runtime, starts the port; the policy defers
// workspace.apply_patch; A sees the approval request and then ends, killed with its whole
// process group or closed cleanly. Process B, a new host with a new runtime on the same store
// file and state directory, resumes the run, approves (the flow asks twice, once per proposal)
// and the run completes. Then a third runtime reads the run back: each patch was applied
// exactly once (events, effect records, file content), a second resolve gets already_resolved,
// and the results of the two variants are identical.
func TestResumeInAnotherProcess(t *testing.T) {
	porttest.Need(t)
	porttest.Runtime(t)
	outcomes := map[string]outcome{}
	for _, variant := range []string{"killed", "closed"} {
		t.Run(variant, func(t *testing.T) {
			outcomes[variant] = twoProcesses(t, variant == "killed")
		})
	}
	killed, closed := outcomes["killed"], outcomes["closed"]
	if killed.result == nil || closed.result == nil {
		t.Fatal("a variant did not finish")
	}
	for _, part := range []struct {
		name string
		a, b any
	}{{"result", killed.result, closed.result}, {"events", killed.events, closed.events}, {"summary of B", killed.summary, closed.summary}} {
		if !reflect.DeepEqual(part.a, part.b) {
			a, _ := json.MarshalIndent(part.a, "", " ")
			b, _ := json.MarshalIndent(part.b, "", " ")
			t.Fatalf("the %s differs between the variants:\nkilled: %s\nclosed: %s", part.name, a, b)
		}
	}
}

// outcome is what a variant produced, with times and temporary paths taken out.
type outcome struct {
	result  any
	events  any
	summary any
}

func twoProcesses(t *testing.T, kill bool) outcome {
	dir, runtimePath := porttest.Dir(t), porttest.Runtime(t)
	base := t.TempDir()
	db, state, out := filepath.Join(base, "runs.db"), filepath.Join(base, "state"), filepath.Join(base, "ported")
	common := []string{"-dir", dir, "-runtime", runtimePath, "-store", "sqlite:" + db, "-state-dir", state, "-run", runID, "-log", "-timeout", "5m"}

	// Process A: start, stop at the first approval request, then end.
	argsA := append(append([]string(nil), common...), "-stop-at-approval")
	if kill {
		argsA = append(argsA, "-hold")
	}
	a := startHost(t, "process A", argsA)
	summaryA := a.summary(t)
	if summaryA.Status != reins.StatusAwaitingApproval || summaryA.Pending == nil || summaryA.Pending.ID != "req_1" ||
		summaryA.Pending.Tool != tools.ApplyPatch || !reflect.DeepEqual(summaryA.Pending.Paths, []string{"rust/src/lib.rs"}) {
		t.Fatalf("process A stopped at %+v", summaryA)
	}
	// The processes A started: its runtime and, while A holds, the runtime's parity worker,
	// which runs in a process group of its own that a kill of A's group does not reach.
	treeA := descendants(a.cmd.Process.Pid)
	if kill {
		requireParityWorker(t, "process A", treeA)
		if err := syscall.Kill(-a.cmd.Process.Pid, syscall.SIGKILL); err != nil {
			t.Fatal(err)
		}
		if err := a.wait(); err == nil || !strings.Contains(err.Error(), "killed") {
			t.Fatalf("process A: %v, want killed", err)
		}
	} else if err := a.wait(); err != nil {
		t.Fatalf("process A: %v", err)
	}
	// Nothing of A is left: not the host, not its runtime, not the parity worker.
	waitGroupGone(t, a.cmd.Process.Pid)
	waitProcessesGone(t, "process A", treeA)
	beforeB := effectRecords(t, db)
	if record := patchRecords(beforeB); len(record) != 1 || record[0]["started"] != nil || record[0]["result"] != nil {
		t.Fatalf("after process A the patch effect is %v, want recorded but not started", record)
	}

	// Process B: a new host and runtime resume the run, approve, finish and deliver.
	b := startHost(t, "process B", append(append([]string(nil), common...), "-resume", "-out", out))
	summaryB := b.summary(t)
	if err := b.wait(); err != nil {
		t.Fatalf("process B: %v", err)
	}
	waitGroupGone(t, b.cmd.Process.Pid)
	if summaryB.Status != reins.StatusCompleted || summaryB.Delivered == nil || !reflect.DeepEqual(summaryB.Delivered.Files, []string{"rust/src/lib.rs"}) {
		t.Fatalf("process B ended with %+v", summaryB)
	}
	attempt1 := readFile(t, filepath.Join(dir, "testdata", "editor", "attempt1.rs"))
	attempt2 := readFile(t, filepath.Join(dir, "testdata", "editor", "attempt2.rs"))
	skeleton := readFile(t, filepath.Join(dir, "testdata", "project", "rust", "src", "lib.rs"))
	if got := readFile(t, filepath.Join(out, "rust", "src", "lib.rs")); !bytes.Equal(got, attempt2) {
		t.Fatal("the delivered crate is not the second proposal")
	}

	// A third host and runtime on the same store read the run back.
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	log := &porttest.Log{}
	log.Attach(t, "inspecting runtime diagnostics")
	programs := porttest.Need(t)
	h, err := harness.New(harness.Options{
		Dir: dir, Runtime: runtimePath, Store: reins.SQLiteStore(db), StateDir: state,
		Python: programs.Python, Go: programs.Go, Cargo: programs.Cargo, Stderr: log, RuntimeArgs: []string{"--log"},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer h.Close()
	handle, err := h.Run(ctx, runID)
	if err != nil {
		t.Fatal(err)
	}
	result, err := handle.Result(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if result.Status != reins.StatusCompleted || len(result.Diffs) != 1 || len(result.Evidence) != 1 || !result.Evidence[0].Passed {
		t.Fatalf("result %+v", result)
	}
	events := readEvents(t, ctx, handle)

	// Events: one approval request and one allow per proposal, a single resume, and per patch
	// effect exactly one tool.started (after the resume, so in B) and one tool.completed.
	count := func(kind string, match func(map[string]any) bool) int {
		n := 0
		for _, event := range events {
			if event["type"] == kind && (match == nil || match(event)) {
				n++
			}
		}
		return n
	}
	resumedAt := -1
	for i, event := range events {
		if event["type"] == reins.EventRunResumed {
			resumedAt = i
		}
	}
	if count(reins.EventRunResumed, nil) != 1 || count(reins.EventEffectReconciled, nil) != 0 || count(reins.EventRunCompleted, nil) != 1 ||
		count(reins.EventApprovalRequested, nil) != 2 || count(reins.EventToolFailed, nil) != 0 ||
		count(reins.EventApprovalResolved, func(e map[string]any) bool {
			return e["decision"] == "allow" && e["identity"] == "host:port-example"
		}) != 2 {
		t.Fatalf("unexpected events:\n%s", eventTypes(events))
	}
	records := effectRecords(t, db)
	patches := patchRecords(records)
	if len(patches) != 2 {
		t.Fatalf("%d patch effects, want 2: %v", len(patches), patches)
	}
	for _, record := range patches {
		effect := record["effect"]
		var started []int
		for i, event := range events {
			if event["type"] == reins.EventToolStarted && event["effect"] == effect {
				started = append(started, i)
			}
		}
		completed := count(reins.EventToolCompleted, func(e map[string]any) bool { return e["effect"] == effect })
		if len(started) != 1 || completed != 1 || started[0] < resumedAt {
			t.Fatalf("effect %v: tool.started at %v, %d tool.completed, resumed at %d", effect, started, completed, resumedAt)
		}
		result, _ := record["result"].(map[string]any)
		if record["started"] != events[started[0]]["call"] || result["value"] == nil {
			t.Fatalf("effect record %v does not match its tool.started %v", record, events[started[0]])
		}
	}

	// File content: the base, the first trial with the first proposal, the second trial (the
	// candidate) with the second, in the state directory's per-run workspaces.
	approvals := []map[string]any{}
	for _, event := range events {
		if event["type"] == reins.EventApprovalRequested {
			approvals = append(approvals, event)
		}
	}
	trees := filepath.Join(state, "workspaces", "runs", runID, "workspaces")
	for workspace, want := range map[string][]byte{
		"ws_1":                             skeleton,
		approvals[0]["workspace"].(string): attempt1,
		approvals[1]["workspace"].(string): attempt2,
	} {
		if got := readFile(t, filepath.Join(trees, workspace, "tree", "rust", "src", "lib.rs")); !bytes.Equal(got, want) {
			t.Fatalf("rust/src/lib.rs of %s is not what it should be", workspace)
		}
	}
	if result.Diffs[0].Workspace != approvals[1]["workspace"] {
		t.Fatalf("the candidate is %s, not the second trial", result.Diffs[0].Workspace)
	}

	// Resolving again: the same decision is already_resolved, another one request_not_pending
	// (section 8.7); neither changes anything.
	for _, request := range []string{"req_1", "req_2"} {
		if _, err := handle.Resolve(ctx, request, reins.Allow()); !reins.IsCode(err, reins.CodeAlreadyResolved) {
			t.Fatalf("resolving %s again: %v, want already_resolved", request, err)
		}
		var failure *reins.Error
		if _, err := handle.Resolve(ctx, request, reins.Deny()); !errors.As(err, &failure) ||
			failure.Code != reins.CodeRequestNotPending || failure.Data["state"] != "resolved" {
			t.Fatalf("denying %s after the allow: %v, want request_not_pending (resolved)", request, err)
		}
	}
	if again := readEvents(t, ctx, handle); len(again) != len(events) {
		t.Fatalf("the second resolve added events: %d, then %d", len(events), len(again))
	}
	if after := effectRecords(t, db); !reflect.DeepEqual(after, records) {
		t.Fatal("the second resolve changed the effect records")
	}

	summary := normalize(t, summaryB)
	if delivered, ok := summary.(map[string]any)["delivered"].(map[string]any); ok {
		delete(delivered, "dir")
	}
	return outcome{result: normalize(t, result), events: normalize(t, events), summary: summary}
}

// host is a host process: this test binary running the command.
type host struct {
	name   string
	cmd    *exec.Cmd
	stdout *bufio.Reader
	stderr *porttest.Log
	done   chan error
}

func startHost(t *testing.T, name string, args []string) *host {
	t.Helper()
	return startHostWith(t, name, args, nil)
}

// startHostWith starts a host process with these variables added to its environment.
func startHostWith(t *testing.T, name string, args, env []string) *host {
	t.Helper()
	cmd := exec.Command(os.Args[0], args...)
	cmd.Env = append(append(os.Environ(), env...), hostProcess+"=1")
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	h := &host{name: name, cmd: cmd, stdout: bufio.NewReader(stdout), stderr: &porttest.Log{}, done: make(chan error, 1)}
	h.stderr.Attach(t, name+" standard error")
	cmd.Stderr = h.stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		// A process the test left running, with its runtime and worker.
		syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL)
	})
	return h
}

// summary reads the command's JSON summary.
func (h *host) summary(t *testing.T) Summary {
	t.Helper()
	lines := make(chan []byte, 1)
	go func() {
		line, _ := h.stdout.ReadBytes('\n')
		lines <- line
	}()
	select {
	case line := <-lines:
		var summary Summary
		if err := json.Unmarshal(line, &summary); err != nil {
			t.Fatalf("%s printed %q: %v", h.name, line, err)
		}
		return summary
	case <-time.After(5 * time.Minute):
		t.Fatalf("%s printed nothing", h.name)
		return Summary{}
	}
}

// wait waits for the process to exit.
func (h *host) wait() error {
	go func() {
		io.Copy(io.Discard, h.stdout)
		h.done <- h.cmd.Wait()
	}()
	select {
	case err := <-h.done:
		return err
	case <-time.After(2 * time.Minute):
		return fmt.Errorf("%s did not exit", h.name)
	}
}

// descendants are the processes below root, found through /proc (none where there is no
// /proc), with their command lines.
func descendants(root int) map[int]string {
	children := map[int][]int{}
	entries, _ := os.ReadDir("/proc")
	for _, entry := range entries {
		pid, err := strconv.Atoi(entry.Name())
		if err != nil {
			continue
		}
		stat, err := os.ReadFile(filepath.Join("/proc", entry.Name(), "stat"))
		if err != nil {
			continue
		}
		// pid (comm) state ppid ...: comm may hold spaces and parentheses.
		fields := strings.Fields(string(stat[bytes.LastIndexByte(stat, ')')+1:]))
		if len(fields) < 2 {
			continue
		}
		if parent, err := strconv.Atoi(fields[1]); err == nil {
			children[parent] = append(children[parent], pid)
		}
	}
	found := map[int]string{}
	queue := []int{root}
	for len(queue) > 0 {
		pid := queue[0]
		queue = queue[1:]
		for _, child := range children[pid] {
			if _, seen := found[child]; seen {
				continue
			}
			cmdline, _ := os.ReadFile(fmt.Sprintf("/proc/%d/cmdline", child))
			found[child] = strings.ReplaceAll(strings.TrimRight(string(cmdline), "\x00"), "\x00", " ")
			queue = append(queue, child)
		}
	}
	return found
}

// requireParityWorker fails the test unless the processes hold the parity worker (on Linux,
// where descendants can be listed), so that the checks that it ended check something.
func requireParityWorker(t *testing.T, name string, tree map[int]string) {
	t.Helper()
	if _, err := os.Stat("/proc/self/stat"); err != nil {
		return
	}
	for _, cmdline := range tree {
		if strings.Contains(cmdline, "parity_worker.py") {
			return
		}
	}
	t.Fatalf("no parity worker below %s: %v", name, tree)
}

// waitProcessesGone waits until none of the processes runs; it kills those still running after
// 30 s and fails the test.
func waitProcessesGone(t *testing.T, name string, tree map[int]string) {
	t.Helper()
	deadline := time.Now().Add(30 * time.Second)
	for pid, cmdline := range tree {
		for !processGone(pid) {
			if time.Now().After(deadline) {
				syscall.Kill(pid, syscall.SIGKILL)
				t.Fatalf("the process %d (%s) that %s started outlived it", pid, cmdline, name)
			}
			time.Sleep(20 * time.Millisecond)
		}
	}
}

// waitGroupGone waits until no process of the group runs. Zombies count as gone: they no longer
// run, and the init of a container may never reap them.
func waitGroupGone(t *testing.T, group int) {
	t.Helper()
	deadline := time.Now().Add(30 * time.Second)
	for !groupGone(group) {
		if time.Now().After(deadline) {
			t.Fatalf("processes of the group %d are still running", group)
		}
		time.Sleep(20 * time.Millisecond)
	}
}

func groupGone(group int) bool {
	if err := syscall.Kill(-group, 0); errors.Is(err, syscall.ESRCH) {
		return true
	}
	entries, err := os.ReadDir("/proc")
	if err != nil {
		return false
	}
	for _, entry := range entries {
		if _, err := strconv.Atoi(entry.Name()); err != nil {
			continue
		}
		stat, err := os.ReadFile(filepath.Join("/proc", entry.Name(), "stat"))
		if err != nil {
			continue
		}
		// pid (comm) state ppid pgrp ...: comm may hold spaces and parentheses.
		fields := strings.Fields(string(stat[bytes.LastIndexByte(stat, ')')+1:]))
		if len(fields) >= 3 && fields[2] == strconv.Itoa(group) && fields[0] != "Z" && fields[0] != "X" {
			return false
		}
	}
	return true
}

// effectRecords reads the effect records of the run from the store file, the way the SQLite
// store lays them out (adapters/sqlite/README.md), with Python's sqlite3 module, read-only.
func effectRecords(t *testing.T, db string) []map[string]any {
	t.Helper()
	const script = `import json, sqlite3, sys
connection = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True)
rows = connection.execute("SELECT record FROM effects WHERE run = ? ORDER BY effect", (sys.argv[2],)).fetchall()
print(json.dumps([json.loads(record) for (record,) in rows]))
`
	var stderr bytes.Buffer
	cmd := exec.Command(porttest.Need(t).Python, "-I", "-c", script, db, runID)
	cmd.Stderr = &stderr
	output, err := cmd.Output()
	if err != nil {
		t.Fatalf("reading the effect records: %v\n%s", err, stderr.String())
	}
	var records []map[string]any
	if err := json.Unmarshal(output, &records); err != nil {
		t.Fatal(err)
	}
	return records
}

func patchRecords(records []map[string]any) []map[string]any {
	var patches []map[string]any
	for _, record := range records {
		if record["action"] == "tool" && record["name"] == tools.ApplyPatch {
			patches = append(patches, record)
		}
	}
	return patches
}

func readEvents(t *testing.T, ctx context.Context, run *reins.Run) []map[string]any {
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

func eventTypes(events []map[string]any) string {
	var out strings.Builder
	for _, event := range events {
		fmt.Fprintf(&out, "%v %v %v %v\n", event["seq"], event["type"], event["tool"], event["effect"])
	}
	return out.String()
}

// normalize is v as JSON values without what differs from run to run by time alone.
func normalize(t *testing.T, v any) any {
	t.Helper()
	encoded, err := json.Marshal(v)
	if err != nil {
		t.Fatal(err)
	}
	var decoded any
	if err := json.Unmarshal(encoded, &decoded); err != nil {
		t.Fatal(err)
	}
	var strip func(any)
	strip = func(value any) {
		switch value := value.(type) {
		case map[string]any:
			for _, key := range []string{"ts", "elapsed_ms", "duration_ms"} {
				delete(value, key)
			}
			for _, item := range value {
				strip(item)
			}
		case []any:
			for _, item := range value {
				strip(item)
			}
		}
	}
	strip(decoded)
	return decoded
}

func readFile(t *testing.T, path string) []byte {
	t.Helper()
	content, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return content
}

// TestBadArguments: the command refuses contradictory flags, and an -out directory that
// exists, before it starts anything.
func TestBadArguments(t *testing.T) {
	existing := t.TempDir()
	for _, args := range [][]string{
		{"-resume"},
		{"-resume", "-run", "x", "-stop-at-approval"},
		{"-hold"},
		{"-store", "postgres:x"},
		{"extra"},
		{"-runtime", "/nonexistent/reins-runtime", "-out", existing},
	} {
		var stderr bytes.Buffer
		if code := run(context.Background(), args, io.Discard, &stderr); code != 2 {
			t.Errorf("%v: exit status %d, want 2 (%s)", args, code, stderr.String())
		}
	}
}

// TestTheReadmeCommands runs the commands of README.md's "Running it" as they are written, in
// a directory of their own: the SQLite file's directory need not exist, and the run stopped at
// the approval request is resumed and delivered by a second command.
func TestTheReadmeCommands(t *testing.T) {
	porttest.Need(t)
	dir, runtimePath := porttest.Dir(t), porttest.Runtime(t)
	p := filepath.Join(t.TempDir(), "p")
	common := []string{"-dir", dir, "-runtime", runtimePath, "-store", "sqlite:" + filepath.Join(p, "runs.db"),
		"-state-dir", filepath.Join(p, "state"), "-run", "port-ini"}
	var stdout, stderr bytes.Buffer
	if code := run(context.Background(), append(append([]string(nil), common...), "-stop-at-approval"), &stdout, &stderr); code != 0 {
		t.Fatalf("the first command: exit status %d: %s", code, stderr.String())
	}
	var first Summary
	if err := json.Unmarshal(stdout.Bytes(), &first); err != nil || first.Status != reins.StatusAwaitingApproval {
		t.Fatalf("the first command printed %s (%v)", stdout.String(), err)
	}
	stdout.Reset()
	stderr.Reset()
	resume := append(append([]string(nil), common...), "-resume", "-out", filepath.Join(p, "ported"))
	if code := run(context.Background(), resume, &stdout, &stderr); code != 0 {
		t.Fatalf("the second command: exit status %d: %s", code, stderr.String())
	}
	var second Summary
	if err := json.Unmarshal(stdout.Bytes(), &second); err != nil || second.Status != reins.StatusCompleted || second.Delivered == nil {
		t.Fatalf("the second command printed %s (%v)", stdout.String(), err)
	}
}
