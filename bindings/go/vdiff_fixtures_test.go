package reins_test

// Every case of protocol/fixtures/vdiff: a verified diff that applies leaves the expected tree, one that is
// refused leaves the directory as it was.

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"runtime"
	"sort"
	"strings"
	"testing"

	reins "github.com/aryehlev/reins/bindings/go"
)

// The verified-diff applier against the protocol's fixtures (section 5.6): every fixture of
// protocol/fixtures/vdiff that MANIFEST.json lists is materialized in a directory, parsed and
// applied, and the directory must hold exactly the expected tree, or the error must have the
// expected code and data members and the directory must be unchanged.

// vdiffEntry is one entry of a fixture's tree.
type vdiffEntry struct {
	Kind          string  `json:"kind"`
	Content       *string `json:"content,omitempty"`
	ContentBase64 *string `json:"content_base64,omitempty"`
	Target        *string `json:"target,omitempty"`
}

type vdiffFixture struct {
	Description string                `json:"description"`
	Diff        string                `json:"diff"`
	Produced    bool                  `json:"produced"`
	Before      map[string]vdiffEntry `json:"before"`
	Expect      struct {
		After map[string]vdiffEntry `json:"after"`
		Error *struct {
			Code string         `json:"code"`
			Data map[string]any `json:"data"`
		} `json:"error"`
	} `json:"expect"`
}

// vdiffNode is a file or link of a tree as the tests compare it: kind and bytes.
type vdiffNode struct {
	Kind    string
	Content string
}

func (e vdiffEntry) node(t *testing.T) vdiffNode {
	t.Helper()
	switch {
	case e.Kind == "link" && e.Target != nil:
		return vdiffNode{"link", *e.Target}
	case e.Content != nil:
		return vdiffNode{e.Kind, *e.Content}
	case e.ContentBase64 != nil:
		data, err := base64.StdEncoding.DecodeString(*e.ContentBase64)
		if err != nil {
			t.Fatal(err)
		}
		return vdiffNode{e.Kind, string(data)}
	}
	t.Fatalf("a tree entry without content: %+v", e)
	return vdiffNode{}
}

func vdiffTree(t *testing.T, entries map[string]vdiffEntry) map[string]vdiffNode {
	t.Helper()
	tree := map[string]vdiffNode{}
	for path, entry := range entries {
		tree[path] = entry.node(t)
	}
	return tree
}

// writeVdiffTree materializes a tree under root.
func writeVdiffTree(t *testing.T, root string, tree map[string]vdiffNode) {
	t.Helper()
	for path, node := range tree {
		full := filepath.Join(root, filepath.FromSlash(path))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		switch node.Kind {
		case "link":
			if err := os.Symlink(node.Content, full); err != nil {
				t.Fatal(err)
			}
		case "file", "exec":
			mode := fs.FileMode(0o644)
			if node.Kind == "exec" {
				mode = 0o755
			}
			if err := os.WriteFile(full, []byte(node.Content), mode); err != nil {
				t.Fatal(err)
			}
			if err := os.Chmod(full, mode); err != nil {
				t.Fatal(err)
			}
		default:
			t.Fatalf("unknown kind %q", node.Kind)
		}
	}
}

// readVdiffTree is every file and link under root (directories are implied by paths).
func readVdiffTree(t *testing.T, root string) map[string]vdiffNode {
	t.Helper()
	tree := map[string]vdiffNode{}
	err := filepath.WalkDir(root, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if path == root || entry.IsDir() {
			return nil
		}
		relative, _ := filepath.Rel(root, path)
		relative = filepath.ToSlash(relative)
		info, err := entry.Info()
		if err != nil {
			return err
		}
		switch {
		case info.Mode()&fs.ModeSymlink != 0:
			target, err := os.Readlink(path)
			if err != nil {
				return err
			}
			tree[relative] = vdiffNode{"link", target}
		case info.Mode().IsRegular():
			content, err := os.ReadFile(path)
			if err != nil {
				return err
			}
			kind := "file"
			if info.Mode().Perm()&0o100 != 0 {
				kind = "exec"
			}
			tree[relative] = vdiffNode{kind, string(content)}
		default:
			tree[relative] = vdiffNode{"other", info.Mode().String()}
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	return tree
}

// manifestVdiff is the member vdiff of MANIFEST.json: fixture path → {expect, reason, sha256}.
func manifestVdiff(t *testing.T) map[string]map[string]string {
	t.Helper()
	data, err := os.ReadFile(filepath.Join(protocolDir(), "fixtures", "MANIFEST.json"))
	if err != nil {
		t.Fatal(err)
	}
	var manifest struct {
		Vdiff map[string]map[string]string `json:"vdiff"`
	}
	if err := json.Unmarshal(data, &manifest); err != nil || len(manifest.Vdiff) == 0 {
		t.Fatalf("MANIFEST.json has no member vdiff: %v", err)
	}
	return manifest.Vdiff
}

// normalized is a value as JSON reads it back, so that []string and []any compare equal.
func normalized(t *testing.T, value any) any {
	t.Helper()
	data, err := json.Marshal(value)
	if err != nil {
		t.Fatal(err)
	}
	var back any
	if err := json.Unmarshal(data, &back); err != nil {
		t.Fatal(err)
	}
	return back
}

// checkVdiffError checks that err is an *reins.Error with the code and every member of data.
func checkVdiffError(t *testing.T, err error, code string, data map[string]any) {
	t.Helper()
	var failure *reins.Error
	if !errors.As(err, &failure) {
		t.Fatalf("got %v, want %s with %v", err, code, data)
	}
	if string(failure.Code) != code || failure.Message == "" {
		t.Fatalf("got %s (%q), want %s with %v", failure.Code, failure.Message, code, data)
	}
	for key, want := range data {
		if got := normalized(t, failure.Data[key]); !reflect.DeepEqual(got, normalized(t, want)) {
			t.Fatalf("%s: data.%s is %v, want %v (data %v)", failure.Message, key, got, want, failure.Data)
		}
	}
}

// otherVdiffMode is a mode in a reins-file line that is not that of a plain file.
var otherVdiffMode = regexp.MustCompile(`"(?:base|result)_mode":"(?:100755|120000)"`)

// needsPOSIX is whether a fixture has a symbolic link or an executable file, in its trees or in
// its diff. The applier refuses links on Windows, which has no executable mode either.
func (f vdiffFixture) needsPOSIX() bool {
	for _, tree := range []map[string]vdiffEntry{f.Before, f.Expect.After} {
		for _, entry := range tree {
			if entry.Kind != "file" {
				return true
			}
		}
	}
	return otherVdiffMode.MatchString(f.Diff)
}

func TestVerifiedDiffFixtures(t *testing.T) {
	manifest := manifestVdiff(t)
	dir := filepath.Join(protocolDir(), "fixtures", "vdiff")
	listed, err := filepath.Glob(filepath.Join(dir, "*.json"))
	if err != nil {
		t.Fatal(err)
	}
	if len(listed) != len(manifest) {
		t.Fatalf("%d fixtures in %s, %d in MANIFEST.json", len(listed), dir, len(manifest))
	}
	names := make([]string, 0, len(manifest))
	for key := range manifest {
		names = append(names, key)
	}
	sort.Strings(names)
	played := map[string]int{}
	for _, key := range names {
		entry := manifest[key]
		t.Run(strings.TrimSuffix(filepath.Base(key), ".json"), func(t *testing.T) {
			raw, err := os.ReadFile(filepath.Join(protocolDir(), filepath.FromSlash(key)))
			if err != nil {
				t.Fatal(err)
			}
			sum := sha256.Sum256(raw)
			if hex.EncodeToString(sum[:]) != entry["sha256"] {
				t.Fatalf("the digest of %s is not the one MANIFEST.json lists", key)
			}
			var fixture vdiffFixture
			if err := json.Unmarshal(raw, &fixture); err != nil {
				t.Fatal(err)
			}
			if runtime.GOOS == "windows" && fixture.needsPOSIX() {
				played["skipped"]++
				t.Skip("a symbolic link or an executable file, which Windows does not have")
			}
			before := vdiffTree(t, fixture.Before)
			root := filepath.Join(t.TempDir(), "root")
			if err := os.Mkdir(root, 0o755); err != nil {
				t.Fatal(err)
			}
			writeVdiffTree(t, root, before)
			if !reflect.DeepEqual(readVdiffTree(t, root), before) {
				t.Fatal("the before tree was not materialized exactly")
			}
			diff, err := reins.ParseVerifiedDiff([]byte(fixture.Diff))
			if err == nil {
				if checked := diff.Check(root); (checked == nil) != (fixture.Expect.Error == nil) {
					t.Fatalf("Check gives %v, the fixture expects %+v", checked, fixture.Expect.Error)
				}
				err = diff.ApplyTo(root)
			}
			got := readVdiffTree(t, root)
			if fixture.Expect.Error != nil {
				if entry["expect"] != fixture.Expect.Error.Code {
					t.Fatalf("MANIFEST.json says %v", entry)
				}
				checkVdiffError(t, err, fixture.Expect.Error.Code, fixture.Expect.Error.Data)
				if !reflect.DeepEqual(got, before) {
					t.Fatalf("a refused diff changed the directory:\n got %v\nwant %v", got, before)
				}
				played["refused"]++
				return
			}
			if err != nil {
				t.Fatalf("%v\n%s", err, fixture.Diff)
			}
			if want := vdiffTree(t, fixture.Expect.After); !reflect.DeepEqual(got, want) {
				t.Fatalf("after applying:\n got %v\nwant %v", got, want)
			}
			// Applied once, the diff no longer applies: every path differs from its base.
			if len(diff.Files) > 0 {
				var paths []string
				for _, file := range diff.Files {
					paths = append(paths, file.Path)
				}
				checkVdiffError(t, diff.ApplyTo(root), "stale_revision", map[string]any{"paths": paths, "expected": diff.BaseRevision})
				if !reflect.DeepEqual(readVdiffTree(t, root), got) {
					t.Fatal("a second application changed the directory")
				}
			}
			played["applied"]++
		})
	}
	if played["applied"]+played["refused"]+played["skipped"] != len(manifest) || played["applied"] == 0 || played["refused"] == 0 {
		t.Fatalf("played %v of %d fixtures", played, len(manifest))
	}
}

// The parsed fields of a diff are the reins-file lines.
func TestParseVerifiedDiffExposesTheFileLines(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join(protocolDir(), "fixtures", "vdiff", "file-to-link.json"))
	if err != nil {
		t.Fatal(err)
	}
	var fixture vdiffFixture
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatal(err)
	}
	diff, err := reins.ParseVerifiedDiff([]byte(fixture.Diff))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasPrefix(diff.BaseRevision, "rev_") || !strings.HasPrefix(diff.Revision, "rev_") || len(diff.Files) != 1 {
		t.Fatalf("%+v", diff)
	}
	file := diff.Files[0]
	if file.Path != "config" || file.BaseMode != reins.ModeFile || file.ResultMode != reins.ModeLink ||
		file.Base == nil || file.Result == nil || *file.Result != sha256Digest([]byte("a.txt")) {
		t.Fatalf("%+v", file)
	}
	empty, err := reins.ParseVerifiedDiff(nil)
	if err != nil || len(empty.Files) != 0 || empty.ApplyTo(t.TempDir()) != nil {
		t.Fatalf("the empty diff: %+v %v", empty, err)
	}
	if err := (&reins.VerifiedDiff{}).ApplyTo(t.TempDir()); err == nil {
		t.Fatal("a VerifiedDiff that was not parsed applied")
	}
	if !bytes.Contains([]byte(fixture.Diff), []byte("reins-diff: ")) {
		t.Fatal("not a verified diff")
	}
}
