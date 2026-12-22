package reins

// The requests that read and store an artifact under a lease, compared with the protocol's HTTP fixtures,
// and the artifacts that NewArtifactPut makes of each kind.

import (
	"encoding/json"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// The lease steps artifact_read and artifact_put (section 11.6, revision 1.4) against the
// protocol's HTTP fixtures: from the members a worker has (its path, the lease, the read's ref,
// offset, limit and run, or the ArtifactPut), the binding builds exactly the recorded request
// line and body.
func TestLeaseArtifactStepsMatchTheHTTPFixtures(t *testing.T) {
	root := filepath.Join("..", "..", "protocol", "fixtures", "http")
	checked := 0
	for _, operation := range []string{"artifact_read", "artifact_put"} {
		files, err := filepath.Glob(filepath.Join(root, operation, "*.json"))
		if err != nil || len(files) == 0 {
			t.Fatalf("no fixtures for %s: %v", operation, err)
		}
		for _, file := range files {
			data, err := os.ReadFile(file)
			if err != nil {
				t.Fatal(err)
			}
			var fixture struct {
				Operation string `json:"operation"`
				Request   struct {
					Method string          `json:"method"`
					Target string          `json:"target"`
					Body   json.RawMessage `json:"body"`
				} `json:"request"`
			}
			if err := json.Unmarshal(data, &fixture); err != nil {
				t.Fatalf("%s: %v", file, err)
			}
			if fixture.Operation != operation {
				t.Fatalf("%s: operation %s", file, fixture.Operation)
			}
			target, err := url.Parse(fixture.Request.Target)
			if err != nil {
				t.Fatal(err)
			}
			// /v1/workers/<worker>/leases/<lease>/artifacts[/<ref>]
			parts := strings.Split(strings.TrimPrefix(target.EscapedPath(), "/"), "/")
			if len(parts) < 6 || parts[0] != "v1" || parts[1] != "workers" || parts[3] != "leases" || parts[5] != "artifacts" {
				t.Fatalf("%s: unexpected target %s", file, fixture.Request.Target)
			}
			worker, _ := url.PathUnescape(parts[2])
			lease, _ := url.PathUnescape(parts[4])
			workerPath := "/v1/workers/" + segment(worker)
			var built httpRequest
			switch operation {
			case "artifact_read":
				ref, _ := url.PathUnescape(parts[6])
				params := WorkerArtifactParams{Invoke: "unused", Ref: ref, Run: target.Query().Get("run")}
				if value := target.Query().Get("offset"); value != "" {
					offset, _ := strconv.ParseInt(value, 10, 64)
					params.Offset = &offset
				}
				if value := target.Query().Get("limit"); value != "" {
					limit, _ := strconv.Atoi(value)
					params.Limit = &limit
				}
				built = leaseArtifactRead(workerPath, lease, params)
				if built.body != nil {
					t.Errorf("%s: a read has no body", file)
				}
			case "artifact_put":
				var put ArtifactPut
				if err := json.Unmarshal(fixture.Request.Body, &put); err != nil {
					t.Fatalf("%s: %v", file, err)
				}
				built, err = leaseArtifactPut(workerPath, lease, put)
				if err != nil {
					t.Fatalf("%s: %v", file, err)
				}
				want, err := jsonx.Canonical(fixture.Request.Body)
				if err != nil {
					t.Fatal(err)
				}
				got, err := jsonx.Canonical(built.body)
				if err != nil {
					t.Fatalf("%s: the body %s: %v", file, built.body, err)
				}
				if string(got) != string(want) {
					t.Errorf("%s: body %s, the fixture has %s", file, got, want)
				}
			}
			line := built.path
			if len(built.query) > 0 {
				pairs := make([]string, 0, len(built.query))
				for _, pair := range built.query {
					pairs = append(pairs, pair[0]+"="+pair[1])
				}
				line += "?" + strings.Join(pairs, "&")
			}
			if built.method != fixture.Request.Method || line != fixture.Request.Target {
				t.Errorf("%s: %s %s, the fixture has %s %s", file, built.method, line, fixture.Request.Method, fixture.Request.Target)
			}
			checked++
		}
	}
	if checked < 8 {
		t.Fatalf("only %d lease artifact fixtures", checked)
	}
}

// NewArtifactPut encodes binary content as base64 and the other kinds as UTF-8 text, and refuses
// what the wire cannot carry: a diff, JSON that is not JSON, text that is not UTF-8.
func TestNewArtifactPutEncodesByKind(t *testing.T) {
	binary, err := NewArtifactPut(ArtifactBinary, "application/octet-stream", []byte{0, 0xff, 1})
	if err != nil || binary.Encoding != EncodingBase64 || binary.Content != "AP8B" {
		t.Fatalf("binary: %+v, %v", binary, err)
	}
	if back, err := binary.Bytes(); err != nil || string(back) != "\x00\xff\x01" {
		t.Fatalf("binary bytes: %q, %v", back, err)
	}
	text, err := NewArtifactPut(ArtifactLog, "", []byte("line\n"))
	if err != nil || text.Encoding != "" || text.Content != "line\n" || text.MediaType != "" {
		t.Fatalf("log: %+v, %v", text, err)
	}
	encoded, _ := json.Marshal(text)
	if string(encoded) != `{"kind":"log","content":"line\n"}` {
		t.Fatalf("log encodes as %s", encoded)
	}
	for _, refused := range []struct {
		kind    string
		content []byte
		path    string
	}{
		{"diff", []byte("diff --git a/x b/x\n"), "/kind"},
		{ArtifactJSON, []byte("{"), "/content"},
		{ArtifactText, []byte{0xff}, "/content"},
	} {
		_, err := NewArtifactPut(refused.kind, "", refused.content)
		failure, ok := err.(*Error)
		if !ok || failure.Code != CodeInvalidMessage || failure.Data["path"] != refused.path {
			t.Errorf("%s %q: %v, want invalid_message at %s", refused.kind, refused.content, err, refused.path)
		}
	}
}
