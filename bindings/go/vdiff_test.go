package reins_test

// Verified diffs that are malformed, that name .git in any disguise, or that meet links and large files;
// and reading one from a run.

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// diffLine is one reins-file line of a diff a test builds: contents (nil where absent) and modes.
type diffLine struct {
	path                 string
	base, result         *string
	baseMode, resultMode string
}

func text(s string) *string { return &s }

// buildDiff is a verified diff from rev_a to rev_b with the lines (in the order given) and body.
func buildDiff(t *testing.T, lines []diffLine, body string) []byte {
	t.Helper()
	var out strings.Builder
	out.WriteString(`reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}` + "\n")
	for _, line := range lines {
		member := map[string]any{"path": line.path, "base": nil, "base_mode": nil, "result": nil, "result_mode": nil}
		mode := func(m string) string {
			if m == "" {
				return reins.ModeFile
			}
			return m
		}
		if line.base != nil {
			member["base"], member["base_mode"] = sha256Digest([]byte(*line.base)), mode(line.baseMode)
		}
		if line.result != nil {
			member["result"], member["result_mode"] = sha256Digest([]byte(*line.result)), mode(line.resultMode)
		}
		encoded, err := json.Marshal(member)
		if err != nil {
			t.Fatal(err)
		}
		out.WriteString("reins-file: " + string(encoded) + "\n")
	}
	out.WriteString("\n" + body)
	return []byte(out.String())
}

// createText is the section that creates path with one line.
func createText(path, line string) string {
	return "diff --git a/" + path + " b/" + path + "\nnew file mode 100644\n--- /dev/null\n+++ b/" + path +
		"\n@@ -0,0 +1,1 @@\n+" + line + "\n"
}

func mustParse(t *testing.T, content []byte) *reins.VerifiedDiff {
	t.Helper()
	diff, err := reins.ParseVerifiedDiff(content)
	if err != nil {
		t.Fatalf("%v\n%s", err, content)
	}
	return diff
}

// Refusals the fixtures do not spell out: a literal over the 1 GiB bound (refused from its
// header, before anything is decoded), base85 lines with a length character out of range or the
// wrong length, and a verification line with an unpaired surrogate escape.
func TestVerifiedDiffMalformedInputs(t *testing.T) {
	zeros := strings.Repeat("0", 40)
	binary := func(literal string) []byte {
		return buildDiff(t, []diffLine{{path: "big.bin", result: text("x")}},
			"diff --git a/big.bin b/big.bin\nnew file mode 100644\nindex "+zeros+".."+zeros+"\nGIT binary patch\n"+literal)
	}
	valid := buildDiff(t, []diffLine{{path: "a.txt", result: text("x\n")}}, createText("a.txt", "x"))
	mustParse(t, valid)
	header := func(object string) []byte {
		_, rest, _ := strings.Cut(string(valid), "\n")
		return []byte("reins-diff: " + object + "\n" + rest)
	}
	cases := map[string][]byte{
		"a literal over 1 GiB":              binary("literal 1073741825\nAzzzzz\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
		"a length character out of range":   binary("literal 1\n0cmV+b\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
		"a base85 line of the wrong length": binary("literal 1\nAcmV+b0R\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
		"an unpaired surrogate escape": []byte(`reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}` + "\n" +
			`reins-file: {"base":null,"base_mode":null,"path":"\ud800.txt","result":"` + sha256Digest([]byte("x\n")) + `","result_mode":"100644"}` +
			"\n\n" + createText("\uFFFD.txt", "x")),
		// Refused at step 1, before step 2 would see a ".." segment: a path that is not Unicode
		// text is not reported as data.file.
		"an unpaired surrogate escape in a path step 2 refuses": []byte(`reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}` + "\n" +
			`reins-file: {"base":null,"base_mode":null,"path":"\ud800/../x","result":"` + sha256Digest([]byte("x\n")) + `","result_mode":"100644"}` +
			"\n\n" + createText("x", "x")),
		"a version written as 1.0": header(`{"base_revision":"rev_a","revision":"rev_b","version":1.0}`),
		"a repeated member":        header(`{"base_revision":"rev_a","revision":"rev_b","version":1,"version":1}`),
		"not UTF-8":                header("{\"base_revision\":\"rev_\xff\",\"revision\":\"rev_b\",\"version\":1}"),
	}
	for name, content := range cases {
		t.Run(name, func(t *testing.T) {
			_, err := reins.ParseVerifiedDiff(content)
			checkVdiffError(t, err, "validation_failed", map[string]any{"stage": "input", "reason": "bad_format"})
		})
	}
	// The same diff with a paired escape parses.
	paired := []byte(`reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}` + "\n" +
		`reins-file: {"base":null,"base_mode":null,"path":"\ud83d\ude00.txt","result":"` + sha256Digest([]byte("x\n")) + `","result_mode":"100644"}` +
		"\n\n" + createText("\U0001F600.txt", "x"))
	mustParse(t, paired)
}

// Section 5.6 refuses control characters, line and paragraph separators and backslashes in a
// path, not the other format characters: a path with U+202E applies.
func TestVerifiedDiffAcceptsFormatCharactersInPaths(t *testing.T) {
	path := "abc\u202Etxt.exe"
	root := t.TempDir()
	if err := mustParse(t, buildDiff(t, []diffLine{{path: path, result: text("x\n")}}, createText(path, "x"))).ApplyTo(root); err != nil {
		t.Fatal(err)
	}
	if got := readVdiffTree(t, root); !reflect.DeepEqual(got, map[string]vdiffNode{path: {"file", "x\n"}}) {
		t.Fatalf("%v", got)
	}
}

// The root may be a symbolic link (resolved once); a link inside it, even a loop, is never
// followed, and a path beneath one is refused.
func TestVerifiedDiffLinksAroundTheRoot(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("symbolic links")
	}
	real := t.TempDir()
	linked := filepath.Join(t.TempDir(), "linked")
	if err := os.Symlink(real, linked); err != nil {
		t.Fatal(err)
	}
	if err := mustParse(t, buildDiff(t, []diffLine{{path: "a.txt", result: text("x\n")}}, createText("a.txt", "x"))).ApplyTo(linked); err != nil {
		t.Fatal(err)
	}
	if got := readVdiffTree(t, real); !reflect.DeepEqual(got, map[string]vdiffNode{"a.txt": {"file", "x\n"}}) {
		t.Fatalf("through a linked root: %v", got)
	}

	if err := os.Symlink("loop", filepath.Join(real, "loop")); err != nil {
		t.Fatal(err)
	}
	through := mustParse(t, buildDiff(t, []diffLine{{path: "loop/x", result: text("x\n")}}, createText("loop/x", "x")))
	checkVdiffError(t, through.ApplyTo(real), "validation_failed", map[string]any{"reason": "bad_path", "file": "loop/x"})
	// The loop itself is a link whose target can change.
	retarget := mustParse(t, buildDiff(t, []diffLine{{path: "loop", base: text("loop"), baseMode: reins.ModeLink, result: text("a.txt"), resultMode: reins.ModeLink}},
		"diff --git a/loop b/loop\n--- a/loop\n+++ b/loop\n@@ -1,1 +1,1 @@\n-loop\n\\ No newline at end of file\n+a.txt\n\\ No newline at end of file\n"))
	if err := retarget.ApplyTo(real); err != nil {
		t.Fatal(err)
	}
	if got := readVdiffTree(t, real); !reflect.DeepEqual(got, map[string]vdiffNode{"a.txt": {"file", "x\n"}, "loop": {"link", "a.txt"}}) {
		t.Fatalf("%v", got)
	}
}

// A file larger than MaxVerifiedFile at a path of the diff is refused from its size, before it
// is read.
func TestVerifiedDiffRefusesAFileOverTheBound(t *testing.T) {
	root := t.TempDir()
	big := filepath.Join(root, "big.txt")
	if err := os.WriteFile(big, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Truncate(big, reins.MaxVerifiedFile+1); err != nil {
		t.Skip("no sparse file here:", err)
	}
	diff := mustParse(t, buildDiff(t, []diffLine{{path: "big.txt", base: text("x\n")}},
		"diff --git a/big.txt b/big.txt\ndeleted file mode 100644\n--- a/big.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-x\n"))
	checkVdiffError(t, diff.ApplyTo(root), "validation_failed",
		map[string]any{"reason": "too_large", "file": "big.txt", "limit": reins.MaxVerifiedFile, "size": reins.MaxVerifiedFile + 1})
}

// Run.VerifiedDiff reads a result's diff, checks it against its reference and parses it.
func TestRunVerifiedDiff(t *testing.T) {
	content := buildDiff(t, []diffLine{{path: "a.txt", result: text("x\n")}}, createText("a.txt", "x"))
	size := int64(len(content))
	good := reins.DiffRef{Ref: "diff_1", Workspace: "ws_1", BaseRevision: "rev_a", Revision: "rev_b", Bytes: &size, Digest: sha256Digest(content)}
	wrongDigest, wrongRevision := good, good
	wrongDigest.Digest = sha256Digest([]byte("other"))
	wrongRevision.Revision = "rev_c"
	cases := []struct {
		name   string
		ref    reins.DiffRef
		reason string
	}{
		{"the diff of its reference", good, ""},
		{"a digest that differs", wrongDigest, "digest_mismatch"},
		{"revisions that differ", wrongRevision, "bad_format"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			client, fake := attachWire(t, reins.Options{})
			run := &reins.Run{ID: "r1", Client: client}
			type outcome struct {
				diff *reins.VerifiedDiff
				err  error
			}
			done := make(chan outcome, 1)
			go func() {
				diff, err := run.VerifiedDiff(timeout(t), tc.ref)
				done <- outcome{diff, err}
			}()
			request, _ := fake.await(0, 5*time.Second, op("artifact"))
			fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{
				"artifact": map[string]any{"ref": "diff_1", "kind": "diff", "bytes": len(content), "digest": sha256Digest(content)},
				"offset":   0, "next": len(content), "eof": true, "encoding": "utf8", "content": string(content)}})
			var got outcome
			select {
			case got = <-done:
			case <-time.After(10 * time.Second):
				t.Fatal("VerifiedDiff did not return")
			}
			if tc.reason == "" {
				if got.err != nil || len(got.diff.Files) != 1 || got.diff.Files[0].Path != "a.txt" {
					t.Fatalf("%+v %v", got.diff, got.err)
				}
				return
			}
			checkVdiffError(t, got.err, "validation_failed", map[string]any{"reason": tc.reason, "ref": "diff_1"})
		})
	}
}

// createLink is the section that creates a link at path whose target is target.
func createLink(path, target string) string {
	return "diff --git a/" + path + " b/" + path + "\nnew file mode 120000\n--- /dev/null\n+++ b/" + path +
		"\n@@ -0,0 +1,1 @@\n+" + target + "\n\\ No newline at end of file\n"
}

// A segment that NTFS or HFS+ reads as .git (an 8.3 short name, an ignorable code point, a
// trailing dot or space, an alternate data stream) is refused like .git, on every platform, as
// a path (step 2) and inside a link's target (step 8), as reins-tools refuses it; names that
// only look alike apply. Revert check: with the ASCII-only .git comparison, GIT~1/hooks/pre-commit
// and the other aliases apply.
func TestVerifiedDiffRefusesGitAliases(t *testing.T) {
	for _, path := range []string{
		"GIT~1/hooks/pre-commit", "sub/git~12/config", ".g\u200cit/hooks/pre-commit", ".\ufeffgit/config",
		"\u206a.GiT\u202e/config", ".git./hooks/x", ".git. ./x", ".git:stream/x", ".GIT::$INDEX_ALLOCATION/x",
	} {
		t.Run("path "+path, func(t *testing.T) {
			_, err := reins.ParseVerifiedDiff(buildDiff(t, []diffLine{{path: path, result: text("evil\n")}}, createText(path, "evil")))
			checkVdiffError(t, err, "validation_failed", map[string]any{"stage": "input", "reason": "bad_path", "file": path})
		})
	}
	if runtime.GOOS == "windows" {
		return // no links there
	}
	for _, target := range []string{"GIT~1/hooks", "x/../.g\u200dit/config", ".git./config", "sub/.Git:x/y", "git~3"} {
		t.Run("link "+target, func(t *testing.T) {
			root := t.TempDir()
			diff := mustParse(t, buildDiff(t, []diffLine{{path: "l", result: text(target), resultMode: reins.ModeLink}}, createLink("l", target)))
			checkVdiffError(t, diff.ApplyTo(root), "validation_failed", map[string]any{"stage": "input", "reason": "bad_path", "file": "l"})
			if got := readVdiffTree(t, root); len(got) != 0 {
				t.Fatalf("the directory changed: %v", got)
			}
		})
	}
	for _, path := range []string{".github/x", "git~a/x", "git~/x", "x.git/y", "git~1x/y", ".gitignore", "ab:.git/x", "git/x"} {
		t.Run("applies "+path, func(t *testing.T) {
			root := t.TempDir()
			err := mustParse(t, buildDiff(t, []diffLine{{path: path, result: text("x\n")}}, createText(path, "x"))).ApplyTo(root)
			if runtime.GOOS == "windows" && strings.Contains(path, ":") {
				checkVdiffError(t, err, "validation_failed", map[string]any{"stage": "input", "reason": "windows_name", "file": path})
			} else if err != nil {
				t.Fatal(err)
			}
		})
	}
}

// A link target with a NUL byte cannot be written: step 8 refuses it as bad_path with data.file,
// a protocol error like every other refusal, and nothing is written. Revert check: without the
// NUL rule the error is the *os.LinkError of the symlink call.
func TestVerifiedDiffRefusesANulInALinkTarget(t *testing.T) {
	root := t.TempDir()
	target := "a\x00b"
	diff := mustParse(t, buildDiff(t, []diffLine{{path: "l", result: text(target), resultMode: reins.ModeLink}}, createLink("l", target)))
	data := map[string]any{"stage": "input", "reason": "bad_path", "file": "l"}
	checkVdiffError(t, diff.Check(root), "validation_failed", data)
	checkVdiffError(t, diff.ApplyTo(root), "validation_failed", data)
	if got := readVdiffTree(t, root); len(got) != 0 {
		t.Fatalf("the directory changed: %v", got)
	}
}
