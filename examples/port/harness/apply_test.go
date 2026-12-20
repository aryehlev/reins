package harness_test

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"sort"
	"strings"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/examples/port/harness"
)

// The port applies the verified diff of a run with the Go binding's applier (protocol section
// 5.6; reins.ParseVerifiedDiff and VerifiedDiff.ApplyTo). These tests keep the port's own cases
// against it: the patches the controller writes, wrapped as the runtime wraps them, apply
// exactly, and what the port must never write is refused. The general cases (every fixture of
// protocol/fixtures/vdiff, interruptions, links, Windows rules) are the binding's tests.

// verified builds a verified diff around a git diff: one reins-file line per path, from the
// base and result contents (nil where the file is absent) and modes.
func verified(t *testing.T, body string, files map[string][2]*string, modes map[string][2]string) []byte {
	t.Helper()
	paths := make([]string, 0, len(files))
	for path := range files {
		paths = append(paths, path)
	}
	sort.Strings(paths)
	var out strings.Builder
	out.WriteString(`reins-diff: {"version":1,"base_revision":"rev_base","revision":"rev_result"}` + "\n")
	for _, path := range paths {
		line := map[string]any{"path": path, "base": nil, "result": nil, "base_mode": nil, "result_mode": nil}
		mode := modes[path]
		if mode[0] == "" {
			mode[0] = "100644"
		}
		if mode[1] == "" {
			mode[1] = "100644"
		}
		if base := files[path][0]; base != nil {
			line["base"], line["base_mode"] = harness.Digest([]byte(*base)), mode[0]
		}
		if result := files[path][1]; result != nil {
			line["result"], line["result_mode"] = harness.Digest([]byte(*result)), mode[1]
		}
		encoded, err := json.Marshal(line)
		if err != nil {
			t.Fatal(err)
		}
		out.WriteString("reins-file: " + string(encoded) + "\n")
	}
	out.WriteString("\n" + body)
	return []byte(out.String())
}

func text(s string) *string { return &s }

func writeTree(t *testing.T, dir string, files map[string]string) {
	t.Helper()
	for path, content := range files {
		full := filepath.Join(dir, filepath.FromSlash(path))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

func parse(t *testing.T, content []byte) *reins.VerifiedDiff {
	t.Helper()
	diff, err := reins.ParseVerifiedDiff(content)
	if err != nil {
		t.Fatalf("%v\n%s", err, content)
	}
	return diff
}

// TestWholeFilePatchRoundTrip: the patch the controller computes, wrapped as the runtime would
// wrap it, applies to the base and yields exactly the proposed content, missing final line
// feeds and created files included.
func TestWholeFilePatchRoundTrip(t *testing.T) {
	base := map[string]string{
		"rust/src/lib.rs":  "fn a() {}\nfn b() {}\n",
		"rust/src/same.rs": "unchanged\n",
		"rust/src/tail.rs": "no final line feed",
		"rust/Cargo.toml":  "[package]\n",
	}
	proposed := []harness.ProposedFile{
		{Path: "rust/src/lib.rs", Content: "fn a() {}\nfn c() {}\nfn d() {}"},
		{Path: "rust/src/same.rs", Content: "unchanged\n"},
		{Path: "rust/src/tail.rs", Content: "now with one\n"},
		{Path: "rust/src/new.rs", Content: "pub fn new() {}\n"},
		{Path: "rust/src/empty.rs", Content: ""},
	}
	patch := harness.WholeFilePatch(base, proposed)
	if strings.Contains(patch, "same.rs") {
		t.Fatalf("an unchanged file is in the patch:\n%s", patch)
	}
	if !strings.Contains(patch, "--- /dev/null\n+++ b/rust/src/new.rs\n@@ -0,0 +1,1 @@\n+pub fn new() {}\n") ||
		!strings.Contains(patch, "+fn d() {}\n\\ No newline at end of file\n") ||
		!strings.Contains(patch, "-no final line feed\n\\ No newline at end of file\n+now with one\n") ||
		!strings.Contains(patch, "diff --git a/rust/src/empty.rs b/rust/src/empty.rs\nnew file mode 100644\n") {
		t.Fatalf("unexpected patch:\n%s", patch)
	}
	files := map[string][2]*string{}
	for _, file := range proposed {
		if old, ok := base[file.Path]; ok && old == file.Content {
			continue
		}
		var before *string
		if old, ok := base[file.Path]; ok {
			before = text(old)
		}
		files[file.Path] = [2]*string{before, text(file.Content)}
	}
	dir := t.TempDir()
	writeTree(t, dir, base)
	diff := parse(t, verified(t, patch, files, nil))
	if err := diff.ApplyTo(dir); err != nil {
		t.Fatalf("%v\n%s", err, patch)
	}
	if want := []string{"rust/src/empty.rs", "rust/src/lib.rs", "rust/src/new.rs", "rust/src/tail.rs"}; !reflect.DeepEqual(paths(diff), want) {
		t.Fatalf("written %v, want %v", paths(diff), want)
	}
	for _, file := range proposed {
		if got := readFile(t, filepath.Join(dir, filepath.FromSlash(file.Path))); string(got) != file.Content {
			t.Fatalf("%s is %q, want %q", file.Path, got, file.Content)
		}
	}
	if harness.WholeFilePatch(base, []harness.ProposedFile{{Path: "rust/src/same.rs", Content: "unchanged\n"}}) != "" {
		t.Fatal("a proposal without changes has a patch")
	}
}

// TestApplyDeletesAndSetsModes: deletions and the executable bit, with context lines and a hunk
// that leaves the start of the file alone.
func TestApplyDeletesAndSetsModes(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("file modes")
	}
	base := map[string]string{"gone.txt": "a\nb\n", "run.sh": "#!/bin/sh\necho one\necho two\n"}
	body := "diff --git a/gone.txt b/gone.txt\ndeleted file mode 100644\n--- a/gone.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-a\n-b\n" +
		"diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\n--- a/run.sh\n+++ b/run.sh\n@@ -2,2 +2,2 @@\n echo one\n-echo two\n+echo three\n"
	files := map[string][2]*string{
		"gone.txt": {text(base["gone.txt"]), nil},
		"run.sh":   {text(base["run.sh"]), text("#!/bin/sh\necho one\necho three\n")},
	}
	dir := t.TempDir()
	writeTree(t, dir, base)
	diff := parse(t, verified(t, body, files, map[string][2]string{"run.sh": {"100644", "100755"}}))
	if err := diff.ApplyTo(dir); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(paths(diff), []string{"gone.txt", "run.sh"}) {
		t.Fatalf("written %v", paths(diff))
	}
	if _, err := os.Stat(filepath.Join(dir, "gone.txt")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("gone.txt: %v", err)
	}
	info, err := os.Stat(filepath.Join(dir, "run.sh"))
	if err != nil || info.Mode().Perm() != 0o755 || string(readFile(t, filepath.Join(dir, "run.sh"))) != "#!/bin/sh\necho one\necho three\n" {
		t.Fatalf("run.sh: %v %v", info, err)
	}
}

// TestApplyRefusesAStaleBase: when any file differs from the diff's base nothing is written.
func TestApplyRefusesAStaleBase(t *testing.T) {
	base := map[string]string{"a.txt": "one\n", "b.txt": "two\n"}
	body := "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n" +
		"diff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n@@ -1,1 +1,1 @@\n-two\n+TWO\n"
	files := map[string][2]*string{"a.txt": {text("one\n"), text("ONE\n")}, "b.txt": {text("two\n"), text("TWO\n")}}
	content := verified(t, body, files, nil)
	for name, change := range map[string]func(dir string){
		"changed":  func(dir string) { writeTree(t, dir, map[string]string{"b.txt": "two!\n"}) },
		"missing":  func(dir string) { os.Remove(filepath.Join(dir, "b.txt")) },
		"existing": nil,
	} {
		t.Run(name, func(t *testing.T) {
			dir := t.TempDir()
			writeTree(t, dir, base)
			if change == nil {
				// A diff that creates a file that already exists.
				created := verified(t, "diff --git a/b.txt b/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/b.txt\n@@ -0,0 +1,1 @@\n+TWO\n",
					map[string][2]*string{"b.txt": {nil, text("TWO\n")}}, nil)
				checkStale(t, parse(t, created).ApplyTo(dir), "b.txt")
				return
			}
			change(dir)
			checkStale(t, parse(t, content).ApplyTo(dir), "b.txt")
			if got := string(readFile(t, filepath.Join(dir, "a.txt"))); got != "one\n" {
				t.Fatalf("a.txt was written: %q", got)
			}
		})
	}
}

// TestApplyRefusesWhatItDoesNotApply: escaping paths, .git, renames, binary patches without
// their index line, sections without a reins-file line, text without a header, results that
// do not have the stated digest, links that leave the directory, and directories that are
// links.
func TestApplyRefusesWhatItDoesNotApply(t *testing.T) {
	modify := func(path string) string {
		return "diff --git a/" + path + " b/" + path + "\n--- a/" + path + "\n+++ b/" + path + "\n@@ -1,1 +1,1 @@\n-x\n+y\n"
	}
	x, y := text("x\n"), text("y\n")
	parseErrors := map[string]struct {
		content []byte
		reason  string
	}{
		"escape":     {verified(t, modify("../x"), map[string][2]*string{"../x": {x, y}}, nil), "bad_path"},
		"absolute":   {verified(t, modify("/x"), map[string][2]*string{"/x": {x, y}}, nil), "bad_path"},
		"git":        {verified(t, modify(".git/config"), map[string][2]*string{".git/config": {x, y}}, nil), "bad_path"},
		"git case":   {verified(t, modify(".GIT/config"), map[string][2]*string{".GIT/config": {x, y}}, nil), "bad_path"},
		"rename":     {verified(t, "diff --git a/a b/b\n--- a/a\n+++ b/b\n", map[string][2]*string{"a": {x, y}}, nil), "bad_format"},
		"binary":     {verified(t, "diff --git a/a b/a\nGIT binary patch\nliteral 1\n", map[string][2]*string{"a": {x, y}}, nil), "bad_format"},
		"no section": {verified(t, modify("a"), map[string][2]*string{"a": {x, y}, "b": {x, y}}, nil), "bad_format"},
		"no header":  {[]byte(modify("a")), "bad_format"},
	}
	for name, tc := range parseErrors {
		if _, err := reins.ParseVerifiedDiff(tc.content); !refused(err, tc.reason) {
			t.Errorf("%s: %v, want validation_failed %s", name, err, tc.reason)
		}
	}

	dir := t.TempDir()
	writeTree(t, dir, map[string]string{"a": "x\n"})
	wrong := verified(t, modify("a"), map[string][2]*string{"a": {x, text("z\n")}}, nil)
	if err := parse(t, wrong).ApplyTo(dir); !refused(err, "digest_mismatch") {
		t.Fatalf("a wrong result digest: %v", err)
	}
	if got := string(readFile(t, filepath.Join(dir, "a"))); got != "x\n" {
		t.Fatalf("a was written: %q", got)
	}

	if runtime.GOOS != "windows" {
		escaping := verified(t, "diff --git a/out b/out\nnew file mode 120000\n--- /dev/null\n+++ b/out\n@@ -0,0 +1,1 @@\n+../../etc\n\\ No newline at end of file\n",
			map[string][2]*string{"out": {nil, text("../../etc")}}, map[string][2]string{"out": {"", "120000"}})
		if err := parse(t, escaping).ApplyTo(dir); !refused(err, "bad_path") {
			t.Fatalf("a link out of the directory: %v", err)
		}
		outside := t.TempDir()
		writeTree(t, outside, map[string]string{"a": "x\n"})
		if err := os.Symlink(outside, filepath.Join(dir, "linked")); err != nil {
			t.Fatal(err)
		}
		through := verified(t, modify("linked/a"), map[string][2]*string{"linked/a": {x, y}}, nil)
		if err := parse(t, through).ApplyTo(dir); !refused(err, "bad_path") {
			t.Fatalf("applied through a symbolic link: %v", err)
		}
		if got := string(readFile(t, filepath.Join(outside, "a"))); got != "x\n" {
			t.Fatalf("the file behind the link was written: %q", got)
		}
	}
}

// paths are the paths a diff changes, in order.
func paths(diff *reins.VerifiedDiff) []string {
	var out []string
	for _, file := range diff.Files {
		out = append(out, file.Path)
	}
	return out
}

// refused reports whether err is validation_failed with the data.reason.
func refused(err error, reason string) bool {
	var failure *reins.Error
	return errors.As(err, &failure) && failure.Code == reins.CodeValidationFailed && failure.DataString("reason") == reason
}

// checkStale checks that err is stale_revision naming exactly the paths.
func checkStale(t *testing.T, err error, paths ...string) {
	t.Helper()
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeStaleRevision {
		t.Fatalf("err %v, want stale_revision", err)
	}
	if got, _ := failure.Data["paths"].([]string); !reflect.DeepEqual(got, paths) || failure.DataString("expected") != "rev_base" {
		t.Fatalf("stale %v (expected %v), want %v", failure.Data["paths"], failure.Data["expected"], paths)
	}
}
