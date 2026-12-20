package reins

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"hash/adler32"
	"io"
	"io/fs"
	"math"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"unicode"
	"unicode/utf8"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// Verified diffs (protocol section 5.6): a diff artifact whose first line starts with
// "reins-diff: " states the digest and mode of every path it changes before and after, so that
// a host can apply it to a copy of the workspace's origin and know that it got exactly the
// content of the run, or nothing.

// MaxVerifiedLiteral is the largest binary literal of a verified diff, in bytes (section 5.6,
// format rule 5).
const MaxVerifiedLiteral = 1 << 30

// MaxVerifiedFile is the largest file ApplyTo and Check read at a path the diff names, in
// bytes: the bound of a binary literal. A larger file is refused with validation_failed,
// data.reason "too_large", data.file, data.limit and data.size.
const MaxVerifiedFile = MaxVerifiedLiteral

// The modes of a verified diff.
const (
	ModeFile       = "100644"
	ModeExecutable = "100755"
	ModeLink       = "120000"
)

// The data.reason values of the refusals of a verified diff (section 4.3).
const (
	ReasonBadFormat      = "bad_format"
	ReasonBadPath        = "bad_path"
	ReasonNotRegular     = "not_regular"
	ReasonDigestMismatch = "digest_mismatch"
	// ReasonLinksUnsupported refuses, on Windows, a diff that would create a symbolic link,
	// before anything is written.
	ReasonLinksUnsupported = "links_unsupported"
	// ReasonWindowsName refuses, on Windows, a path with a segment that cannot be a Windows
	// file name (a device name such as aux.c, one of <>:"|?*, a trailing dot or space).
	ReasonWindowsName = "windows_name"
)

// VerifiedDiff is a parsed verified diff (protocol section 5.6). Parse one with
// ParseVerifiedDiff, or read one of a run's results with Run.VerifiedDiff; then Check or
// ApplyTo a directory.
type VerifiedDiff struct {
	// BaseRevision is the revision the diff applies to; Revision the one it produces. Both are
	// empty for the empty diff (no change).
	BaseRevision string
	Revision     string
	// Files are its reins-file lines, in order: every path it changes.
	Files []VerifiedFile

	entries []vdiffEntry
	parsed  bool
}

// VerifiedFile is one reins-file line: a path and its state before and after.
type VerifiedFile struct {
	// Path is relative to the root, with "/" between segments.
	Path string
	// Base and Result are the digests of the content before and after ("sha256:<hex>"); nil
	// where the path is absent (Base nil: created; Result nil: deleted).
	Base, Result *string
	// BaseMode and ResultMode are ModeFile, ModeExecutable or ModeLink; empty where the path is
	// absent.
	BaseMode, ResultMode string
}

type vdiffState struct {
	digest, mode string
}

type vdiffEntry struct {
	path         string
	base, result *vdiffState
	sections     []vdiffSection
}

type vdiffOp int

const (
	vdiffCreate vdiffOp = iota
	vdiffDelete
	vdiffModify
)

type vdiffSection struct {
	op vdiffOp
	// oldMode and newMode: newMode for a creation, oldMode for a deletion, both for a change.
	oldMode, newMode string
	// One of: hunks (a text patch), or forward and reverse (a binary patch); neither when the
	// section has no content part.
	hunks            []vdiffHunk
	text, binary     bool
	forward, reverse []byte
}

type vdiffHunk struct {
	oldStart, oldCount int
	lines              []vdiffLine
	oldEnd, newEnd     bool
}

type vdiffLine struct {
	tag  byte
	text []byte
}

// vdiffNode is the state of a path: absent (nil), a file, an executable file or a link.
type vdiffNode struct {
	mode    string
	content []byte
}

var (
	vdiffDigestPattern   = regexp.MustCompile(`^sha256:[0-9a-f]{64}$`)
	vdiffRevisionPattern = regexp.MustCompile(`^[!-~]{1,200}$`)
	vdiffHunkPattern     = regexp.MustCompile(`^@@ -(0|[1-9][0-9]*),(0|[1-9][0-9]*) \+(0|[1-9][0-9]*),(0|[1-9][0-9]*) @@$`)
	vdiffIndexPattern    = regexp.MustCompile(`^index ([0-9a-f]{40})\.\.([0-9a-f]{40})(?: (100644|100755|120000))?$`)
	vdiffLiteralPattern  = regexp.MustCompile(`^literal (0|[1-9][0-9]*)$`)
	vdiffEmptyDigest     = digestOf(nil)
)

const (
	vdiffNoNewline  = `\ No newline at end of file`
	vdiffBase85     = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~"
	vdiffTempPrefix = ".reins-vdiff-"
)

// vdiffWindows applies the Windows rules (no links, Windows file names); a variable so that
// tests exercise them on every platform.
var vdiffWindows = runtime.GOOS == "windows"

// vdiffWriteHook, when set, is called before each write of ApplyTo (the kind of write and the
// path); an error it returns stops ApplyTo there, as a failure of that write would. Tests use
// it to interrupt an application.
var vdiffWriteHook func(kind, path string) error

func digestOf(content []byte) string {
	sum := sha256.Sum256(content)
	return "sha256:" + hex.EncodeToString(sum[:])
}

func vdiffError(reason, message string) *Error {
	return &Error{Code: CodeValidationFailed, Message: "input validation failed: " + message,
		Data: map[string]any{"stage": "input", "reason": reason}}
}

func vdiffBadFormat(format string, args ...any) *Error {
	return vdiffError(ReasonBadFormat, "the verified diff is malformed: "+fmt.Sprintf(format, args...))
}

func vdiffFileError(reason, path, why string) *Error {
	return vdiffError(reason, fmt.Sprintf("the path %q %s", path, why)).WithData("file", path)
}

// ParseVerifiedDiff checks a verified diff's text: its header lines, its paths and its body
// (steps 1 to 3 of section 5.6). A refusal is an *Error with code validation_failed,
// data.stage "input" and data.reason "bad_format", or "bad_path" with data.file. Besides .git,
// step 2 refuses every segment NTFS or HFS+ reads as .git (GIT~1, .git., .git:x, .g\u200cit),
// on every platform, as reins-tools does. The empty text is the diff of no change.
func ParseVerifiedDiff(text []byte) (*VerifiedDiff, error) {
	if len(text) == 0 {
		return &VerifiedDiff{parsed: true}, nil
	}
	if !utf8.Valid(text) {
		return nil, vdiffBadFormat("the text is not UTF-8")
	}
	if text[len(text)-1] != '\n' {
		return nil, vdiffBadFormat("the text does not end with a line feed")
	}
	lines := strings.Split(string(text[:len(text)-1]), "\n")
	header, ok := strings.CutPrefix(lines[0], "reins-diff: ")
	if !ok {
		return nil, vdiffBadFormat("the first line is not a reins-diff line")
	}
	head, err := vdiffJSONLine(header, "version", "base_revision", "revision")
	if err != nil {
		return nil, err
	}
	if version, ok := head["version"].(json.Number); !ok || version.String() != "1" {
		return nil, vdiffBadFormat("the reins-diff version is not 1")
	}
	diff := &VerifiedDiff{}
	for _, key := range []string{"base_revision", "revision"} {
		value, ok := head[key].(string)
		if !ok || !vdiffRevisionPattern.MatchString(value) {
			return nil, vdiffBadFormat("base_revision and revision are not revision identifiers")
		}
		if key == "base_revision" {
			diff.BaseRevision = value
		} else {
			diff.Revision = value
		}
	}
	at := 1
	for ; at < len(lines); at++ {
		raw, ok := strings.CutPrefix(lines[at], "reins-file: ")
		if !ok {
			break
		}
		entry, err := vdiffJSONLine(raw, "path", "base", "result", "base_mode", "result_mode")
		if err != nil {
			return nil, err
		}
		path, ok := entry["path"].(string)
		if !ok {
			return nil, vdiffBadFormat("a reins-file path is not a string")
		}
		base, err := vdiffSide(entry, "base", "base_mode")
		if err != nil {
			return nil, err
		}
		result, err := vdiffSide(entry, "result", "result_mode")
		if err != nil {
			return nil, err
		}
		if base == nil && result == nil {
			return nil, vdiffBadFormat("a reins-file line with neither a base nor a result")
		}
		if base != nil && result != nil && *base == *result {
			return nil, vdiffBadFormat("a reins-file line that changes nothing")
		}
		if n := len(diff.entries); n > 0 && diff.entries[n-1].path >= path {
			return nil, vdiffBadFormat("the reins-file paths are not in strictly increasing byte order")
		}
		diff.entries = append(diff.entries, vdiffEntry{path: path, base: base, result: result})
	}
	if len(diff.entries) == 0 {
		return nil, vdiffBadFormat("no reins-file line")
	}
	if at >= len(lines) || lines[at] != "" {
		return nil, vdiffBadFormat("the reins-file lines are not followed by one empty line")
	}
	for _, entry := range diff.entries { // step 2
		if problem := vdiffPathProblem(entry.path); problem != "" {
			return nil, vdiffFileError(ReasonBadPath, entry.path, problem)
		}
	}
	reader := &vdiffReader{lines: lines, at: at + 1} // step 3
	for i := range diff.entries {
		if err := reader.sections(&diff.entries[i]); err != nil {
			return nil, err
		}
	}
	if _, more := reader.peek(); more {
		return nil, vdiffBadFormat("the body has lines after the last section, or a section of a path no reins-file line lists")
	}
	for _, entry := range diff.entries {
		file := VerifiedFile{Path: entry.path}
		if entry.base != nil {
			digest := entry.base.digest
			file.Base, file.BaseMode = &digest, entry.base.mode
		}
		if entry.result != nil {
			digest := entry.result.digest
			file.Result, file.ResultMode = &digest, entry.result.mode
		}
		diff.Files = append(diff.Files, file)
	}
	diff.parsed = true
	return diff, nil
}

// vdiffJSONLine is the JSON object of a verification line, which has exactly the members.
func vdiffJSONLine(text string, members ...string) (map[string]any, error) {
	value, err := jsonx.ParseStrict([]byte(text))
	if err != nil {
		return nil, vdiffBadFormat("a verification line is not JSON: %v", err)
	}
	object, ok := value.(map[string]any)
	if !ok || len(object) != len(members) {
		return nil, vdiffBadFormat("a verification line does not have exactly the members %s", strings.Join(members, ", "))
	}
	for _, member := range members {
		if _, ok := object[member]; !ok {
			return nil, vdiffBadFormat("a verification line does not have exactly the members %s", strings.Join(members, ", "))
		}
	}
	if vdiffLoneSurrogate(text) {
		// encoding/json would read it as U+FFFD: a path that is not Unicode text is refused
		// rather than changed.
		return nil, vdiffBadFormat("a verification line holds an unpaired surrogate escape")
	}
	return object, nil
}

// vdiffLoneSurrogate reports whether a JSON text has a \u escape of a surrogate that is not
// half of a pair.
func vdiffLoneSurrogate(text string) bool {
	escape := func(at int) (rune, bool) {
		if at+6 > len(text) || text[at] != '\\' || text[at+1] != 'u' {
			return 0, false
		}
		value, err := strconv.ParseUint(text[at+2:at+6], 16, 16)
		return rune(value), err == nil
	}
	for at := 0; at < len(text); at++ {
		if text[at] != '\\' || at+1 >= len(text) {
			continue
		}
		if text[at+1] != 'u' {
			at++ // an escaped character, possibly a backslash
			continue
		}
		value, ok := escape(at)
		if !ok {
			continue
		}
		switch {
		case value >= 0xD800 && value <= 0xDBFF:
			low, ok := escape(at + 6)
			if !ok || low < 0xDC00 || low > 0xDFFF {
				return true
			}
			at += 11
		case value >= 0xDC00 && value <= 0xDFFF:
			return true
		default:
			at += 5
		}
	}
	return false
}

func vdiffSide(entry map[string]any, digestKey, modeKey string) (*vdiffState, error) {
	digest, mode := entry[digestKey], entry[modeKey]
	if digest == nil && mode == nil {
		return nil, nil
	}
	text, ok := digest.(string)
	kind, kindOK := mode.(string)
	if !ok || !vdiffDigestPattern.MatchString(text) || !kindOK || (kind != ModeFile && kind != ModeExecutable && kind != ModeLink) {
		return nil, vdiffBadFormat("%s and %s are not a digest and a mode, or both null", digestKey, modeKey)
	}
	return &vdiffState{digest: text, mode: kind}, nil
}

// vdiffPathProblem is why a reins-file path breaks the rules of section 5.6, step 2; empty when
// it does not.
func vdiffPathProblem(path string) string {
	if path == "" {
		return "is empty"
	}
	if path[0] == '/' || (len(path) >= 2 && isASCIILetter(path[0]) && path[1] == ':') {
		return "is absolute"
	}
	for _, r := range path {
		if r <= 0x1F || (r >= 0x7F && r <= 0x9F) || r == '\u2028' || r == '\u2029' || r == '\\' {
			return "contains a control character, a line or paragraph separator or a backslash"
		}
	}
	if last, _ := utf8.DecodeLastRuneInString(path); unicode.Is(unicode.White_Space, last) {
		return "ends with white space"
	}
	for _, segment := range strings.Split(path, "/") {
		if segment == "" || segment == "." || segment == ".." {
			return "has an empty, `.` or `..` segment"
		}
		if isGitAlias(segment) {
			return "has a `.git` segment, or one that NTFS or HFS+ reads as `.git`"
		}
	}
	return ""
}

func isASCIILetter(b byte) bool {
	return b >= 'a' && b <= 'z' || b >= 'A' && b <= 'Z'
}

// isGitAlias reports whether a segment is .git, or a name NTFS or HFS+ reads as .git, as
// reins-tools' is_git_alias and git's is_ntfs_dotgit and is_hfs_dotgit decide: .git in any
// ASCII letter case once the code points HFS+ ignores (U+200C-U+200F, U+202A-U+202E,
// U+206A-U+206F, U+FEFF) are removed, everything from the first ":" (an NTFS alternate data
// stream) is cut and trailing dots and spaces (which Win32 drops) are trimmed; or the 8.3 short
// name "git~" followed by digits. Every platform refuses them, because a checkout written on
// one may be read on another.
func isGitAlias(segment string) bool {
	visible := strings.Map(func(r rune) rune {
		if r >= 0x200C && r <= 0x200F || r >= 0x202A && r <= 0x202E || r >= 0x206A && r <= 0x206F || r == 0xFEFF {
			return -1
		}
		return r
	}, segment)
	stream, _, _ := strings.Cut(visible, ":")
	trimmed := strings.TrimRight(stream, ". ")
	// Byte-wise ASCII case folding: a non-ASCII letter never matches.
	ascii := func(text, lower string) bool {
		if len(text) != len(lower) {
			return false
		}
		for i := range len(text) {
			b := text[i]
			if b >= 'A' && b <= 'Z' {
				b += 'a' - 'A'
			}
			if b != lower[i] {
				return false
			}
		}
		return true
	}
	if ascii(trimmed, ".git") {
		return true
	}
	if len(trimmed) <= 4 || !ascii(trimmed[:4], "git~") {
		return false
	}
	for i := 4; i < len(trimmed); i++ {
		if trimmed[i] < '0' || trimmed[i] > '9' {
			return false
		}
	}
	return true
}

// vdiffReader reads the lines of a diff's body in order.
type vdiffReader struct {
	lines []string
	at    int
}

func (r *vdiffReader) peek() (string, bool) {
	if r.at < len(r.lines) {
		return r.lines[r.at], true
	}
	return "", false
}

func (r *vdiffReader) take() (string, error) {
	line, ok := r.peek()
	if !ok {
		return "", vdiffBadFormat("the diff ends early")
	}
	r.at++
	return line, nil
}

func (r *vdiffReader) expect(expected string) error {
	line, err := r.take()
	if err != nil {
		return err
	}
	if line != expected {
		return vdiffBadFormat("expected %q, found %q", expected, line)
	}
	return nil
}

// sections reads the sections of one reins-file line (format rule 4).
func (r *vdiffReader) sections(entry *vdiffEntry) error {
	var plan []vdiffSection
	changes := func(state *vdiffState) bool { return state.digest != vdiffEmptyDigest }
	var changed []bool
	switch {
	case entry.base == nil:
		plan = []vdiffSection{{op: vdiffCreate, newMode: entry.result.mode}}
		changed = []bool{changes(entry.result)}
	case entry.result == nil:
		plan = []vdiffSection{{op: vdiffDelete, oldMode: entry.base.mode}}
		changed = []bool{changes(entry.base)}
	case (entry.base.mode == ModeLink) != (entry.result.mode == ModeLink):
		plan = []vdiffSection{{op: vdiffDelete, oldMode: entry.base.mode}, {op: vdiffCreate, newMode: entry.result.mode}}
		changed = []bool{changes(entry.base), changes(entry.result)}
	default:
		plan = []vdiffSection{{op: vdiffModify, oldMode: entry.base.mode, newMode: entry.result.mode}}
		changed = []bool{entry.base.digest != entry.result.digest}
	}
	path := entry.path
	for i, section := range plan {
		if err := r.expect("diff --git a/" + path + " b/" + path); err != nil {
			return err
		}
		switch section.op {
		case vdiffCreate:
			if err := r.expect("new file mode " + section.newMode); err != nil {
				return err
			}
		case vdiffDelete:
			if err := r.expect("deleted file mode " + section.oldMode); err != nil {
				return err
			}
		default:
			if section.oldMode != section.newMode {
				if err := r.expect("old mode " + section.oldMode); err != nil {
					return err
				}
				if err := r.expect("new mode " + section.newMode); err != nil {
					return err
				}
			}
		}
		line, ok := r.peek()
		switch {
		case ok && strings.HasPrefix(line, "--- "):
			from, to := "--- a/"+path, "+++ b/"+path
			if section.op == vdiffCreate {
				from = "--- /dev/null"
			}
			if section.op == vdiffDelete {
				to = "+++ /dev/null"
			}
			if err := r.expect(from); err != nil {
				return err
			}
			if err := r.expect(to); err != nil {
				return err
			}
			hunks, err := r.hunks()
			if err != nil {
				return err
			}
			section.text, section.hunks = true, hunks
		case ok && strings.HasPrefix(line, "index "):
			index, _ := r.take()
			match := vdiffIndexPattern.FindStringSubmatch(index)
			same := ""
			if section.op == vdiffModify && section.oldMode == section.newMode {
				same = section.oldMode
			}
			if match == nil || match[3] != same {
				return vdiffBadFormat("a bad index line for %q", path)
			}
			if err := r.expect("GIT binary patch"); err != nil {
				return err
			}
			forward, err := r.literal()
			if err != nil {
				return err
			}
			reverse, err := r.literal()
			if err != nil {
				return err
			}
			section.binary, section.forward, section.reverse = true, forward, reverse
		}
		if has := section.text || section.binary; has != changed[i] {
			if changed[i] {
				return vdiffBadFormat("the section of %q lacks a content part", path)
			}
			return vdiffBadFormat("the section of %q has a content part", path)
		}
		plan[i] = section
	}
	entry.sections = plan
	return nil
}

// vdiffNumber is a decimal number of a header; one too large for an int is math.MaxInt, which
// fails later as it would unbounded.
func vdiffNumber(text string) int {
	value, err := strconv.Atoi(text)
	if err != nil {
		return math.MaxInt
	}
	return value
}

// literal reads one binary literal (format rule 5).
func (r *vdiffReader) literal() ([]byte, error) {
	line, err := r.take()
	if err != nil {
		return nil, err
	}
	match := vdiffLiteralPattern.FindStringSubmatch(line)
	if match == nil {
		return nil, vdiffBadFormat("expected a `literal <n>` line")
	}
	size := vdiffNumber(match[1])
	if size > MaxVerifiedLiteral {
		return nil, vdiffBadFormat("a binary literal is larger than 1 GiB")
	}
	var stream []byte
	for {
		line, err := r.take()
		if err != nil {
			return nil, err
		}
		if line == "" {
			break
		}
		decoded, err := vdiffBase85Line(line)
		if err != nil {
			return nil, err
		}
		stream = append(stream, decoded...)
	}
	content, err := vdiffInflateStored(stream)
	if err != nil {
		return nil, err
	}
	if len(content) != size {
		return nil, vdiffBadFormat("a binary literal does not hold the number of bytes its header states")
	}
	return content, nil
}

// vdiffBase85Line decodes one line of git's base85: a length character, then groups of five.
func vdiffBase85Line(line string) ([]byte, error) {
	if line == "" || !isASCIILetter(line[0]) {
		return nil, vdiffBadFormat("a base85 line does not start with a length character")
	}
	length := int(line[0]-'A') + 1
	if line[0] >= 'a' {
		length = int(line[0]-'a') + 27
	}
	body := line[1:]
	if len(body) != (length+3)/4*5 {
		return nil, vdiffBadFormat("a base85 line has the wrong length")
	}
	out := make([]byte, 0, len(body)/5*4)
	for at := 0; at < len(body); at += 5 {
		var value uint64
		for _, symbol := range []byte(body[at : at+5]) {
			digit := strings.IndexByte(vdiffBase85, symbol)
			if digit < 0 {
				return nil, vdiffBadFormat("a base85 line has a character outside the alphabet")
			}
			value = value*85 + uint64(digit)
		}
		if value > math.MaxUint32 {
			return nil, vdiffBadFormat("a base85 group is larger than four bytes")
		}
		out = binary.BigEndian.AppendUint32(out, uint32(value))
	}
	return out[:length], nil
}

// vdiffInflateStored is the content of a zlib stream made of stored blocks only (format rule
// 5). Every binding decodes these streams itself, so that a compressed block is refused the
// same way everywhere.
func vdiffInflateStored(stream []byte) ([]byte, error) {
	if len(stream) < 2 {
		return nil, vdiffBadFormat("a zlib stream is too short")
	}
	cmf, flg := int(stream[0]), int(stream[1])
	if cmf&0x0F != 8 || (cmf*256+flg)%31 != 0 || flg&0x20 != 0 {
		return nil, vdiffBadFormat("a binary literal is not a zlib stream")
	}
	position := 2
	out := []byte{}
	for {
		if position+5 > len(stream) {
			return nil, vdiffBadFormat("a zlib stream ends early")
		}
		header := stream[position]
		if (header>>1)&3 != 0 {
			return nil, vdiffBadFormat("a binary literal has a compressed block; only stored blocks are allowed")
		}
		length := int(binary.LittleEndian.Uint16(stream[position+1:]))
		if int(binary.LittleEndian.Uint16(stream[position+3:])) != length^0xFFFF {
			return nil, vdiffBadFormat("a stored block's length and its complement disagree")
		}
		start := position + 5
		if start+length > len(stream) {
			return nil, vdiffBadFormat("a zlib stream ends early")
		}
		out = append(out, stream[start:start+length]...)
		position = start + length
		if header&1 != 0 {
			break
		}
	}
	if position+4 != len(stream) {
		return nil, vdiffBadFormat("a zlib stream lacks its checksum or has bytes after it")
	}
	if binary.BigEndian.Uint32(stream[position:]) != adler32.Checksum(out) {
		return nil, vdiffBadFormat("a zlib stream's Adler-32 checksum does not match")
	}
	return out, nil
}

// hunks reads the hunks of a text patch.
func (r *vdiffReader) hunks() ([]vdiffHunk, error) {
	var hunks []vdiffHunk
	for {
		line, ok := r.peek()
		if !ok || !strings.HasPrefix(line, "@@ ") {
			break
		}
		r.at++
		match := vdiffHunkPattern.FindStringSubmatch(line)
		if match == nil {
			return nil, vdiffBadFormat("a bad hunk header %q", line)
		}
		hunk := vdiffHunk{oldStart: vdiffNumber(match[1]), oldCount: vdiffNumber(match[2])}
		if hunk.oldCount > 0 && hunk.oldStart == 0 {
			return nil, vdiffBadFormat("a hunk that removes or keeps lines starts at line 0")
		}
		oldLeft, newLeft := hunk.oldCount, vdiffNumber(match[4])
		for {
			next, ok := r.peek()
			if oldLeft == 0 && newLeft == 0 && (!ok || next != vdiffNoNewline) {
				break
			}
			text, err := r.take()
			if err != nil {
				return nil, err
			}
			if text == vdiffNoNewline {
				if len(hunk.lines) == 0 {
					return nil, vdiffBadFormat("a no-newline marker without a line before it")
				}
				tag := hunk.lines[len(hunk.lines)-1].tag
				oldSide, newSide := tag == ' ' || tag == '-', tag == ' ' || tag == '+'
				if (oldSide && hunk.oldEnd) || (newSide && hunk.newEnd) {
					return nil, vdiffBadFormat("two no-newline markers for one side of a hunk")
				}
				hunk.oldEnd = hunk.oldEnd || oldSide
				hunk.newEnd = hunk.newEnd || newSide
				continue
			}
			// An empty line belongs to both sides here, as in the reference applier.
			oldSide := text == "" || text[0] == ' ' || text[0] == '-'
			newSide := text == "" || text[0] == ' ' || text[0] == '+'
			if (hunk.oldEnd && oldSide) || (hunk.newEnd && newSide) {
				return nil, vdiffBadFormat("a line follows the no-newline marker of its side")
			}
			switch {
			case text != "" && text[0] == ' ' && oldLeft > 0 && newLeft > 0:
				oldLeft--
				newLeft--
			case text != "" && text[0] == '-' && oldLeft > 0:
				oldLeft--
			case text != "" && text[0] == '+' && newLeft > 0:
				newLeft--
			default:
				return nil, vdiffBadFormat("a hunk line %q that does not fit its header", text)
			}
			hunk.lines = append(hunk.lines, vdiffLine{tag: text[0], text: []byte(text[1:])})
		}
		hunks = append(hunks, hunk)
	}
	if len(hunks) == 0 {
		return nil, vdiffBadFormat("a text patch without hunks")
	}
	return hunks, nil
}

// vdiffSplit splits content into lines at line feeds; a final line feed ends the last line.
func vdiffSplit(content []byte) ([][]byte, bool) {
	if len(content) == 0 {
		return nil, true
	}
	newline := content[len(content)-1] == '\n'
	if newline {
		content = content[:len(content)-1]
	}
	return bytes.Split(content, []byte("\n")), newline
}

func vdiffJoin(lines [][]byte, newline bool) []byte {
	if len(lines) == 0 {
		return []byte{}
	}
	out := bytes.Join(lines, []byte("\n"))
	if newline {
		out = append(out, '\n')
	}
	return out
}

// vdiffPatchText applies hunks at exactly their stated positions (section 5.6, step 6).
func vdiffPatchText(old []byte, hunks []vdiffHunk) ([]byte, error) {
	lines, newline := vdiffSplit(old)
	var out [][]byte
	done := 0
	for _, hunk := range hunks {
		start := hunk.oldStart
		if hunk.oldCount > 0 {
			start--
		}
		if start < done || start > len(lines) || hunk.oldCount > len(lines)-start {
			return nil, vdiffBadFormat("a hunk overlaps the one before it or lies beyond the end of the file")
		}
		at := start
		for _, line := range hunk.lines {
			if line.tag == '+' {
				continue
			}
			if !bytes.Equal(lines[at], line.text) {
				return nil, vdiffBadFormat("a hunk's context or removed lines do not match at its stated position")
			}
			at++
		}
		reachesEnd := start+hunk.oldCount == len(lines)
		if hunk.oldEnd && !(reachesEnd && hunk.oldCount > 0) {
			return nil, vdiffBadFormat("a no-newline marker on a line that is not the last line of the old content")
		}
		if reachesEnd && hunk.oldCount > 0 && hunk.oldEnd == newline {
			return nil, vdiffBadFormat("a hunk disagrees with the old content about its final line feed")
		}
		if hunk.newEnd && !reachesEnd {
			return nil, vdiffBadFormat("a no-newline marker on a line that is not the last line of the new content")
		}
		out = append(out, lines[done:start]...)
		for _, line := range hunk.lines {
			if line.tag != '-' {
				out = append(out, line.text)
			}
		}
		done = start + hunk.oldCount
		if reachesEnd {
			newline = !hunk.newEnd
		}
	}
	out = append(out, lines[done:]...)
	return vdiffJoin(out, newline), nil
}

// vdiffApplySections is the new state of one path from its current state (section 5.6, step 6).
func vdiffApplySections(node *vdiffNode, sections []vdiffSection) (*vdiffNode, error) {
	for _, section := range sections {
		var old []byte
		if node != nil {
			old = node.content
		}
		updated := old
		switch {
		case section.text:
			patched, err := vdiffPatchText(old, section.hunks)
			if err != nil {
				return nil, err
			}
			updated = patched
		case section.binary:
			if !bytes.Equal(section.reverse, old) {
				return nil, vdiffBadFormat("a reverse binary literal is not the content before")
			}
			updated = section.forward
		}
		if section.op == vdiffDelete {
			if len(updated) != 0 {
				return nil, vdiffBadFormat("a deletion leaves content behind")
			}
			node = nil
			continue
		}
		node = &vdiffNode{mode: section.newMode, content: updated}
	}
	return node, nil
}

func (n *vdiffNode) state() *vdiffState {
	if n == nil {
		return nil
	}
	return &vdiffState{digest: digestOf(n.content), mode: n.mode}
}

func sameState(a, b *vdiffState) bool {
	return (a == nil) == (b == nil) && (a == nil || *a == *b)
}

// vdiffLinkProblem is why the target of a link the diff writes leaves the root or names .git
// (or an alias of it, isGitAlias), or cannot be a link's target at all (a NUL byte); empty when
// it does not (section 5.6, step 8).
func vdiffLinkProblem(path string, target []byte) string {
	if !utf8.Valid(target) {
		return "would become a link whose target is not UTF-8"
	}
	if bytes.IndexByte(target, 0) >= 0 {
		return "would become a link whose target contains a NUL byte"
	}
	text := string(target)
	if text == "" || strings.HasPrefix(text, "/") {
		return "would become a link with an empty or absolute target"
	}
	resolved := strings.Split(path, "/")
	resolved = resolved[:len(resolved)-1]
	for _, segment := range strings.Split(text, "/") {
		switch {
		case segment == "" || segment == ".":
		case segment == "..":
			if len(resolved) == 0 {
				return "would become a link that leads outside the directory"
			}
			resolved = resolved[:len(resolved)-1]
		case isGitAlias(segment):
			return "would become a link into .git"
		default:
			resolved = append(resolved, segment)
		}
	}
	return ""
}

// vdiffPlan is what ApplyTo writes once every check passed.
type vdiffPlan struct {
	root    string
	entries []vdiffEntry
	current []*vdiffNode
	updated []*vdiffNode
}

// Check runs every check of ApplyTo on dir (section 5.6, steps 4 to 8) without writing
// anything: it returns nil exactly when ApplyTo would write. After an interrupted ApplyTo it
// reports, as stale_revision, the paths already written.
func (d *VerifiedDiff) Check(dir string) error {
	_, err := d.prepare(dir)
	return err
}

// ApplyTo applies the diff to dir, the root, which may be a symbolic link (it is resolved
// once), with the algorithm of section 5.6. Nothing is written unless every check passes:
//
//   - a path that lies beneath a file or a symbolic link, or that is a directory, is refused
//     with validation_failed, data.reason "bad_path" and data.file; a pipe, a socket or a device
//     at a path with "not_regular";
//   - when any path does not have its base digest and mode, stale_revision with data.paths
//     (every such path, in the order of the diff) and data.expected (BaseRevision);
//   - a patch that does not apply exactly, "bad_format"; a result that does not have its stated
//     digest and mode, "digest_mismatch" with data.file;
//   - a path written beneath a symbolic link of the result, or a link whose target leaves the
//     root, names .git or a name NTFS or HFS+ reads as .git, or contains a NUL byte, "bad_path";
//   - on Windows, a symbolic link the diff would create, "links_unsupported", and a path that
//     cannot be a Windows file name, "windows_name", both with data.file.
//
// Then each new file is written to a temporary file in its directory (mode exactly 0644 or
// 0755) and flushed, each link created as a temporary link, every temporary renamed into place,
// deleted paths removed last (with the directories that leaves empty) and the directories
// synced. Just before each of these writes the directories above its path are checked again:
// one that another process replaced by a symbolic link or a file meanwhile stops the
// application there with "bad_path", so that no write goes through it. Each path is replaced
// atomically, the diff as a whole is not: after an interruption, applying it again fails with
// stale_revision naming the paths already written. An I/O error is returned as it is.
func (d *VerifiedDiff) ApplyTo(dir string) error {
	plan, err := d.prepare(dir)
	if err != nil || plan == nil {
		return err
	}
	return plan.write()
}

// prepare runs steps 4 to 8 on dir; a nil plan means there is nothing to write.
func (d *VerifiedDiff) prepare(dir string) (*vdiffPlan, error) {
	if d == nil || !d.parsed {
		return nil, errors.New("reins: a VerifiedDiff must come from ParseVerifiedDiff")
	}
	if len(d.entries) == 0 {
		return nil, nil
	}
	if vdiffWindows {
		for _, entry := range d.entries {
			if problem := windowsNameProblem(entry.path); problem != "" {
				return nil, vdiffFileError(ReasonWindowsName, entry.path, problem)
			}
		}
	}
	root, err := filepath.Abs(dir)
	if err == nil {
		root, err = filepath.EvalSymlinks(root)
	}
	if err != nil {
		return nil, err
	}
	if info, err := os.Stat(root); err != nil {
		return nil, err
	} else if !info.IsDir() {
		return nil, &fs.PathError{Op: "apply a verified diff to", Path: root, Err: errors.New("not a directory")}
	}
	plan := &vdiffPlan{root: root, entries: d.entries}
	for _, entry := range d.entries { // step 4
		node, err := vdiffRead(root, entry.path)
		if err != nil {
			return nil, err
		}
		plan.current = append(plan.current, node)
	}
	var stale []string // step 5
	for i, entry := range d.entries {
		if !sameState(plan.current[i].state(), entry.base) {
			stale = append(stale, entry.path)
		}
	}
	if len(stale) > 0 {
		return nil, &Error{Code: CodeStaleRevision,
			Message: fmt.Sprintf("the directory is not at the diff's base revision %s: %s differ", d.BaseRevision, strings.Join(stale, ", ")),
			Data:    map[string]any{"paths": stale, "expected": d.BaseRevision}}
	}
	for i, entry := range d.entries { // step 6
		node, err := vdiffApplySections(plan.current[i], entry.sections)
		if err != nil {
			return nil, err
		}
		plan.updated = append(plan.updated, node)
	}
	for i, entry := range d.entries { // step 7
		if !sameState(plan.updated[i].state(), entry.result) {
			return nil, vdiffFileError(ReasonDigestMismatch, entry.path, "does not get its result digest")
		}
	}
	written := map[string]bool{}
	for i, entry := range d.entries {
		if plan.updated[i] != nil {
			written[entry.path] = true
		}
	}
	for i, entry := range d.entries { // step 8
		node := plan.updated[i]
		if node == nil {
			continue
		}
		parts := strings.Split(entry.path, "/")
		for depth := 1; depth < len(parts); depth++ {
			// Step 4 refused every file or link of the current tree above a path of the diff,
			// so a file or link above it in the after-tree is one the diff writes.
			if written[strings.Join(parts[:depth], "/")] {
				return nil, vdiffFileError(ReasonBadPath, entry.path, "lies beneath a file or a link of the result")
			}
		}
		if node.mode == ModeLink {
			if problem := vdiffLinkProblem(entry.path, node.content); problem != "" {
				return nil, vdiffFileError(ReasonBadPath, entry.path, problem)
			}
		}
	}
	if vdiffWindows {
		for i, entry := range d.entries {
			if node := plan.updated[i]; node != nil && node.mode == ModeLink {
				return nil, vdiffFileError(ReasonLinksUnsupported, entry.path,
					"would become a symbolic link, which this applier does not create on Windows")
			}
		}
	}
	return plan, nil
}

// vdiffRead is the current state of path under root, read without following links (step 4).
func vdiffRead(root, path string) (*vdiffNode, error) {
	parts := strings.Split(path, "/")
	at := root
	for _, part := range parts[:len(parts)-1] {
		at = filepath.Join(at, part)
		info, err := os.Lstat(at)
		if errors.Is(err, fs.ErrNotExist) {
			return nil, nil
		}
		if err != nil {
			return nil, err
		}
		if !info.IsDir() {
			return nil, vdiffFileError(ReasonBadPath, path, "lies beneath a file or a link")
		}
	}
	full := filepath.Join(root, filepath.FromSlash(path))
	info, err := os.Lstat(full)
	switch {
	case errors.Is(err, fs.ErrNotExist):
		return nil, nil
	case err != nil:
		return nil, err
	case info.IsDir():
		return nil, vdiffFileError(ReasonBadPath, path, "is a directory")
	case info.Mode()&fs.ModeSymlink != 0:
		target, err := os.Readlink(full)
		if err != nil {
			return nil, err
		}
		return &vdiffNode{mode: ModeLink, content: []byte(filepath.ToSlash(target))}, nil
	case !info.Mode().IsRegular():
		return nil, vdiffFileError(ReasonNotRegular, path, "is not a regular file, a directory or a symbolic link")
	}
	if info.Size() > MaxVerifiedFile {
		return nil, vdiffTooLarge(path, info.Size())
	}
	file, err := os.Open(full)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	opened, err := file.Stat()
	if err != nil {
		return nil, err
	}
	if !os.SameFile(info, opened) || !opened.Mode().IsRegular() {
		return nil, fmt.Errorf("reins: %s changed while the verified diff was checked", full)
	}
	content, err := io.ReadAll(io.LimitReader(file, MaxVerifiedFile+1))
	if err != nil {
		return nil, err
	}
	if len(content) > MaxVerifiedFile {
		return nil, vdiffTooLarge(path, int64(len(content)))
	}
	mode := ModeFile
	if info.Mode().Perm()&0o100 != 0 {
		mode = ModeExecutable
	}
	return &vdiffNode{mode: mode, content: content}, nil
}

func vdiffTooLarge(path string, size int64) *Error {
	return vdiffFileError("too_large", path, fmt.Sprintf("is larger than %d bytes", int64(MaxVerifiedFile))).
		WithData("limit", int64(MaxVerifiedFile)).WithData("size", size)
}

// windowsNameProblem is why a path cannot be a Windows file name; empty when it can. The rules
// are reins-tools' windows_name_problem: a device name with any extension (CON, PRN, AUX, NUL,
// CONIN$, CONOUT$, COM0-9 and LPT0-9 with ¹²³), a character of <>:"|?* or a control
// character, a trailing dot or space.
func windowsNameProblem(path string) string {
	for _, name := range strings.Split(path, "/") {
		if strings.ContainsFunc(name, func(r rune) bool { return r < 0x20 || strings.ContainsRune(`<>:"\|?*`, r) }) {
			return "is not a valid file name on Windows: " + strconv.Quote(name) + " contains a character Windows does not allow in file names"
		}
		if strings.HasSuffix(name, ".") || strings.HasSuffix(name, " ") {
			return "is not a valid file name on Windows: " + strconv.Quote(name) + " ends with a dot or a space"
		}
		stem, _, _ := strings.Cut(name, ".")
		upper := strings.ToUpper(strings.TrimRight(stem, " "))
		numbered := func(prefix string) bool {
			rest, ok := strings.CutPrefix(upper, prefix)
			if !ok || utf8.RuneCountInString(rest) != 1 {
				return false
			}
			r, _ := utf8.DecodeRuneInString(rest)
			return r >= '0' && r <= '9' || r == '¹' || r == '²' || r == '³'
		}
		switch {
		case upper == "CON" || upper == "PRN" || upper == "AUX" || upper == "NUL" || upper == "CONIN$" || upper == "CONOUT$",
			numbered("COM"), numbered("LPT"):
			return "is not a valid file name on Windows: " + strconv.Quote(name) + " is a reserved device name"
		}
	}
	return ""
}

// vdiffChain checks, immediately before a write, that root and the first depth segments of
// path under it are still directories and not symbolic links: step 4 checked them, but another
// process may have replaced one since, and a write through the link would land wherever it
// leads (outside the root, or in .git). Otherwise: bad_path with data.file. Like reins-tools'
// host applier, which resolves each directory again before it writes, this narrows the window
// to the moment between the check and the system call; without openat, which the Go standard
// library does not offer for every write here, it cannot close it.
func vdiffChain(root, path string, depth int) error {
	at := root
	parts := strings.Split(path, "/")
	for i := 0; ; i++ {
		info, err := os.Lstat(at)
		if err != nil && !errors.Is(err, fs.ErrNotExist) {
			return err
		}
		if err != nil || !info.IsDir() {
			return vdiffFileError(ReasonBadPath, path, "lies beneath a directory that was replaced (by a link, a file or nothing) while the diff was written")
		}
		if i == depth {
			return nil
		}
		at = filepath.Join(at, parts[i])
	}
}

// write performs step 9.
func (p *vdiffPlan) write() error {
	type temporary struct {
		name, target, path string
	}
	var temporaries []temporary
	var created []string // directories this application created, outermost first
	cleanup := func() {
		for _, t := range temporaries {
			_ = os.Remove(t.name)
		}
		for i := len(created) - 1; i >= 0; i-- {
			_ = os.Remove(created[i])
		}
	}
	touched := map[string]bool{}
	for i, entry := range p.entries {
		node := p.updated[i]
		if node == nil {
			continue
		}
		target := filepath.Join(p.root, filepath.FromSlash(entry.path))
		parent := filepath.Dir(target)
		made, err := vdiffMkdirs(p.root, entry.path)
		created = append(created, made...)
		if err != nil {
			cleanup()
			return err
		}
		touched[parent] = true
		err = vdiffHook("temporary", parent)
		if err == nil {
			err = vdiffChain(p.root, entry.path, strings.Count(entry.path, "/"))
		}
		var name string
		if err == nil {
			name, err = vdiffTemporary(parent, node)
		}
		if err != nil {
			cleanup()
			return err
		}
		temporaries = append(temporaries, temporary{name: name, target: target, path: entry.path})
	}
	for i, t := range temporaries {
		err := vdiffHook("rename", t.target)
		if err == nil {
			err = vdiffChain(p.root, t.path, strings.Count(t.path, "/"))
		}
		if err == nil {
			err = os.Rename(t.name, t.target)
		}
		if err != nil {
			// The temporaries not renamed yet go; a directory that now holds a renamed path
			// is not empty and stays.
			temporaries = temporaries[i:]
			cleanup()
			return err
		}
	}
	for i, entry := range p.entries {
		if p.updated[i] != nil {
			continue
		}
		target := filepath.Join(p.root, filepath.FromSlash(entry.path))
		if err := vdiffHook("remove", target); err != nil {
			return err
		}
		depth := strings.Count(entry.path, "/")
		if err := vdiffChain(p.root, entry.path, depth); err != nil {
			return err
		}
		if err := os.Remove(target); err != nil && !errors.Is(err, fs.ErrNotExist) {
			return err
		}
		// Directories the deletion leaves empty go too, up to (not including) the root; the
		// first one that stays is synced.
		parent := filepath.Dir(target)
		for ; depth > 0 && vdiffChain(p.root, entry.path, depth-1) == nil && os.Remove(parent) == nil; depth-- {
			parent = filepath.Dir(parent)
		}
		touched[parent] = true
	}
	if runtime.GOOS == "windows" {
		return nil // directories cannot be flushed through the standard library there
	}
	dirs := make([]string, 0, len(touched))
	for dir := range touched {
		dirs = append(dirs, dir)
	}
	sort.Strings(dirs)
	for _, dir := range dirs {
		if err := syncDir(dir); err != nil {
			return err
		}
	}
	return nil
}

func vdiffHook(kind, path string) error {
	if vdiffWriteHook == nil {
		return nil
	}
	return vdiffWriteHook(kind, path)
}

// vdiffMkdirs creates the missing directories above path below root (mode 0755) and returns
// those it created, outermost first. Each one that exists must be a directory, and each one
// above a directory it creates is checked again just before (vdiffChain).
func vdiffMkdirs(root, path string) ([]string, error) {
	parts := strings.Split(path, "/")
	var created []string
	at := root
	for depth := 1; depth < len(parts); depth++ {
		at = filepath.Join(at, parts[depth-1])
		info, err := os.Lstat(at)
		if err == nil {
			if !info.IsDir() {
				return created, vdiffFileError(ReasonBadPath, path, "lies beneath a directory that was replaced (by a link or a file) while the diff was written")
			}
			continue
		}
		if !errors.Is(err, fs.ErrNotExist) {
			return created, err
		}
		if err := vdiffHook("mkdir", at); err != nil {
			return created, err
		}
		if err := vdiffChain(root, path, depth-1); err != nil {
			return created, err
		}
		if err := os.Mkdir(at, 0o755); err != nil {
			return created, err
		}
		created = append(created, at)
	}
	return created, nil
}

// vdiffTemporary writes node to a new temporary file or link in dir and returns its name.
func vdiffTemporary(dir string, node *vdiffNode) (string, error) {
	if node.mode == ModeLink {
		for attempt := 0; ; attempt++ {
			var random [8]byte
			if _, err := rand.Read(random[:]); err != nil {
				return "", err
			}
			name := filepath.Join(dir, vdiffTempPrefix+hex.EncodeToString(random[:]))
			err := os.Symlink(filepath.FromSlash(string(node.content)), name)
			if err == nil || !errors.Is(err, fs.ErrExist) || attempt == 16 {
				return name, err
			}
		}
	}
	file, err := os.CreateTemp(dir, vdiffTempPrefix+"*")
	if err != nil {
		return "", err
	}
	mode := fs.FileMode(0o644)
	if node.mode == ModeExecutable {
		mode = 0o755
	}
	_, err = file.Write(node.content)
	if err == nil {
		err = file.Chmod(mode)
	}
	if err == nil {
		err = file.Sync()
	}
	if closeErr := file.Close(); err == nil {
		err = closeErr
	}
	if err != nil {
		_ = os.Remove(file.Name())
		return "", err
	}
	return file.Name(), nil
}

// syncDir flushes a directory's entries. A directory a later deletion removed, and a file
// system that cannot flush directories, are not errors.
func syncDir(dir string) error {
	handle, err := os.Open(dir)
	if errors.Is(err, fs.ErrNotExist) {
		return nil
	}
	if err != nil {
		return err
	}
	defer handle.Close()
	if err := handle.Sync(); err != nil && !errors.Is(err, errors.ErrUnsupported) && !errors.Is(err, syscall.EINVAL) {
		return err
	}
	return nil
}

// VerifiedDiff reads the verified diff of one of the run's results (a DiffRef of
// RunResult.Diffs) and parses it. The content must have the DiffRef's digest and size when it
// states them, and a diff that is not empty must lead from its BaseRevision to its Revision;
// otherwise the error is validation_failed with data.reason "digest_mismatch" or "bad_format"
// and data.ref.
func (r *Run) VerifiedDiff(ctx context.Context, ref DiffRef) (*VerifiedDiff, error) {
	content, _, err := r.ReadArtifact(ctx, ref.Ref)
	if err != nil {
		return nil, err
	}
	if (ref.Digest != "" && digestOf(content) != ref.Digest) || (ref.Bytes != nil && int64(len(content)) != *ref.Bytes) {
		return nil, vdiffError(ReasonDigestMismatch, "the diff "+ref.Ref+" does not have the digest and size its reference states").
			WithData("ref", ref.Ref)
	}
	diff, err := ParseVerifiedDiff(content)
	if err != nil {
		return nil, err
	}
	if len(diff.entries) > 0 && (diff.BaseRevision != ref.BaseRevision || diff.Revision != ref.Revision) {
		return nil, vdiffBadFormat("the diff %s leads from %s to %s, its reference from %s to %s",
			ref.Ref, diff.BaseRevision, diff.Revision, ref.BaseRevision, ref.Revision).WithData("ref", ref.Ref)
	}
	return diff, nil
}
