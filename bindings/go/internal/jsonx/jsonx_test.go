package jsonx

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The vectors of reins-core's hash tests (core/src/hash.rs), so both sides agree.
func TestCanonicalFormSortsMembersAndEscapesMinimally(t *testing.T) {
	input := "{\"b\": [1, true, null], \"a\": \"é\\n\\u0001\", \"｡\": 1, \"\U0001f600\": 2, \"c\": {\"z\": 1, \"y\": 2}}"
	got, err := Canonical([]byte(input))
	if err != nil {
		t.Fatal(err)
	}
	want := "{\"a\":\"é\\n\\u0001\",\"b\":[1,true,null],\"c\":{\"y\":2,\"z\":1},\"\U0001f600\":2,\"｡\":1}"
	if string(got) != want {
		t.Fatalf("canonical form\n got %s\nwant %s", got, want)
	}
}

func TestNumbersAreWrittenAsECMAScriptWritesThem(t *testing.T) {
	for _, vector := range []struct {
		value float64
		want  string
	}{
		{1.5, "1.5"},
		{-0.25, "-0.25"},
		{1e21, "1e+21"},
		{1e20, "100000000000000000000"},
		{1e-7, "1e-7"},
		{0.000001, "0.000001"},
		{123.456, "123.456"},
		{5e-324, "5e-324"},
		{1.7976931348623157e308, "1.7976931348623157e+308"},
		{4.5, "4.5"},
		{2.0, "2"},
	} {
		if got := ESNumber(vector.value); got != vector.want {
			t.Errorf("ESNumber(%v) = %s, want %s", vector.value, got, vector.want)
		}
	}
	for input, want := range map[string]string{
		"[0.0031,640,-3]":                         "[0.0031,640,-3]",
		"[2.0, 1e2, -0, 18446744073709551615]":    "[2,100,0,18446744073709551615]",
		"[-9223372036854775808, 1E-7, 100e-2]":    "[-9223372036854775808,1e-7,1]",
		"[18446744073709551616]":                  "[18446744073709552000]",
		"{\"x\": \"\\u007f\\u2028<&>\", \"\": 0}": "{\"\":0,\"x\":\"\u007f\u2028<&>\"}",
	} {
		got, err := Canonical([]byte(input))
		if err != nil {
			t.Fatal(err)
		}
		if string(got) != want {
			t.Errorf("Canonical(%s) = %s, want %s", input, got, want)
		}
	}
}

func TestArgsHashOfTheSpecificationExample(t *testing.T) {
	hash, err := ArgsHash([]byte(`{"patch_ref": "diff_21"}`))
	if err != nil {
		t.Fatal(err)
	}
	sum := sha256.Sum256([]byte(`{"patch_ref":"diff_21"}`))
	if want := "sha256:" + hex.EncodeToString(sum[:]); hash != want {
		t.Fatalf("got %s, want %s", hash, want)
	}
}

func TestStrictParsing(t *testing.T) {
	for _, line := range []string{
		`"just a string"`,
		"\xef\xbb\xbf{\"v\":1}",
		"{\"a\":\"\xe9\"}",
		`{"v":1,"id":"a"} {"v":1,"id":"b"}`,
		`{"a":1,"a":2}`,
		`{"a":{"b":1,"b":1}}`,
		`{"a":NaN}`,
		`{'a':1}`,
		`[1,2]`,
		`{"a":1,}`,
		`{"a":"x`,
		"{\"a\":\"\t\"}",
		``,
	} {
		if _, err := ParseMessage([]byte(line)); err == nil || !errors.Is(err, ErrMalformed) {
			t.Errorf("ParseMessage(%q) = %v, want a malformed line", line, err)
		}
	}
	object, err := ParseMessage([]byte(`{"v":1,"n":12345678901234567890,"s":"é😀","a":[{}]}`))
	if err != nil {
		t.Fatal(err)
	}
	if string(object["n"].(interface{ String() string }).String()) != "12345678901234567890" {
		t.Fatalf("numbers are kept as written: %v", object["n"])
	}
	if object["s"] != "é😀" {
		t.Fatalf("escapes decode to the same string: %q", object["s"])
	}
	if !Blank([]byte("  \t\r")) || Blank([]byte(" x ")) {
		t.Fatal("Blank")
	}
	if _, err := ParseStrict([]byte(strings.Repeat(" ", MaxLine+1))); err == nil {
		t.Fatal("a line over the limit is malformed")
	}
}

func TestEquality(t *testing.T) {
	for _, pair := range [][2]string{
		{`1`, `1.0`},
		{`{"a":[1,{"b":null}]}`, `{"a":[1e0,{"b":null}]}`},
		{`"é"`, `"é"`},
	} {
		if !EqualJSON([]byte(pair[0]), []byte(pair[1])) {
			t.Errorf("%s and %s are equal", pair[0], pair[1])
		}
	}
	for _, pair := range [][2]string{
		{`1`, `"1"`},
		{`{"a":1}`, `{"a":1,"b":2}`},
		{`[1,2]`, `[2,1]`},
		{`"é"`, "\"é\""},
	} {
		if EqualJSON([]byte(pair[0]), []byte(pair[1])) {
			t.Errorf("%s and %s differ", pair[0], pair[1])
		}
	}
}

// The numbers as serde_json writes them after parsing them (recorded from the Rust reference
// implementation).
func TestSerdeNumbersMatchTheRustImplementation(t *testing.T) {
	inputs := "1.2345e30,1e16,1e15,123456789012345.6,1234567890123456.7,12345678901234567.0,0.0001,0.00001,0.000001," +
		"1.25e-5,-0,-0.0,0.0,5e-324,1.7976931348623157e308,18446744073709551615,18446744073709551616," +
		"-9223372036854775808,-9223372036854775809,2.5,100.0,1e0,0.1,1e-5,9007199254740993,1.0,1e21,1.5e-7,100000000000000000000"
	outputs := "1.2345e+30,1e+16,1000000000000000.0,123456789012345.6,1234567890123456.8,1.2345678901234568e+16,0.0001," +
		"0.00001,1e-6,0.0000125,-0.0,-0.0,0.0,5e-324,1.7976931348623157e+308,18446744073709551615," +
		"1.8446744073709552e+19,-9223372036854775808,-9.223372036854776e+18,2.5,100.0,1.0,0.1,0.00001," +
		"9007199254740993,1.0,1e+21,1.5e-7,1e+20"
	in := strings.Split(inputs, ",")
	out := strings.Split(outputs, ",")
	for index := range in {
		if got := SerdeNumber(in[index]); got != out[index] {
			t.Errorf("%s: %s, want %s", in[index], got, out[index])
		}
	}
	value, err := Decode([]byte(`{"b":"\u0001\u007fé \"\\\n","a":[true,null,{"z":1,"Z":2.50}]}`))
	if err != nil {
		t.Fatal(err)
	}
	want := `{"a":[true,null,{"Z":2.5,"z":1}],"b":"\u0001` + "\u007fé " + `\"\\\n"}`
	if got := SerdeText(value); got != want {
		t.Errorf("SerdeText: %s, want %s", got, want)
	}
	if got := RustDebug("a\"b\\\n\t\x00é́"); got != `"a\"b\\\n\t\0é\u{301}"` {
		t.Errorf("RustDebug: %s", got)
	}
	// Other_Grapheme_Extend characters that are not marks (U+09BE is Mc, U+FF9E is Lm) are
	// escaped by Rust too; an emoji modifier is not.
	if got := RustDebug("a\u09be\uff9e\u200bx\U0001F3FB\u00ad"); got != `"a\u{9be}\u{ff9e}\u{200b}x`+"\U0001F3FB"+`\u{ad}"` {
		t.Errorf("RustDebug: %s", got)
	}
}

// TestArgsHashOfTheHashedFixtures checks ArgsHash against the fixtures <name>-hashed.json of the
// protocol, which carry the real digest of their args (protocol/README.md, section 14).
func TestArgsHashOfTheHashedFixtures(t *testing.T) {
	root := filepath.Join("..", "..", "..", "..", "protocol", "fixtures", "valid")
	var fixtures []string
	err := filepath.WalkDir(root, func(path string, entry fs.DirEntry, err error) error {
		if err == nil && !entry.IsDir() && strings.HasSuffix(path, "-hashed.json") {
			fixtures = append(fixtures, path)
		}
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(fixtures) < 7 {
		t.Fatalf("hashed fixtures %v", fixtures)
	}
	for _, path := range fixtures {
		data, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		var document any
		if err := json.Unmarshal(data, &document); err != nil {
			t.Fatal(err)
		}
		checked := 0
		var visit func(value any)
		visit = func(value any) {
			switch value := value.(type) {
			case map[string]any:
				args, isObject := value["args"].(map[string]any)
				hash, isText := value["args_hash"].(string)
				if isObject && isText {
					text, err := json.Marshal(args)
					if err != nil {
						t.Fatal(err)
					}
					got, err := ArgsHash(text)
					if err != nil || got != hash {
						t.Fatalf("%s: args_hash %s, want %s (%v)", path, got, hash, err)
					}
					checked++
				}
				for _, member := range value {
					visit(member)
				}
			case []any:
				for _, item := range value {
					visit(item)
				}
			}
		}
		visit(document)
		if checked == 0 {
			t.Fatalf("%s: no args_hash", path)
		}
	}
}
