package harness

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
)

// VerifiedDiff is a diff produced by a Reins directory workspace: verification lines that
// state, per file, the digest it must have before and the digest it has after, followed by the
// diff in git's format (adapters/tools/README.md, "Verified diffs"). This host applies the text
// part of the format: files created, changed and deleted, executable bits, and missing line feeds
// at the end of a file. Symbolic links, binary patches, renames and copies are refused.
type VerifiedDiff struct {
	// BaseRevision and Revision are the workspace revisions the diff leads from and to.
	BaseRevision string
	Revision     string
	// Files are the verification lines, sorted by path.
	Files []VerifiedFile

	sections map[string]*section
}

// VerifiedFile is one verification line.
type VerifiedFile struct {
	Path string `json:"path"`
	// Base is the digest the file must have before; nil means it must not exist.
	Base *string `json:"base"`
	// Result is the digest it has after; nil means it is deleted.
	Result *string `json:"result"`
	// BaseMode and ResultMode are git modes ("100644", "100755"); nil where the file is absent.
	BaseMode   *string `json:"base_mode"`
	ResultMode *string `json:"result_mode"`
}

type section struct {
	path    string
	hunks   []hunk
	created bool
	deleted bool
}

type hunk struct {
	oldStart, oldCount int
	newCount           int
	lines              []hunkLine
}

type hunkLine struct {
	kind byte // ' ', '-' or '+'
	text []byte
}

// ErrStale is wrapped by ApplyTo's error when a file of the directory does not have the digest
// the diff was made from: nothing was written.
var ErrStale = errors.New("the directory is not at the diff's base")

// ParseVerifiedDiff parses a verified diff.
func ParseVerifiedDiff(text []byte) (*VerifiedDiff, error) {
	diff := &VerifiedDiff{sections: map[string]*section{}}
	lines := bytes.SplitAfter(text, []byte("\n"))
	if len(lines) > 0 && len(lines[len(lines)-1]) == 0 {
		lines = lines[:len(lines)-1]
	}
	i := 0
	next := func() []byte { return bytes.TrimSuffix(lines[i], []byte("\n")) }
	if len(lines) == 0 || !bytes.HasPrefix(next(), []byte("reins-diff: ")) {
		return nil, errors.New("not a verified diff: the first line is not reins-diff")
	}
	var head struct {
		Version      int     `json:"version"`
		BaseRevision *string `json:"base_revision"`
		Revision     *string `json:"revision"`
	}
	if err := strictJSON(bytes.TrimPrefix(next(), []byte("reins-diff: ")), &head); err != nil || head.Version != 1 {
		return nil, fmt.Errorf("not a verified diff of version 1: %v", err)
	}
	if head.BaseRevision != nil {
		diff.BaseRevision = *head.BaseRevision
	}
	if head.Revision != nil {
		diff.Revision = *head.Revision
	}
	i++
	seen := map[string]bool{}
	for ; i < len(lines) && bytes.HasPrefix(next(), []byte("reins-file: ")); i++ {
		var file VerifiedFile
		if err := strictJSON(bytes.TrimPrefix(next(), []byte("reins-file: ")), &file); err != nil {
			return nil, fmt.Errorf("a reins-file line does not parse: %v", err)
		}
		if err := checkRelative(file.Path); err != nil {
			return nil, err
		}
		if seen[file.Path] {
			return nil, fmt.Errorf("%s has two reins-file lines", file.Path)
		}
		seen[file.Path] = true
		for _, mode := range []*string{file.BaseMode, file.ResultMode} {
			if mode != nil && *mode != "100644" && *mode != "100755" {
				return nil, fmt.Errorf("%s has mode %s: this host applies regular files only", file.Path, *mode)
			}
		}
		if (file.Base == nil) != (file.BaseMode == nil) || (file.Result == nil) != (file.ResultMode == nil) || (file.Base == nil && file.Result == nil) {
			return nil, fmt.Errorf("the reins-file line of %s is inconsistent", file.Path)
		}
		diff.Files = append(diff.Files, file)
	}
	if len(diff.Files) == 0 {
		return nil, errors.New("the verified diff names no file")
	}
	var current *section
	for ; i < len(lines); i++ {
		line := next()
		switch {
		case len(line) == 0 && current == nil:
		case bytes.HasPrefix(line, []byte("diff --git ")):
			name, err := gitHeaderPath(string(line))
			if err != nil {
				return nil, err
			}
			if diff.sections[name] != nil || !seen[name] {
				return nil, fmt.Errorf("the diff section of %s is repeated or has no reins-file line", name)
			}
			current = &section{path: name}
			diff.sections[name] = current
		case current == nil:
			return nil, fmt.Errorf("unexpected line before the first diff section: %q", line)
		case bytes.HasPrefix(line, []byte("new file mode ")):
			current.created = true
		case bytes.HasPrefix(line, []byte("deleted file mode ")):
			current.deleted = true
		case bytes.HasPrefix(line, []byte("index ")), bytes.HasPrefix(line, []byte("old mode ")), bytes.HasPrefix(line, []byte("new mode ")):
		case bytes.HasPrefix(line, []byte("--- ")), bytes.HasPrefix(line, []byte("+++ ")):
			if err := checkSide(string(line[4:]), current.path); err != nil {
				return nil, err
			}
		case bytes.HasPrefix(line, []byte("@@ ")):
			h, consumed, err := parseHunk(lines[i:])
			if err != nil {
				return nil, fmt.Errorf("%s: %w", current.path, err)
			}
			current.hunks = append(current.hunks, h)
			i += consumed - 1
		default:
			return nil, fmt.Errorf("%s: this host does not apply %q", current.path, line)
		}
	}
	for _, file := range diff.Files {
		if diff.sections[file.Path] == nil {
			return nil, fmt.Errorf("%s has a reins-file line but no diff section", file.Path)
		}
	}
	return diff, nil
}

func strictJSON(data []byte, v any) error {
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	return decoder.Decode(v)
}

// checkRelative refuses paths that are not plain relative paths inside a directory.
func checkRelative(name string) error {
	if name == "" || strings.HasPrefix(name, "/") || strings.ContainsAny(name, "\\\x00") || path.Clean(name) != name ||
		name == ".." || strings.HasPrefix(name, "../") || name == ".git" || strings.HasPrefix(name, ".git/") {
		return fmt.Errorf("the diff names the path %q, which this host does not write", name)
	}
	return nil
}

func gitHeaderPath(line string) (string, error) {
	rest := strings.TrimPrefix(line, "diff --git ")
	if strings.HasPrefix(rest, `"`) {
		return "", fmt.Errorf("quoted paths are not supported by this host: %s", line)
	}
	if !strings.HasPrefix(rest, "a/") {
		return "", fmt.Errorf("unexpected diff header: %s", line)
	}
	// "a/<p> b/<p>": both halves name the same path, renames being refused.
	half := (len(rest) - 1) / 2
	if len(rest)%2 != 1 || rest[half] != ' ' || rest[:half] != "a/"+rest[half+3:] || rest[half+1:half+3] != "b/" {
		return "", fmt.Errorf("renames and copies are not supported by this host: %s", line)
	}
	return rest[2:half], nil
}

func checkSide(side, name string) error {
	if side == "/dev/null" || side == "a/"+name || side == "b/"+name {
		return nil
	}
	return fmt.Errorf("the diff section of %s names %s", name, side)
}

// parseHunk parses a hunk starting at its "@@" line and returns how many lines it used.
func parseHunk(lines [][]byte) (hunk, int, error) {
	header := string(bytes.TrimSuffix(lines[0], []byte("\n")))
	var h hunk
	fields := strings.Fields(header)
	if len(fields) < 4 || fields[0] != "@@" || fields[3] != "@@" || !strings.HasPrefix(fields[1], "-") || !strings.HasPrefix(fields[2], "+") {
		return h, 0, fmt.Errorf("bad hunk header %q", header)
	}
	var err error
	if h.oldStart, h.oldCount, err = hunkSpan(fields[1][1:]); err != nil {
		return h, 0, err
	}
	if _, h.newCount, err = hunkSpan(fields[2][1:]); err != nil {
		return h, 0, err
	}
	oldSeen, newSeen := 0, 0
	used := 1
	for used < len(lines) && (oldSeen < h.oldCount || newSeen < h.newCount || bytes.HasPrefix(lines[used], []byte("\\ "))) {
		line := lines[used]
		if bytes.HasPrefix(line, []byte("\\ ")) {
			if len(h.lines) == 0 {
				return h, 0, errors.New("a missing-newline marker before any line")
			}
			last := &h.lines[len(h.lines)-1]
			last.text = bytes.TrimSuffix(last.text, []byte("\n"))
			used++
			continue
		}
		if len(line) == 0 {
			return h, 0, errors.New("the hunk ends early")
		}
		kind := line[0]
		switch kind {
		case ' ':
			oldSeen++
			newSeen++
		case '-':
			oldSeen++
		case '+':
			newSeen++
		default:
			return h, 0, fmt.Errorf("unexpected line in a hunk: %q", line)
		}
		h.lines = append(h.lines, hunkLine{kind: kind, text: line[1:]})
		used++
	}
	if oldSeen != h.oldCount || newSeen != h.newCount {
		return h, 0, fmt.Errorf("the hunk %q has %d old and %d new lines", header, oldSeen, newSeen)
	}
	return h, used, nil
}

func hunkSpan(text string) (int, int, error) {
	start, count, found := strings.Cut(text, ",")
	if !found {
		count = "1"
	}
	s, err1 := strconv.Atoi(start)
	c, err2 := strconv.Atoi(count)
	if err1 != nil || err2 != nil || s < 0 || c < 0 {
		return 0, 0, fmt.Errorf("bad hunk range %q", text)
	}
	return s, c, nil
}

// Digest is the "sha256:<hex>" digest of content, as verification lines state it.
func Digest(content []byte) string {
	sum := sha256.Sum256(content)
	return "sha256:" + hex.EncodeToString(sum[:])
}

// ApplyTo applies the diff to dir, the way reins_tools::VerifiedDiff::apply_to does: every file
// must have its base digest first (ErrStale otherwise, and nothing is written), every result is
// computed in memory and checked against its result digest, and only then are files written
// (each to a temporary file beside it, then renamed) and deleted. Paths are confined to dir: a
// path through a symbolic link is refused. It returns the paths it changed.
func (d *VerifiedDiff) ApplyTo(dir string) ([]string, error) {
	root, err := filepath.Abs(dir)
	if err != nil {
		return nil, err
	}
	type change struct {
		file    VerifiedFile
		target  string
		content []byte
	}
	var changes []change
	for _, file := range d.Files {
		target, err := confined(root, file.Path)
		if err != nil {
			return nil, err
		}
		current, err := os.ReadFile(target)
		exists := err == nil
		if err != nil && !errors.Is(err, fs.ErrNotExist) {
			return nil, fmt.Errorf("%s: %w", file.Path, err)
		}
		switch {
		case file.Base == nil && exists:
			return nil, fmt.Errorf("%w: %s exists, the diff creates it", ErrStale, file.Path)
		case file.Base != nil && !exists:
			return nil, fmt.Errorf("%w: %s does not exist", ErrStale, file.Path)
		case file.Base != nil && Digest(current) != *file.Base:
			return nil, fmt.Errorf("%w: %s has the digest %s, the diff was made from %s", ErrStale, file.Path, Digest(current), *file.Base)
		}
		sec := d.sections[file.Path]
		if (file.Base == nil) != sec.created || (file.Result == nil) != sec.deleted {
			return nil, fmt.Errorf("%s: the diff section does not match its reins-file line", file.Path)
		}
		result, err := applyHunks(current, sec.hunks)
		if err != nil {
			return nil, fmt.Errorf("%s: %w", file.Path, err)
		}
		if file.Result == nil {
			if len(result) != 0 {
				return nil, fmt.Errorf("%s: the deletion leaves content", file.Path)
			}
		} else if Digest(result) != *file.Result {
			return nil, fmt.Errorf("%s: the result has the digest %s, the diff states %s", file.Path, Digest(result), *file.Result)
		}
		changes = append(changes, change{file: file, target: target, content: result})
	}
	var written []string
	for _, c := range changes {
		if c.file.Result == nil {
			if err := os.Remove(c.target); err != nil {
				return written, err
			}
			written = append(written, c.file.Path)
			continue
		}
		mode := fs.FileMode(0o644)
		if *c.file.ResultMode == "100755" {
			mode = 0o755
		}
		if err := writeAtomically(c.target, c.content, mode); err != nil {
			return written, err
		}
		written = append(written, c.file.Path)
	}
	sort.Strings(written)
	return written, nil
}

// confined is root/name, refusing a path whose directories are symbolic links or not
// directories.
func confined(root, name string) (string, error) {
	parts := strings.Split(name, "/")
	at := root
	for _, part := range parts[:len(parts)-1] {
		at = filepath.Join(at, part)
		info, err := os.Lstat(at)
		if errors.Is(err, fs.ErrNotExist) {
			break
		}
		if err != nil {
			return "", err
		}
		if !info.IsDir() {
			return "", fmt.Errorf("%s: %s is not a directory", name, at)
		}
	}
	target := filepath.Join(root, filepath.FromSlash(name))
	if info, err := os.Lstat(target); err == nil && !info.Mode().IsRegular() {
		return "", fmt.Errorf("%s is not a regular file", name)
	}
	return target, nil
}

func applyHunks(content []byte, hunks []hunk) ([]byte, error) {
	old := bytes.SplitAfter(content, []byte("\n"))
	if len(old) > 0 && len(old[len(old)-1]) == 0 {
		old = old[:len(old)-1]
	}
	var out []byte
	at := 0 // lines of old already handled
	for _, h := range hunks {
		start := h.oldStart - 1
		if h.oldCount == 0 {
			start = h.oldStart
		}
		if start < at || start > len(old) {
			return nil, fmt.Errorf("a hunk at line %d does not fit the file", h.oldStart)
		}
		for ; at < start; at++ {
			out = append(out, old[at]...)
		}
		for _, line := range h.lines {
			switch line.kind {
			case ' ', '-':
				if at >= len(old) || !bytes.Equal(old[at], line.text) {
					return nil, fmt.Errorf("the hunk at line %d does not match the file", h.oldStart)
				}
				if line.kind == ' ' {
					out = append(out, line.text...)
				}
				at++
			case '+':
				out = append(out, line.text...)
			}
		}
	}
	for ; at < len(old); at++ {
		out = append(out, old[at]...)
	}
	return out, nil
}

func writeAtomically(target string, content []byte, mode fs.FileMode) error {
	if err := os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
		return err
	}
	temporary, err := os.CreateTemp(filepath.Dir(target), ".port-*")
	if err != nil {
		return err
	}
	defer os.Remove(temporary.Name())
	if _, err := temporary.Write(content); err != nil {
		temporary.Close()
		return err
	}
	if err := temporary.Chmod(mode); err != nil {
		temporary.Close()
		return err
	}
	if err := temporary.Close(); err != nil {
		return err
	}
	return os.Rename(temporary.Name(), target)
}
