package schema

// The schema validator on the protocol's fixtures, and the copies of the schemas in this module, which must
// not differ from protocol/schema.

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// protocolDir is the protocol directory of the repository this module lives in.
func protocolDir(t *testing.T) string {
	t.Helper()
	dir := filepath.Join("..", "..", "..", "..", "protocol")
	if _, err := os.Stat(filepath.Join(dir, "fixtures", "MANIFEST.json")); err != nil {
		t.Skipf("the protocol directory is not next to this module (%v); the drift and fixture checks need the repository", err)
	}
	return dir
}

func TestEmbeddedSchemasAreCopiesOfTheProtocol(t *testing.T) {
	dir := protocolDir(t)
	for _, name := range Files {
		embedded, err := Raw(name)
		if err != nil {
			t.Fatal(err)
		}
		original, err := os.ReadFile(filepath.Join(dir, "schema", name))
		if err != nil {
			t.Fatal(err)
		}
		if !bytes.Equal(embedded, original) {
			t.Errorf("internal/schema/v1/%s differs from protocol/schema/%s; run `go generate ./internal/schema`", name, name)
		}
	}
	entries, err := os.ReadDir(filepath.Join(dir, "schema"))
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != len(Files) {
		t.Errorf("protocol/schema has %d files, the binding embeds %d", len(entries), len(Files))
	}
}

type manifest struct {
	Fixtures map[string]struct {
		Schema     string `json:"schema"`
		Definition string `json:"definition"`
		Expected   string `json:"expected"`
		Reason     string `json:"reason"`
	} `json:"fixtures"`
	Malformed map[string]struct {
		Reason string `json:"reason"`
	} `json:"malformed"`
	Exchanges map[string]struct {
		Schema  string `json:"schema"`
		Request string `json:"request"`
		Reply   string `json:"reply"`
		Pairs   int    `json:"pairs"`
	} `json:"exchanges"`
}

// Every fixture of the protocol: valid ones validate, invalid ones are rejected, malformed
// lines are not accepted as messages, and the recorded exchanges validate line by line. This is
// the conformance of section 14 for the binding's message checks.
func TestProtocolFixtures(t *testing.T) {
	dir := protocolDir(t)
	data, err := os.ReadFile(filepath.Join(dir, "fixtures", "MANIFEST.json"))
	if err != nil {
		t.Fatal(err)
	}
	var m manifest
	if err := json.Unmarshal(data, &m); err != nil {
		t.Fatal(err)
	}
	validator := Default()
	valid, invalid := 0, 0
	for path, entry := range m.Fixtures {
		content, err := os.ReadFile(filepath.Join(dir, path))
		if err != nil {
			t.Fatal(err)
		}
		value, err := jsonx.ParseStrict(content)
		definition := Def(filepath.Base(entry.Schema), entry.Definition)
		if err == nil {
			err = validator.Validate(definition, value)
		}
		switch entry.Expected {
		case "valid":
			valid++
			if err != nil {
				t.Errorf("%s should validate against %s: %v", path, definition, err)
			}
		case "invalid":
			invalid++
			if err == nil {
				t.Errorf("%s should be rejected by %s (%s)", path, definition, entry.Reason)
			}
		default:
			t.Errorf("%s: unknown expectation %q", path, entry.Expected)
		}
	}
	if valid == 0 || invalid == 0 {
		t.Fatalf("the manifest lists %d valid and %d invalid fixtures", valid, invalid)
	}
	for path, entry := range m.Malformed {
		content, err := os.ReadFile(filepath.Join(dir, path))
		if err != nil {
			t.Fatal(err)
		}
		// A receiver splits on line feeds; no line of the file may be accepted as a message.
		content = bytes.TrimSuffix(content, []byte("\n"))
		for _, line := range bytes.Split(content, []byte("\n")) {
			if jsonx.Blank(line) {
				continue
			}
			if _, err := jsonx.ParseMessage(line); err == nil {
				t.Errorf("%s was accepted as a message (%s)", path, entry.Reason)
			}
		}
	}
	for path, entry := range m.Exchanges {
		content, err := os.ReadFile(filepath.Join(dir, path))
		if err != nil {
			t.Fatal(err)
		}
		lines := strings.Split(strings.TrimSuffix(string(content), "\n"), "\n")
		if len(lines) != 2*entry.Pairs {
			t.Errorf("%s has %d lines, the manifest says %d pairs", path, len(lines), entry.Pairs)
		}
		file := filepath.Base(entry.Schema)
		for index, line := range lines {
			definition := Def(file, entry.Request)
			if index%2 == 1 {
				definition = Def(file, entry.Reply)
			}
			value, err := jsonx.ParseMessage([]byte(line))
			if err == nil {
				err = validator.Validate(definition, value)
			}
			if err != nil {
				t.Errorf("%s line %d does not validate against %s: %v", path, index+1, definition, err)
			}
		}
	}
	t.Logf("%d valid and %d invalid fixtures, %d malformed lines, %d exchanges", valid, invalid, len(m.Malformed), len(m.Exchanges))
}

func TestIssuesPointAtTheMember(t *testing.T) {
	validator := Default()
	value, err := jsonx.ParseMessage([]byte(`{"v":1,"id":"h1","op":"start","params":{"task":{"input":{}},"config":{"version":1,"controller":{"kind":"builtin","name":"x","worker":"w"}}}}`))
	if err != nil {
		t.Fatal(err)
	}
	err = validator.Validate(Def("host.schema.json", "StartRequest"), value)
	if err == nil {
		t.Fatal("a builtin controller with a worker is invalid")
	}
	if !strings.HasPrefix(err.(*Error).Path(), "/params/config/controller") {
		t.Fatalf("the issue names the controller: %v", err)
	}
	if err := validator.Validate("nope.schema.json#/$defs/X", value); err == nil {
		t.Fatal("an unknown definition does not validate")
	}
}
