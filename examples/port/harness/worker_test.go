//go:build unix

package harness_test

import (
	"bufio"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/aryehlev/reins/examples/port/harness"
	"github.com/aryehlev/reins/examples/port/internal/porttest"
)

// workerProcess is the parity worker driven over its pipes, the way the runtime drives it.
type workerProcess struct {
	t      *testing.T
	stdin  io.WriteCloser
	lines  chan map[string]any
	stderr *porttest.Log
	cmd    *exec.Cmd
	// killed is set by a test that kills the worker: its exit status is then not checked.
	killed bool
}

// loneSurrogate reports whether a JSON line has a \uD800-\uDFFF escape that is not part of a
// surrogate pair. Section 2.6 forbids sending one; the runtime fails the call that such a reply
// answers with invalid_message.
func loneSurrogate(line []byte) bool {
	text := string(line)
	unit := func(at int) (rune, bool) {
		if at+6 > len(text) || text[at] != '\\' || text[at+1] != 'u' {
			return 0, false
		}
		var value rune
		for _, digit := range text[at+2 : at+6] {
			value <<= 4
			switch {
			case digit >= '0' && digit <= '9':
				value |= digit - '0'
			case digit >= 'a' && digit <= 'f':
				value |= digit - 'a' + 10
			case digit >= 'A' && digit <= 'F':
				value |= digit - 'A' + 10
			default:
				return 0, false
			}
		}
		return value, true
	}
	for i := 0; i < len(text); i++ {
		if text[i] != '\\' {
			continue
		}
		value, ok := unit(i)
		if !ok {
			i++ // an escape such as \\ or \": skip the escaped character
			continue
		}
		switch {
		case value >= 0xD800 && value <= 0xDBFF:
			low, ok := unit(i + 6)
			if !ok || low < 0xDC00 || low > 0xDFFF {
				return true
			}
			i += 11
		case value >= 0xDC00 && value <= 0xDFFF:
			return true
		default:
			i += 5
		}
	}
	return false
}

// startWorker starts parity/parity_worker.py with the runtime's baseline environment, the
// programs' paths and extra variables.
func startWorker(t *testing.T, extra map[string]string) *workerProcess {
	t.Helper()
	programs := porttest.Need(t)
	env := []string{"PATH=" + os.Getenv("PATH"), "HOME=" + os.Getenv("HOME"), "TMPDIR=" + os.TempDir(),
		"PORT_GO=" + programs.Go, "PORT_CARGO=" + programs.Cargo}
	for _, name := range []string{"GOCACHE", "GOPATH", "GOMODCACHE", "CARGO_HOME", "RUSTUP_HOME"} {
		if value := os.Getenv(name); value != "" {
			env = append(env, name+"="+value)
		}
	}
	for name, value := range extra {
		env = append(env, name+"="+value)
	}
	cmd := exec.Command(programs.Python, "-I", filepath.Join(porttest.Dir(t), filepath.FromSlash(harness.WorkerScript)))
	cmd.Env = env
	stdin, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	w := &workerProcess{t: t, stdin: stdin, lines: make(chan map[string]any, 16), stderr: &porttest.Log{}, cmd: cmd}
	w.stderr.Attach(t, "parity worker standard error")
	cmd.Stderr = w.stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	go func() {
		defer close(w.lines)
		scanner := bufio.NewScanner(stdout)
		scanner.Buffer(nil, 16<<20)
		for scanner.Scan() {
			var message map[string]any
			if err := json.Unmarshal(scanner.Bytes(), &message); err != nil || loneSurrogate(scanner.Bytes()) {
				// Go's decoder replaces an unpaired surrogate escape; the runtime fails the call.
				message = map[string]any{"not_json": scanner.Text()}
			}
			w.lines <- message
		}
	}()
	t.Cleanup(func() {
		stdin.Close()
		done := make(chan error, 1)
		go func() { done <- cmd.Wait() }()
		select {
		case err := <-done:
			if err != nil && !w.killed {
				t.Errorf("the worker exited with %v", err)
			}
		case <-time.After(30 * time.Second):
			cmd.Process.Kill()
			t.Error("the worker did not exit at the end of its input")
		}
	})
	return w
}

func (w *workerProcess) send(message map[string]any) {
	w.t.Helper()
	line, err := json.Marshal(message)
	if err != nil {
		w.t.Fatal(err)
	}
	if _, err := w.stdin.Write(append(line, '\n')); err != nil {
		w.t.Fatal(err)
	}
}

func (w *workerProcess) receive(within time.Duration) map[string]any {
	w.t.Helper()
	select {
	case message, ok := <-w.lines:
		if !ok {
			w.t.Fatal("the worker closed its output")
		}
		if _, bad := message["not_json"]; bad {
			w.t.Fatalf("the worker wrote a line that is not JSON: %v", message["not_json"])
		}
		return message
	case <-time.After(within):
		w.t.Fatalf("no message from the worker within %s", within)
		return nil
	}
}

// call sends a request and returns the reply, which must answer it.
func (w *workerProcess) call(message map[string]any) map[string]any {
	w.t.Helper()
	w.send(message)
	reply := w.receive(3 * time.Minute)
	if reply["id"] != message["id"] || reply["v"] != float64(1) {
		w.t.Fatalf("reply %v to %v", reply, message["id"])
	}
	return reply
}

func errorCode(reply map[string]any) string {
	failure, _ := reply["error"].(map[string]any)
	code, _ := failure["code"].(string)
	return code
}

func invoke(id, capability, revision, root string, args map[string]any) map[string]any {
	return map[string]any{
		"v": 1, "op": "invoke", "id": id, "run": "run_test", "effect": "run_test/" + id,
		"capability": capability, "args": args, "deadline_ms": 180000,
		"handles": map[string]any{"workspace": map[string]any{
			"id": "ws_1", "kind": "disposable", "root": root, "revision": revision,
			"grants": []string{"fs.read", "fs.write", "exec"},
		}},
	}
}

// project is a copy of the project, with a proposal of testdata/editor as the crate's lib.rs.
func project(t *testing.T, proposal string) string {
	t.Helper()
	dir := filepath.Join(t.TempDir(), "workspace")
	if err := harness.CopyTree(filepath.Join(porttest.Dir(t), filepath.FromSlash(harness.ProjectDir)), dir); err != nil {
		t.Fatal(err)
	}
	if proposal != "" {
		content := readFile(t, filepath.Join(porttest.Dir(t), filepath.FromSlash(harness.EditorDir), proposal+".rs"))
		if err := os.WriteFile(filepath.Join(dir, "rust", "src", "lib.rs"), content, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return dir
}

func hello(id string) map[string]any {
	return map[string]any{"v": 1, "op": "hello", "id": id, "protocol": map[string]any{"min": 1, "max": 1},
		"runtime": map[string]any{"name": "porttest", "version": "0"}, "capabilities": []string{"model", "tool"}}
}

// TestParityWorker drives the worker as the runtime does: hello, the error replies, the
// baseline of the Go command, parity of the skeleton, of the first and of the second proposal,
// an effect answered again from its record, and inputs it refuses.
func TestParityWorker(t *testing.T) {
	w := startWorker(t, nil)

	reply := w.call(hello("hello_1"))
	result, _ := reply["result"].(map[string]any)
	provides, _ := result["provides"].(map[string]any)
	toolSpecs, _ := provides["tools"].([]any)
	if result["protocol"] != float64(1) || len(toolSpecs) != 2 {
		t.Fatalf("hello reply %v", reply)
	}
	for i, name := range []string{harness.CaptureTool, harness.ParityTool} {
		spec, _ := toolSpecs[i].(map[string]any)
		if spec["name"] != name || spec["idempotent"] != true || !reflect.DeepEqual(spec["effects"], []any{"fs.read", "exec"}) {
			t.Fatalf("tool spec %v", spec)
		}
	}

	// What the worker refuses, each with the protocol's error code.
	for _, refused := range []struct {
		message map[string]any
		code    string
	}{
		{map[string]any{"v": 1, "op": "hello", "id": "h2", "protocol": map[string]any{"min": 2, "max": 3}}, "unsupported_version"},
		{map[string]any{"v": 2, "op": "invoke", "id": "v2"}, "unsupported_version"},
		{map[string]any{"v": 1, "id": "no_op"}, "invalid_message"},
		{map[string]any{"v": 1, "op": "nope", "id": "nope"}, "unsupported_op"},
		{map[string]any{"v": 1, "op": "decide", "id": "decide"}, "unsupported_capability"},
		{invoke("unknown", "tool:unknown", "rev_1", t.TempDir(), map[string]any{}), "unsupported_capability"},
		{map[string]any{"v": 1, "op": "invoke", "id": "no_deadline", "capability": "tool:parity", "args": map[string]any{}}, "invalid_message"},
		{map[string]any{"v": 1, "op": "invoke", "id": "no_workspace", "run": "r", "capability": "tool:parity", "args": map[string]any{}, "deadline_ms": 1000}, "validation_failed"},
	} {
		if got := errorCode(w.call(refused.message)); got != refused.code {
			t.Errorf("%v: error %q, want %q", refused.message["id"], got, refused.code)
		}
	}
	noExec := invoke("no_exec", "tool:capture_go", "rev_1", project(t, ""), map[string]any{"package": "ini"})
	noExec["handles"].(map[string]any)["workspace"].(map[string]any)["grants"] = []string{"fs.read"}
	if reply := w.call(noExec); errorCode(reply) != "validation_failed" {
		t.Fatalf("a handle without exec: %v", reply)
	}

	// The baseline: every corpus file, with the Go command's output and exit status.
	skeleton := project(t, "")
	reply = w.call(invoke("capture", "tool:capture_go", "rev_skeleton", skeleton, map[string]any{"package": "ini"}))
	baseline, _ := reply["value"].(map[string]any)
	cases, _ := baseline["cases"].([]any)
	if len(cases) != 22 || !strings.HasPrefix(fmt.Sprint(baseline["digest"]), "sha256:") {
		t.Fatalf("capture reply %v", reply)
	}
	// The hello offered no worker capability artifacts: the baseline travels inline only.
	if _, put := baseline["ref"]; put {
		t.Fatalf("a baseline put without the worker capability artifacts: %v", baseline["ref"])
	}
	outputs := map[string]map[string]any{}
	for _, item := range cases {
		c := item.(map[string]any)
		outputs[c["name"].(string)] = c
	}
	if c := outputs["controls.ini"]; c["stdout"] != "bell = \"\\x07\"\n" || c["exit_code"] != float64(0) {
		t.Fatalf("controls.ini: %v", c)
	}
	if c := outputs["err_utf8.ini"]; !strings.HasPrefix(fmt.Sprint(c["stdout"]), "error: line ") || c["exit_code"] != float64(1) {
		t.Fatalf("err_utf8.ini: %v", c)
	}

	parity := func(id, revision, root string, baseline any) map[string]any {
		return invoke(id, "tool:parity", revision, root, map[string]any{"package": "ini", "baseline": baseline})
	}
	report := func(reply map[string]any) (harness.Report, map[string]any) {
		t.Helper()
		encoded, _ := json.Marshal(reply["value"])
		var r harness.Report
		if err := json.Unmarshal(encoded, &r); err != nil || reply["error"] != nil {
			t.Fatalf("parity reply %v", reply)
		}
		evidence, _ := reply["evidence"].([]any)
		if len(evidence) != 1 {
			t.Fatalf("parity evidence %v", reply["evidence"])
		}
		item, _ := evidence[0].(map[string]any)
		if item["name"] != "parity" || item["passed"] != r.Passed {
			t.Fatalf("parity evidence %v for %+v", item, r)
		}
		return r, item
	}
	smallest := func(r harness.Report) map[string]any {
		var m map[string]any
		if err := json.Unmarshal(r.SmallestMismatch, &m); err != nil {
			t.Fatal(err)
		}
		return m
	}

	// The skeleton reports every input as not ported: nothing matches, the smallest input first.
	r, _ := report(w.call(parity("skeleton", "rev_skeleton", skeleton, baseline)))
	if r.Passed || r.Compared != 22 || r.Matched != 0 || smallest(r)["case"] != "empty.ini" {
		t.Fatalf("skeleton report %+v", r)
	}

	// The first proposal escapes control characters as Rust does.
	first := project(t, "attempt1")
	r, evidence := report(w.call(parity("first", "rev_first", first, baseline)))
	if r.Passed || r.Matched != 20 || !reflect.DeepEqual(r.Mismatched, []string{"controls.ini", "controls_more.ini"}) ||
		smallest(r)["case"] != "controls.ini" || smallest(r)["offset"] != float64(9) ||
		evidence["summary"] != "20 of 22 outputs match; smallest mismatch: controls.ini (byte 9 differs)" {
		t.Fatalf("first report %+v, evidence %v", r, evidence)
	}

	// The second proposal matches everywhere; the same effect again is answered from its record.
	second := project(t, "attempt2")
	reply = w.call(parity("second", "rev_second", second, baseline))
	r, evidence = report(reply)
	if !r.Passed || r.Matched != 22 || len(r.Mismatched) != 0 || evidence["summary"] != "22 of 22 outputs match" {
		t.Fatalf("second report %+v, evidence %v", r, evidence)
	}
	again := w.call(parity("second", "rev_second", second, baseline))
	if !reflect.DeepEqual(again["value"], reply["value"]) || !reflect.DeepEqual(again["evidence"], reply["evidence"]) {
		t.Fatalf("the repeated effect got another answer: %v", again)
	}
	// The worker says so on standard error before it replies on standard output; the two pipes
	// reach the test through different goroutines, so the line may arrive after the reply.
	if !w.stderr.Wait("answered from the record of effect run_test/second", 30*time.Second) {
		t.Fatalf("the repeated effect was not answered from its record:\n%s", w.stderr.String())
	}

	// A baseline that is not the capture, and a corpus that changed since, are refused.
	tampered := map[string]any{}
	for key, value := range baseline {
		tampered[key] = value
	}
	tampered["digest"] = "sha256:0000"
	if reply := w.call(parity("tampered", "rev_second", second, tampered)); errorCode(reply) != "validation_failed" {
		t.Fatalf("a tampered baseline: %v", reply)
	}
	if reply := w.call(parity("no_baseline", "rev_second", second, "art_1")); errorCode(reply) != "validation_failed" {
		t.Fatalf("a baseline that is not an object: %v", reply)
	}
	if err := os.WriteFile(filepath.Join(second, "corpus", "basic.ini"), []byte("changed = yes\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	reply = w.call(parity("changed", "rev_changed", second, baseline))
	failure, _ := reply["error"].(map[string]any)
	data, _ := failure["data"].(map[string]any)
	if errorCode(reply) != "validation_failed" || data["reason"] != "corpus_changed" || data["file"] != "basic.ini" {
		t.Fatalf("a changed corpus: %v", reply)
	}
}

// TestParityWorkerCancelAndDeadline: cancel stops the build's whole process group and the call
// gets no reply; a call that runs out of time fails with tool_failed. The build is a stand-in
// cargo that records its process ID and sleeps.
func TestParityWorkerCancelAndDeadline(t *testing.T) {
	scratch := t.TempDir()
	pidFile := filepath.Join(scratch, "pid")
	fakeCargo := filepath.Join(scratch, "cargo")
	script := "#!/bin/sh\necho $$ > '" + pidFile + ".tmp'\nmv '" + pidFile + ".tmp' '" + pidFile + "'\nexec sleep 120\n"
	if err := os.WriteFile(fakeCargo, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	w := startWorker(t, map[string]string{"PORT_CARGO": fakeCargo})
	w.call(hello("hello"))
	root := project(t, "attempt2")
	reply := w.call(invoke("capture", "tool:capture_go", "rev_1", root, map[string]any{"package": "ini"}))
	baseline := reply["value"]
	if baseline == nil {
		t.Fatalf("capture reply %v", reply)
	}

	w.send(invoke("slow", "tool:parity", "rev_1", root, map[string]any{"package": "ini", "baseline": baseline}))
	pid := waitForPID(t, pidFile)
	w.send(map[string]any{"v": 1, "op": "cancel", "id": "slow"})
	deadline := time.Now().Add(20 * time.Second)
	for syscall.Kill(pid, 0) == nil {
		if time.Now().After(deadline) {
			t.Fatalf("the build %d still runs after cancel", pid)
		}
		time.Sleep(20 * time.Millisecond)
	}
	// The next line answers the next request: the cancelled call got no reply.
	w.call(hello("after_cancel"))

	os.Remove(pidFile)
	short := invoke("short", "tool:parity", "rev_2", root, map[string]any{"package": "ini", "baseline": baseline})
	short["deadline_ms"] = 1500
	reply = w.call(short)
	failure, _ := reply["error"].(map[string]any)
	data, _ := failure["data"].(map[string]any)
	if errorCode(reply) != "tool_failed" || data["reason"] != "deadline" {
		t.Fatalf("a call past its deadline: %v", reply)
	}
	if pid := waitForPID(t, pidFile); syscall.Kill(pid, 0) == nil {
		// Reaped by the worker before it replied.
		t.Fatalf("the build %d outlived its call", pid)
	}
}

func waitForPID(t *testing.T, path string) int {
	t.Helper()
	deadline := time.Now().Add(2 * time.Minute)
	for {
		content, err := os.ReadFile(path)
		if err == nil {
			var pid int
			if _, err := fmt.Sscan(string(content), &pid); err == nil && pid > 0 {
				return pid
			}
		}
		if err != nil && !errors.Is(err, os.ErrNotExist) {
			t.Fatal(err)
		}
		if time.Now().After(deadline) {
			t.Fatalf("the stand-in cargo did not start")
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// helloWithArtifacts is hello offering the worker capability artifacts (protocol section 7.10).
func helloWithArtifacts(id string) map[string]any {
	message := hello(id)
	message["capabilities"] = []string{"model", "tool", "artifacts"}
	return message
}

// request receives the worker's next message, which must be a request with the op of the call
// in flight id, and returns its params.
func (w *workerProcess) request(op, invoke string) (string, map[string]any) {
	w.t.Helper()
	message := w.receive(3 * time.Minute)
	params, _ := message["params"].(map[string]any)
	id, _ := message["id"].(string)
	if message["op"] != op || message["v"] != float64(1) || id == "" || params["invoke"] != invoke {
		w.t.Fatalf("expected the request %s of %s, got %v", op, invoke, message)
	}
	return id, params
}

// TestParityWorkerBaselineByReference: with the worker capability artifacts, capture_go puts
// the baseline as a json artifact and adds its reference to its value, and parity reads the
// baseline by that reference (in pages) when it gets baseline_ref (EX §5.5). A reference the
// runtime does not find, a put refused as too large, and baseline_ref without the capability
// are each handled; TestParityWorker is the inline path.
func TestParityWorkerBaselineByReference(t *testing.T) {
	w := startWorker(t, nil)
	reply := w.call(helloWithArtifacts("hello_1"))
	result, _ := reply["result"].(map[string]any)
	if !reflect.DeepEqual(result["capabilities"], []any{"model", "tool", "finish", "fail", "artifacts"}) {
		t.Fatalf("hello reply %v", reply)
	}

	skeleton := project(t, "")
	w.send(invoke("capture", "tool:capture_go", "rev_skeleton", skeleton, map[string]any{"package": "ini"}))
	id, put := w.request("put_artifact", "capture")
	if put["kind"] != "json" || put["media_type"] != "application/json" {
		t.Fatalf("the put %v", put)
	}
	content, _ := put["content"].(string)
	var stored map[string]any
	if err := json.Unmarshal([]byte(content), &stored); err != nil {
		t.Fatalf("the put content is not JSON: %v", err)
	}
	w.send(map[string]any{"v": 1, "id": id, "result": map[string]any{"ref": "art_7", "kind": "json", "bytes": len(content), "media_type": "application/json"}})
	reply = w.receive(3 * time.Minute)
	baseline, _ := reply["value"].(map[string]any)
	if reply["id"] != "capture" || baseline["ref"] != "art_7" || baseline["digest"] != stored["digest"] {
		t.Fatalf("capture reply %v", reply)
	}
	cases, _ := baseline["cases"].([]any)
	if len(cases) != 22 || !reflect.DeepEqual(stored["cases"], baseline["cases"]) {
		t.Fatalf("the stored baseline differs from the value: %d cases", len(cases))
	}

	// parity reads the baseline by reference, in two pages, and checks the proposal against it.
	second := project(t, "attempt2")
	byRef := func(id, ref string) map[string]any {
		return invoke(id, "tool:parity", "rev_second", second, map[string]any{"package": "ini", "baseline_ref": ref})
	}
	w.send(byRef("second", "art_7"))
	half := len(content) / 2
	id, read := w.request("artifact", "second")
	if read["ref"] != "art_7" || read["offset"] != float64(0) || read["limit"] != float64(1<<20) {
		t.Fatalf("the first read %v", read)
	}
	descriptor := map[string]any{"ref": "art_7", "kind": "json", "bytes": len(content)}
	w.send(map[string]any{"v": 1, "id": id, "result": map[string]any{"artifact": descriptor, "offset": 0, "next": half, "eof": false, "encoding": "utf8", "content": content[:half]}})
	id, read = w.request("artifact", "second")
	if read["offset"] != float64(half) {
		t.Fatalf("the second read %v", read)
	}
	w.send(map[string]any{"v": 1, "id": id, "result": map[string]any{"artifact": descriptor, "offset": half, "next": len(content), "eof": true, "encoding": "utf8", "content": content[half:]}})
	reply = w.receive(3 * time.Minute)
	value, _ := reply["value"].(map[string]any)
	if reply["id"] != "second" || value["passed"] != true || value["compared"] != float64(22) || value["baseline"] != baseline["digest"] {
		t.Fatalf("parity by reference %v", reply)
	}

	// A reference the runtime does not find is the caller's mistake.
	w.send(byRef("missing", "art_8"))
	id, _ = w.request("artifact", "missing")
	w.send(map[string]any{"v": 1, "id": id, "error": map[string]any{"code": "not_found", "message": "no such artifact", "data": map[string]any{"ref": "art_8"}}})
	if reply := w.receive(3 * time.Minute); reply["id"] != "missing" || errorCode(reply) != "validation_failed" {
		t.Fatalf("an unknown reference: %v", reply)
	}
	// Both the baseline and its reference, or an artifact larger than a baseline may be.
	both := invoke("both", "tool:parity", "rev_second", second, map[string]any{"package": "ini", "baseline_ref": "art_7", "baseline": baseline})
	if reply := w.call(both); errorCode(reply) != "validation_failed" {
		t.Fatalf("both: %v", reply)
	}
	w.send(byRef("huge", "art_9"))
	id, _ = w.request("artifact", "huge")
	w.send(map[string]any{"v": 1, "id": id, "result": map[string]any{"artifact": map[string]any{"ref": "art_9", "kind": "json", "bytes": 9 << 20}, "offset": 0, "next": 2, "eof": false, "encoding": "utf8", "content": "{}"}})
	reply = w.receive(3 * time.Minute)
	failure, _ := reply["error"].(map[string]any)
	data, _ := failure["data"].(map[string]any)
	if reply["id"] != "huge" || errorCode(reply) != "validation_failed" || data["reason"] != "too_large" || data["limit"] != float64(8<<20) || data["size"] != float64(9<<20) {
		t.Fatalf("a baseline artifact over the bound: %v", reply)
	}

	// A put the runtime refuses as too large leaves the baseline inline.
	w.send(invoke("capture_large", "tool:capture_go", "rev_large", skeleton, map[string]any{"package": "ini"}))
	id, _ = w.request("put_artifact", "capture_large")
	w.send(map[string]any{"v": 1, "id": id, "error": map[string]any{"code": "validation_failed", "message": "too large",
		"data": map[string]any{"stage": "input", "reason": "too_large", "limit": 4096, "size": len(content), "bound": "artifacts.put_bytes"}}})
	reply = w.receive(3 * time.Minute)
	inline, _ := reply["value"].(map[string]any)
	if _, put := inline["ref"]; reply["id"] != "capture_large" || put || inline["digest"] != baseline["digest"] {
		t.Fatalf("a refused put: %v", reply)
	}

	// Without the capability, baseline_ref is refused before anything is sent.
	plain := startWorker(t, nil)
	plain.call(hello("hello_plain"))
	if reply := plain.call(byRef("plain", "art_7")); errorCode(reply) != "validation_failed" {
		t.Fatalf("baseline_ref without artifacts: %v", reply)
	}
}
