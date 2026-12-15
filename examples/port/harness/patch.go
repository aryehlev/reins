package harness

import (
	"fmt"
	"sort"
	"strings"
)

// ProposedFile is a file the editor proposes: its workspace-relative path and its complete new
// content.
type ProposedFile struct {
	Path    string `json:"path"`
	Content string `json:"content"`
}

// WholeFilePatch is the unified diff, in git's format, that turns each base file into its
// proposed content: one hunk that removes every old line and adds every new one. Files absent
// from base are created. Files whose content does not change are left out; the result is ""
// when nothing changes. Paths must already be checked.
//
// Writing whole files keeps the patch exact whatever the editor produced: a model states the
// content it wants, and the controller, which knows the base content from workspace.read,
// computes the diff. workspace.apply_patch then binds the change to the base hashes.
func WholeFilePatch(base map[string]string, files []ProposedFile) string {
	sorted := append([]ProposedFile(nil), files...)
	sort.Slice(sorted, func(i, j int) bool { return sorted[i].Path < sorted[j].Path })
	var out strings.Builder
	for _, file := range sorted {
		old, exists := base[file.Path]
		if exists && old == file.Content {
			continue
		}
		fmt.Fprintf(&out, "diff --git a/%s b/%s\n", file.Path, file.Path)
		if !exists {
			out.WriteString("new file mode 100644\n")
			if file.Content == "" {
				continue
			}
			fmt.Fprintf(&out, "--- /dev/null\n+++ b/%s\n", file.Path)
		} else {
			fmt.Fprintf(&out, "--- a/%s\n+++ b/%s\n", file.Path, file.Path)
		}
		oldLines, newLines := splitLines(old), splitLines(file.Content)
		fmt.Fprintf(&out, "@@ -%s +%s @@\n", hunkRange(len(oldLines)), hunkRange(len(newLines)))
		writeLines(&out, '-', oldLines)
		writeLines(&out, '+', newLines)
	}
	return out.String()
}

// splitLines splits text into lines, each with its line feed except perhaps the last.
func splitLines(text string) []string {
	if text == "" {
		return nil
	}
	lines := strings.SplitAfter(text, "\n")
	if lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	return lines
}

func hunkRange(count int) string {
	if count == 0 {
		return "0,0"
	}
	return fmt.Sprintf("1,%d", count)
}

func writeLines(out *strings.Builder, mark byte, lines []string) {
	for _, line := range lines {
		out.WriteByte(mark)
		out.WriteString(line)
		if !strings.HasSuffix(line, "\n") {
			out.WriteString("\n\\ No newline at end of file\n")
		}
	}
}
