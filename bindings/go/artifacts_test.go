package reins_test

// ReadArtifact refuses content that is not the artifact, and a log that is not UTF-8, written by exec.run,
// is read back byte for byte, whole and in small chunks.

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

func sha256Digest(data []byte) string {
	sum := sha256.Sum256(data)
	return "sha256:" + hex.EncodeToString(sum[:])
}

// A runtime that answers artifact with content that is not the artifact's bytes (text with
// U+FFFD in place of bytes that are not UTF-8, a short artifact, a wrong digest, a chunk whose
// content does not span offset to next) is caught by ReadArtifact, never returned as the
// artifact.
func TestReadArtifactChecksWhatItReadAgainstTheDescriptor(t *testing.T) {
	stored := []byte("caf\xe9 ok")
	descriptor := map[string]any{"ref": "log_1", "kind": "log", "bytes": len(stored), "digest": sha256Digest(stored)}
	chunk := func(artifact map[string]any, next int, encoding, content string) map[string]any {
		return map[string]any{"artifact": artifact, "offset": 0, "next": next, "eof": next == len(stored) || artifact["bytes"] == next,
			"encoding": encoding, "content": content}
	}
	withBytes := func(n int) map[string]any {
		return map[string]any{"ref": "log_1", "kind": "log", "bytes": n, "digest": sha256Digest(stored)}
	}
	cases := []struct {
		name  string
		reply map[string]any
		want  string // empty: the read succeeds
	}{
		{"the stored bytes as base64", chunk(descriptor, len(stored), "base64", base64.StdEncoding.EncodeToString(stored)), ""},
		{"U+FFFD in place of a byte", chunk(descriptor, len(stored), "utf8", strings.ToValidUTF8(string(stored), "�")),
			"with 9 bytes of content, but the chunk says it runs from 0 to 7"},
		{"a wrong digest", chunk(descriptor, len(stored), "utf8", "cafe ok"), "has the digest sha256:"},
		{"fewer bytes than the descriptor", chunk(withBytes(8), 7, "base64", base64.StdEncoding.EncodeToString(stored)),
			"has 7 bytes; its descriptor says 8"},
		{"a digest absent", chunk(map[string]any{"ref": "log_1", "kind": "log", "bytes": len(stored)}, len(stored), "base64",
			base64.StdEncoding.EncodeToString(stored)), ""},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			client, fake := attachWire(t, reins.Options{})
			type outcome struct {
				data []byte
				err  error
			}
			done := make(chan outcome, 1)
			go func() {
				data, _, err := client.ReadArtifact(timeout(t), "r1", "log_1")
				done <- outcome{data, err}
			}()
			request, _ := fake.await(0, 5*time.Second, op("artifact"))
			fake.send(map[string]any{"v": 1, "id": request["id"], "result": tc.reply})
			var got outcome
			select {
			case got = <-done:
			case <-time.After(10 * time.Second):
				t.Fatal("ReadArtifact did not return")
			}
			if tc.want == "" {
				if got.err != nil || !bytes.Equal(got.data, stored) {
					t.Fatalf("got %q, %v; want the stored bytes", got.data, got.err)
				}
				return
			}
			var problem *reins.Error
			if got.data != nil || !reins.IsCode(got.err, reins.CodeInternal) || !strings.Contains(got.err.Error(), tc.want) {
				t.Fatalf("got %q, %v; want an internal error with %q", got.data, got.err, tc.want)
			}
			if !errors.As(got.err, &problem) || problem.DataString("reason") != "artifact_mismatch" || problem.DataString("ref") != "log_1" {
				t.Fatalf("error data %+v", got.err)
			}
		})
	}
}

// A command whose output is not UTF-8 leaves a log artifact the host reads back byte for byte,
// with the descriptor's size and digest, whatever the chunk size.
func TestLogsThatAreNotUTF8AreReadAsTheirBytes(t *testing.T) {
	needRuntime(t)
	python, err := exec.LookPath("python3")
	if err != nil {
		t.Fatalf("this test runs python3 through exec.run: %v", err)
	}
	unit := []byte("ok \xff\xfe latin1 caf\xe9 ")
	const repeat = 4000
	program := "import sys; sys.stdout.buffer.write(b'ok \\xff\\xfe latin1 caf\\xe9 ' * 4000)"
	settings := filepath.Join(t.TempDir(), "settings.json")
	rules, _ := json.Marshal(map[string]any{"tools": map[string]any{"exec": []map[string]any{{"argv": []string{python, "-c", program}}}}})
	if err := os.WriteFile(settings, rules, 0o600); err != nil {
		t.Fatal(err)
	}
	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		ran, err := ctx.Tool("exec.run", map[string]any{"argv": []string{python, "-c", program}})
		if err != nil {
			return reins.Outcome{}, err
		}
		var value struct {
			Truncated bool               `json:"truncated"`
			Log       *reins.ArtifactRef `json:"log"`
		}
		if err := ran.Decode(&value); err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(value)
	})
	client, _ := connect(t, reins.Options{
		Args:         []string{"--settings", settings},
		Controllers:  map[string]reins.Controller{"script": script},
		Capabilities: reins.ScriptCapabilities,
	})
	ctx := timeout(t)
	snapshot, err := client.Start(ctx, reins.StartParams{
		Task: reins.Task{Goal: "log", Workspace: reins.Disposable(t.TempDir(), reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec)},
		Config: reins.RunConfig{
			Controller: reins.Hosted("script"),
			Tools:      []string{"exec.run"},
			Policy:     reins.StaticPolicy(reins.DecisionDeny, reins.PolicyRule{Tool: "exec.run", Decision: reins.DecisionAllow}),
			Grants:     []string{reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	result, err := client.Wait(ctx, snapshot.Run)
	if err != nil || result.Status != reins.StatusCompleted {
		t.Fatalf("the run: %+v, %v", result, err)
	}
	var output struct {
		Truncated bool               `json:"truncated"`
		Log       *reins.ArtifactRef `json:"log"`
	}
	if err := result.DecodeOutput(&output); err != nil || !output.Truncated || output.Log == nil || output.Log.Kind != "log" {
		t.Fatalf("the run's output %s (%v): want a truncated result with a log artifact", result.Output, err)
	}
	data, descriptor, err := client.ReadArtifact(ctx, snapshot.Run, output.Log.Ref)
	if err != nil {
		t.Fatalf("ReadArtifact: %v", err)
	}
	if int64(len(data)) != descriptor.Bytes || sha256Digest(data) != descriptor.Digest {
		t.Fatalf("read %d bytes with digest %s; the descriptor says %d and %s", len(data), sha256Digest(data), descriptor.Bytes, descriptor.Digest)
	}
	if !bytes.Contains(data, bytes.Repeat(unit, repeat)) || bytes.Contains(data, []byte("�")) {
		t.Fatalf("the log does not hold the command's bytes unchanged")
	}
	// Small chunks, following next as section 8.11 says, give the same bytes; chunks that hold
	// bytes that are not UTF-8 are base64, the others utf8.
	var joined []byte
	encodings := map[string]int{}
	for offset := int64(0); ; {
		chunk, err := client.Artifact(ctx, snapshot.Run, output.Log.Ref, reins.Offset(offset), reins.Limit(7))
		if err != nil {
			t.Fatal(err)
		}
		part, err := chunk.Bytes()
		if err != nil || int64(len(part)) != chunk.Next-chunk.Offset {
			t.Fatalf("chunk at %d: %d bytes for %d..%d (%v)", offset, len(part), chunk.Offset, chunk.Next, err)
		}
		encodings[chunk.Encoding]++
		joined = append(joined, part...)
		if chunk.EOF {
			break
		}
		offset = chunk.Next
	}
	if !bytes.Equal(joined, data) || encodings["base64"] == 0 || encodings["utf8"] == 0 {
		t.Fatalf("chunked read: equal %v, encodings %v", bytes.Equal(joined, data), encodings)
	}
}
