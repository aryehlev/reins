package reins

// Verified diffs when writing fails or another process interferes, simulated from inside the package, and
// the rules of Windows on every system.

import (
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"sort"
	"strings"
	"testing"
)

// internalDiff builds a verified diff from rev_a to rev_b: lines are {path, base, result, base
// mode, result mode} with contents ("" mode means 100644, nil content means absent).
func internalDiff(t *testing.T, files [][5]*string, body string) *VerifiedDiff {
	t.Helper()
	var out strings.Builder
	out.WriteString(`reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}` + "\n")
	for _, f := range files {
		line := map[string]any{"path": *f[0], "base": nil, "base_mode": nil, "result": nil, "result_mode": nil}
		mode := func(m *string) string {
			if m == nil {
				return ModeFile
			}
			return *m
		}
		if f[1] != nil {
			line["base"], line["base_mode"] = digestOf([]byte(*f[1])), mode(f[3])
		}
		if f[2] != nil {
			line["result"], line["result_mode"] = digestOf([]byte(*f[2])), mode(f[4])
		}
		encoded, _ := json.Marshal(line)
		out.WriteString("reins-file: " + string(encoded) + "\n")
	}
	out.WriteString("\n" + body)
	diff, err := ParseVerifiedDiff([]byte(out.String()))
	if err != nil {
		t.Fatalf("%v\n%s", err, out.String())
	}
	return diff
}

func s(value string) *string { return &value }

// snapshot is every entry under root: directories as "dir", files as their content, links as
// "-> target".
func snapshot(t *testing.T, root string) map[string]string {
	t.Helper()
	entries := map[string]string{}
	err := filepath.WalkDir(root, func(path string, entry fs.DirEntry, err error) error {
		if err != nil || path == root {
			return err
		}
		relative, _ := filepath.Rel(root, path)
		relative = filepath.ToSlash(relative)
		switch info, _ := entry.Info(); {
		case entry.IsDir():
			entries[relative] = "dir"
		case info.Mode()&fs.ModeSymlink != 0:
			target, _ := os.Readlink(path)
			entries[relative] = "-> " + target
		default:
			content, _ := os.ReadFile(path)
			entries[relative] = string(content)
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	return entries
}

// The crash coverage of the applier's writes: an application interrupted at each of its writes
// (a directory, a temporary, a rename, a deletion) leaves no temporary behind; when nothing was
// renamed yet the directory is exactly as it was and the diff applies afterwards, otherwise
// Check and a new application report stale_revision naming exactly the paths already written,
// and write nothing.
func TestVerifiedDiffInterruptedAtEachWrite(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("symbolic links")
	}
	link := ModeLink
	diff := internalDiff(t, [][5]*string{
		{s("a.txt"), s("one\n"), s("ONE\n"), nil, nil},
		{s("gone.txt"), s("bye\n"), nil, nil, nil},
		{s("new/deeper/b.txt"), nil, s("b\n"), nil, nil},
		{s("to.link"), nil, s("a.txt"), nil, &link},
	}, "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n"+
		"diff --git a/gone.txt b/gone.txt\ndeleted file mode 100644\n--- a/gone.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-bye\n"+
		"diff --git a/new/deeper/b.txt b/new/deeper/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new/deeper/b.txt\n@@ -0,0 +1,1 @@\n+b\n"+
		"diff --git a/to.link b/to.link\nnew file mode 120000\n--- /dev/null\n+++ b/to.link\n@@ -0,0 +1,1 @@\n+a.txt\n\\ No newline at end of file\n")
	fresh := func(t *testing.T) string {
		root := t.TempDir()
		for name, content := range map[string]string{"a.txt": "one\n", "gone.txt": "bye\n"} {
			if err := os.WriteFile(filepath.Join(root, name), []byte(content), 0o644); err != nil {
				t.Fatal(err)
			}
		}
		return root
	}
	var writes []string
	vdiffWriteHook = func(kind, path string) error { writes = append(writes, kind); return nil }
	defer func() { vdiffWriteHook = nil }()
	if err := diff.ApplyTo(fresh(t)); err != nil {
		t.Fatal(err)
	}
	vdiffWriteHook = nil
	// 2 directories, 3 temporaries, 3 renames, 1 deletion.
	if want := []string{"temporary", "mkdir", "mkdir", "temporary", "temporary", "rename", "rename", "rename", "remove"}; !reflect.DeepEqual(writes, want) {
		t.Fatalf("writes %v, want %v", writes, want)
	}
	// renamedAfter[k]: the paths written once the k writes before the failing one are done.
	written := func(k int) []string {
		var paths []string
		renames := 0
		for _, kind := range writes[:k] {
			if kind == "rename" {
				renames++
			}
		}
		order := []string{"a.txt", "new/deeper/b.txt", "to.link"}
		paths = append(paths, order[:renames]...)
		if k > 8 {
			paths = append(paths, "gone.txt")
		}
		sort.Strings(paths)
		return paths
	}
	for k := range writes {
		t.Run(writes[k]+"-"+string(rune('0'+k)), func(t *testing.T) {
			root := fresh(t)
			original := snapshot(t, root)
			calls := 0
			failure := errors.New("interrupted")
			vdiffWriteHook = func(kind, path string) error {
				calls++
				if calls == k+1 {
					return failure
				}
				return nil
			}
			err := diff.ApplyTo(root)
			vdiffWriteHook = nil
			if !errors.Is(err, failure) {
				t.Fatalf("got %v", err)
			}
			for path := range snapshot(t, root) {
				if strings.Contains(path, vdiffTempPrefix) {
					t.Fatalf("a temporary is left: %s", path)
				}
			}
			paths := written(k)
			if len(paths) == 0 {
				if got := snapshot(t, root); !reflect.DeepEqual(got, original) {
					t.Fatalf("nothing was renamed, yet the directory changed:\n got %v\nwant %v", got, original)
				}
				if err := diff.ApplyTo(root); err != nil {
					t.Fatalf("the diff does not apply after an interruption before any rename: %v", err)
				}
				return
			}
			before := snapshot(t, root)
			for _, check := range []error{diff.Check(root), diff.ApplyTo(root)} {
				var failure *Error
				if !errors.As(check, &failure) || failure.Code != CodeStaleRevision {
					t.Fatalf("got %v, want stale_revision", check)
				}
				if got := failure.Data["paths"].([]string); !reflect.DeepEqual(got, paths) || failure.Data["expected"] != "rev_a" {
					t.Fatalf("stale %v (expected %v), want %v", got, failure.Data["expected"], paths)
				}
			}
			if got := snapshot(t, root); !reflect.DeepEqual(got, before) {
				t.Fatal("a refused application changed the directory")
			}
		})
	}
}

// On Windows the applier creates no symbolic links and refuses names Windows cannot hold, before
// anything is written; the rules are exercised here on every platform.
func TestVerifiedDiffWindowsRules(t *testing.T) {
	defer func(previous bool) { vdiffWindows = previous }(vdiffWindows)
	link := ModeLink
	withLink := internalDiff(t, [][5]*string{
		{s("a.txt"), nil, s("a\n"), nil, nil},
		{s("b.link"), nil, s("a.txt"), nil, &link},
	}, "diff --git a/a.txt b/a.txt\nnew file mode 100644\n--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1,1 @@\n+a\n"+
		"diff --git a/b.link b/b.link\nnew file mode 120000\n--- /dev/null\n+++ b/b.link\n@@ -0,0 +1,1 @@\n+a.txt\n\\ No newline at end of file\n")
	create := func(path string) *VerifiedDiff {
		return internalDiff(t, [][5]*string{{s(path), nil, s("x\n"), nil, nil}},
			"diff --git a/"+path+" b/"+path+"\nnew file mode 100644\n--- /dev/null\n+++ b/"+path+"\n@@ -0,0 +1,1 @@\n+x\n")
	}
	vdiffWindows = true
	root := t.TempDir()
	err := withLink.ApplyTo(root)
	var failure *Error
	if !errors.As(err, &failure) || failure.Code != CodeValidationFailed || failure.Data["reason"] != ReasonLinksUnsupported || failure.Data["file"] != "b.link" {
		t.Fatalf("got %v", err)
	}
	if got := snapshot(t, root); len(got) != 0 {
		t.Fatalf("a refused diff wrote %v", got)
	}
	for _, path := range []string{"aux.c", "dir/COM1", "LPT³.txt", "a/b:c", "q?.txt", "trailing.", "con .txt"} {
		err := create(path).ApplyTo(root)
		if !errors.As(err, &failure) || failure.Data["reason"] != ReasonWindowsName || failure.Data["file"] != path {
			t.Fatalf("%s: got %v", path, err)
		}
	}
	if err := create("aux1.c").ApplyTo(root); err != nil {
		t.Fatalf("aux1.c is a valid Windows name: %v", err)
	}
	vdiffWindows = false
	if runtime.GOOS != "windows" {
		for _, path := range []string{"aux.c", "a/b:c"} {
			if err := create(path).ApplyTo(root); err != nil {
				t.Fatalf("%s is a valid name off Windows: %v", path, err)
			}
		}
		if err := withLink.ApplyTo(t.TempDir()); err != nil {
			t.Fatal(err)
		}
	}
}

// A directory of the diff replaced by a symbolic link to a directory outside the root while the
// diff is written (by another process, here by the write hook just before each kind of write)
// is refused with bad_path at that write: nothing is created, renamed or deleted outside the
// root. Revert check: without vdiffChain the file lands (or is deleted) outside the root.
func TestVerifiedDiffWriteRechecksTheDirectories(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("symbolic links")
	}
	modify := internalDiff(t, [][5]*string{{s("src/a.txt"), s("one\n"), s("ONE\n"), nil, nil}},
		"diff --git a/src/a.txt b/src/a.txt\n--- a/src/a.txt\n+++ b/src/a.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n")
	create := internalDiff(t, [][5]*string{{s("src/new/b.txt"), nil, s("b\n"), nil, nil}},
		"diff --git a/src/new/b.txt b/src/new/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/src/new/b.txt\n@@ -0,0 +1,1 @@\n+b\n")
	remove := internalDiff(t, [][5]*string{{s("src/gone.txt"), s("bye\n"), nil, nil, nil}},
		"diff --git a/src/gone.txt b/src/gone.txt\ndeleted file mode 100644\n--- a/src/gone.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-bye\n")
	for _, c := range []struct {
		kind string
		diff *VerifiedDiff
		file string
	}{
		{"mkdir", create, "src/new/b.txt"},
		{"temporary", modify, "src/a.txt"},
		{"temporary", create, "src/new/b.txt"},
		{"rename", modify, "src/a.txt"},
		{"rename", create, "src/new/b.txt"},
		{"remove", remove, "src/gone.txt"},
	} {
		t.Run(c.kind+" "+c.file, func(t *testing.T) {
			root, outside := t.TempDir(), t.TempDir()
			src := filepath.Join(root, "src")
			if err := os.Mkdir(src, 0o755); err != nil {
				t.Fatal(err)
			}
			for name, content := range map[string]string{"a.txt": "one\n", "gone.txt": "bye\n"} {
				if err := os.WriteFile(filepath.Join(src, name), []byte(content), 0o644); err != nil {
					t.Fatal(err)
				}
			}
			moved := filepath.Join(outside, "moved")
			swapped := false
			vdiffWriteHook = func(kind, _ string) error {
				if kind == c.kind && !swapped {
					swapped = true
					if err := os.Rename(src, moved); err != nil {
						return err
					}
					return os.Symlink(moved, src)
				}
				return nil
			}
			defer func() { vdiffWriteHook = nil }()
			err := c.diff.ApplyTo(root)
			vdiffWriteHook = nil
			if !swapped {
				t.Fatalf("no %s write", c.kind)
			}
			// Outside the root: the directory as it was moved there, untouched.
			if got, want := snapshot(t, outside), map[string]string{"moved": "dir", "moved/a.txt": "one\n", "moved/gone.txt": "bye\n"}; !reflect.DeepEqual(got, want) {
				t.Fatalf("outside the root (error %v):\n got %v\nwant %v", err, got, want)
			}
			var failure *Error
			if !errors.As(err, &failure) || failure.Code != CodeValidationFailed ||
				failure.Data["reason"] != ReasonBadPath || failure.Data["file"] != c.file {
				t.Fatalf("got %v, want validation_failed bad_path for %s", err, c.file)
			}
		})
	}
}
