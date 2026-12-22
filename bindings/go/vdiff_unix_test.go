//go:build unix

package reins_test

// Verified diffs that meet a file that only Unix has: a named pipe.

import (
	"path/filepath"
	"reflect"
	"syscall"
	"testing"
)

// A named pipe at a path of the diff is not_regular, and it is never opened (opening it would
// block).
func TestVerifiedDiffRefusesANamedPipe(t *testing.T) {
	root := t.TempDir()
	if err := syscall.Mkfifo(filepath.Join(root, "pipe"), 0o644); err != nil {
		t.Skip("no named pipes here:", err)
	}
	before := readVdiffTree(t, root)
	diff := mustParse(t, buildDiff(t, []diffLine{{path: "pipe", base: text("x\n"), result: text("y\n")}},
		"diff --git a/pipe b/pipe\n--- a/pipe\n+++ b/pipe\n@@ -1,1 +1,1 @@\n-x\n+y\n"))
	checkVdiffError(t, diff.ApplyTo(root), "validation_failed", map[string]any{"stage": "input", "reason": "not_regular", "file": "pipe"})
	if !reflect.DeepEqual(readVdiffTree(t, root), before) {
		t.Fatal("the directory changed")
	}
}
