//go:build unix

package harness_test

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"testing"
	"time"
	"unicode/utf8"
)

// alive reports whether a process runs: it exists and is not a zombie that nobody reaped yet
// (in a container the first process may not reap orphans).
func alive(pid int) bool {
	if syscall.Kill(pid, 0) != nil {
		return false
	}
	stat, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
	if err != nil {
		return true
	}
	fields := strings.Fields(string(stat[strings.LastIndexByte(string(stat), ')')+1:]))
	return len(fields) == 0 || fields[0] != "Z"
}

func TestLoneSurrogate(t *testing.T) {
	for line, want := range map[string]bool{
		`{"a":"😀"}`:          false,
		`{"a":"\udcff.ini"}`: true,
		`{"a":"\ud83d"}`:     true,
		`{"a":"\ude00x"}`:    true,
		`{"a":"\\udcff"}`:    false,
		`{"a":"é\n"}`:        false,
	} {
		if got := loneSurrogate([]byte(line)); got != want {
			t.Errorf("loneSurrogate(%s) = %v", line, got)
		}
	}
}

// writeCrate replaces the crate's lib.rs in a project copy.
func writeCrate(t *testing.T, root, lib string) {
	t.Helper()
	if err := os.WriteFile(filepath.Join(root, "rust", "src", "lib.rs"), []byte(lib), 0o644); err != nil {
		t.Fatal(err)
	}
}

// replaceCorpus empties the corpus of a project copy and writes these files.
func replaceCorpus(t *testing.T, root string, files map[string][]byte) {
	t.Helper()
	corpus := filepath.Join(root, "corpus")
	if err := os.RemoveAll(corpus); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(corpus, 0o755); err != nil {
		t.Fatal(err)
	}
	for name, content := range files {
		if err := os.WriteFile(filepath.Join(corpus, name), content, 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

func errorData(reply map[string]any) map[string]any {
	failure, _ := reply["error"].(map[string]any)
	data, _ := failure["data"].(map[string]any)
	return data
}

// TestParityWorkerOnTrickyCorpora: the corpus is input the worker does not control. Names that
// are not UTF-8, links, named pipes, oversized files and an empty corpus are refused with
// validation_failed (and a line the runtime can parse); subdirectories are skipped; odd but valid
// names and contents (spaces, a newline, Unicode, NUL bytes, invalid UTF-8, an empty file) are
// captured.
func TestParityWorkerOnTrickyCorpora(t *testing.T) {
	w := startWorker(t, nil)
	w.call(hello("hello"))
	basic := []byte("[s]\nkey = value\n")

	refused := map[string]func(root string){
		"a link": func(root string) {
			replaceCorpus(t, root, map[string][]byte{"ok.ini": basic})
			if err := os.Symlink("/etc/hostname", filepath.Join(root, "corpus", "link.ini")); err != nil {
				t.Fatal(err)
			}
		},
		"a named pipe": func(root string) {
			replaceCorpus(t, root, map[string][]byte{"ok.ini": basic})
			if err := syscall.Mkfifo(filepath.Join(root, "corpus", "pipe.ini"), 0o644); err != nil {
				t.Fatal(err)
			}
		},
		"a file over 1 MiB": func(root string) {
			replaceCorpus(t, root, map[string][]byte{"big.ini": []byte(strings.Repeat("; comment\n", 1<<17))})
		},
		"an empty corpus": func(root string) {
			replaceCorpus(t, root, nil)
			if err := os.Mkdir(filepath.Join(root, "corpus", "only_a_directory"), 0o755); err != nil {
				t.Fatal(err)
			}
		},
	}
	if runtime.GOOS != "darwin" {
		// APFS refuses to create such a name.
		refused["a name that is not UTF-8"] = func(root string) {
			replaceCorpus(t, root, map[string][]byte{"ok.ini": basic, "bad\xff\xfe.ini": basic})
		}
	}
	for name, prepare := range refused {
		t.Run(name, func(t *testing.T) {
			root := project(t, "")
			prepare(root)
			reply := w.call(invoke("refused", "tool:capture_go", "rev_tricky", root, map[string]any{"package": "ini"}))
			if errorCode(reply) != "validation_failed" || errorData(reply)["reason"] != "corpus" {
				t.Fatalf("capture: %v", reply)
			}
		})
	}

	t.Run("odd but valid inputs", func(t *testing.T) {
		root := project(t, "attempt2")
		files := map[string][]byte{
			"with space.ini":    basic,
			"new\nline.ini":     basic,
			"ünïcødé😀.ini":      []byte("[ü]\nclé = \"välue\"\n"),
			"nul.ini":           []byte("[s]\nk = a\x00b\n"),
			"latin1.ini":        []byte("[s]\nk = caf\xe9\n"),
			"empty.ini":         nil,
			"crlf_only.ini":     []byte("\r\n\r\n"),
			"long_line.ini":     []byte("[s]\nk = " + strings.Repeat("v", 200000) + "\n"),
			"many_sections.ini": []byte(strings.Repeat("[a]\nk = 1\n[b]\nk = 2\n", 5000)),
		}
		replaceCorpus(t, root, files)
		if err := os.Mkdir(filepath.Join(root, "corpus", "sub"), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(root, "corpus", "sub", "nested.ini"), basic, 0o644); err != nil {
			t.Fatal(err)
		}
		reply := w.call(invoke("capture", "tool:capture_go", "rev_odd", root, map[string]any{"package": "ini"}))
		baseline, _ := reply["value"].(map[string]any)
		cases, _ := baseline["cases"].([]any)
		if len(cases) != len(files) {
			t.Fatalf("capture: %d cases, want %d: %v", len(cases), len(files), reply["error"])
		}
		encodings := map[string]string{}
		for _, item := range cases {
			c := item.(map[string]any)
			encodings[c["name"].(string)] = c["encoding"].(string)
		}
		if _, ok := encodings["ünïcødé😀.ini"]; !ok {
			t.Fatalf("the Unicode name was not kept: %v", encodings)
		}
		// The Go port of the package agrees with the Go command on all of them, or the report says
		// which differ; either way the reply is a well-formed report.
		parity := w.call(invoke("parity", "tool:parity", "rev_odd", root, map[string]any{"package": "ini", "baseline": baseline}))
		value, _ := parity["value"].(map[string]any)
		if value == nil || value["compared"] != float64(len(files)) {
			t.Fatalf("parity: %v", parity)
		}
		t.Logf("attempt2 on the odd inputs: passed=%v mismatched=%v", value["passed"], value["mismatched"])
	})
}

// TestParityReportsStayBounded: a port that writes far more than the Go command (here 3 MiB on
// every input) and inputs larger than an excerpt give a report of bounded size, with the
// smallest mismatch cut to its first 16 KiB and marked as cut. The report is journaled by the
// controller on every later decision; a megabyte report would exceed the journal's bound.
func TestParityReportsStayBounded(t *testing.T) {
	w := startWorker(t, nil)
	w.call(hello("hello"))
	root := project(t, "")
	var lines strings.Builder
	lines.WriteString("[s]\n")
	for i := 0; i < 3000; i++ {
		fmt.Fprintf(&lines, "key%d = %s\n", i, strings.Repeat("é", 40))
	}
	big := []byte(lines.String())
	replaceCorpus(t, root, map[string][]byte{"big.ini": big})
	reply := w.call(invoke("capture", "tool:capture_go", "rev_big", root, map[string]any{"package": "ini"}))
	baseline := reply["value"]
	if baseline == nil {
		t.Fatalf("capture: %v", reply)
	}

	check := func(id, revision string) map[string]any {
		t.Helper()
		reply := w.call(invoke(id, "tool:parity", revision, root, map[string]any{"package": "ini", "baseline": baseline}))
		encoded, err := json.Marshal(reply["value"])
		if err != nil || reply["value"] == nil {
			t.Fatalf("parity: %v", reply)
		}
		if len(encoded) > 80<<10 {
			t.Fatalf("the report has %d bytes", len(encoded))
		}
		value := reply["value"].(map[string]any)
		smallest, _ := value["smallest_mismatch"].(map[string]any)
		input, _ := smallest["input"].(string)
		if value["passed"] != false || smallest["case"] != "big.ini" || smallest["input_truncated"] != true ||
			smallest["input_encoding"] != "utf-8" || !utf8.ValidString(input) || len(input) > 16<<10 || len(input) < 16<<10-3 {
			t.Fatalf("report %.2000s", encoded)
		}
		return smallest
	}
	// The skeleton: the expected output is cut, the actual one is short.
	smallest := check("skeleton", "rev_big_skeleton")
	if expected := smallest["expected"].(map[string]any); expected["truncated"] != true || expected["stdout_bytes"] == nil {
		t.Fatalf("expected %v", expected)
	}
	// A runaway port: killed at the output cap, its output cut too.
	writeCrate(t, root, "pub fn render(data: &[u8]) -> Result<String, String> {\n    let _ = data;\n    Ok(\"x\".repeat(3 << 20))\n}\n")
	smallest = check("runaway", "rev_big_runaway")
	actual := smallest["actual"].(map[string]any)
	if actual["killed"] != "output_cap" || actual["truncated"] != true || len(actual["stdout"].(string)) != 16<<10 {
		t.Fatalf("actual %.300v", actual)
	}
}

// TestParityWorkerBuildsDieWithTheWorker kills the worker (SIGKILL, as the runtime or the host's
// process group kill does) while it builds: the build, in a session of its own, must not go on
// running. The build is a stand-in cargo that records its process ID and sleeps.
func TestParityWorkerBuildsDieWithTheWorker(t *testing.T) {
	if runtime.GOOS != "linux" {
		t.Skip("the worker ties its commands to its own life on Linux only")
	}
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
	if reply["value"] == nil {
		t.Fatalf("capture: %v", reply)
	}
	w.send(invoke("building", "tool:parity", "rev_1", root, map[string]any{"package": "ini", "baseline": reply["value"]}))
	pid := waitForPID(t, pidFile)
	w.killed = true
	if err := w.cmd.Process.Kill(); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(10 * time.Second)
	for alive(pid) {
		if time.Now().After(deadline) {
			syscall.Kill(pid, syscall.SIGKILL)
			t.Fatalf("the build %d outlived the worker", pid)
		}
		time.Sleep(20 * time.Millisecond)
	}
}
