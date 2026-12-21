// Package jsonx holds the JSON primitives the binding needs beyond encoding/json: the strict
// parse of one protocol line (section 2.1 of the specification), JSON value equality, and the
// RFC 8785 canonical form that `args_hash` is computed over (section 10.4).
//
// Values are the trees encoding/json produces with UseNumber: map[string]any, []any,
// json.Number, string, bool and nil.
package jsonx

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"math/big"
	"sort"
	"strconv"
	"strings"
	"unicode/utf16"
	"unicode/utf8"
)

// MaxLine is the longest line the protocol allows, line feed included (section 2.1).
const MaxLine = 16 << 20

// ErrMalformed marks a line that is not a well-formed message (section 2.1).
var ErrMalformed = errors.New("malformed line")

// Blank reports whether a line is empty or holds only JSON whitespace. Such a line is ignored.
func Blank(line []byte) bool {
	for _, b := range line {
		switch b {
		case ' ', '\t', '\r', '\n':
		default:
			return false
		}
	}
	return true
}

// ParseMessage parses one line as a protocol message: valid UTF-8 without a byte order mark,
// exactly one JSON text, an object, no member name twice in any object. The result is the
// decoded tree. Every failure wraps ErrMalformed.
func ParseMessage(line []byte) (map[string]any, error) {
	value, err := ParseStrict(line)
	if err != nil {
		return nil, err
	}
	object, ok := value.(map[string]any)
	if !ok {
		return nil, fmt.Errorf("%w: the line is a JSON %s, not an object", ErrMalformed, Kind(value))
	}
	return object, nil
}

// ParseStrict parses one JSON text strictly: valid UTF-8, no byte order mark, nothing but
// whitespace after the value, no duplicate member names. Every failure wraps ErrMalformed.
func ParseStrict(data []byte) (any, error) {
	if len(data) > MaxLine {
		return nil, fmt.Errorf("%w: the line is longer than %d bytes", ErrMalformed, MaxLine)
	}
	if bytes.HasPrefix(data, []byte{0xEF, 0xBB, 0xBF}) {
		return nil, fmt.Errorf("%w: the line starts with a byte order mark", ErrMalformed)
	}
	if !utf8.Valid(data) {
		return nil, fmt.Errorf("%w: the line is not valid UTF-8", ErrMalformed)
	}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	value, err := parseValue(decoder)
	if err != nil {
		return nil, fmt.Errorf("%w: %v", ErrMalformed, err)
	}
	if _, err := decoder.Token(); err != io.EOF {
		return nil, fmt.Errorf("%w: more than one JSON text on the line", ErrMalformed)
	}
	return value, nil
}

func parseValue(decoder *json.Decoder) (any, error) {
	token, err := decoder.Token()
	if err != nil {
		if err == io.EOF {
			return nil, errors.New("the line holds no JSON text")
		}
		return nil, err
	}
	switch token := token.(type) {
	case json.Delim:
		switch token {
		case '{':
			object := map[string]any{}
			for decoder.More() {
				key, err := decoder.Token()
				if err != nil {
					return nil, err
				}
				name, ok := key.(string)
				if !ok {
					return nil, errors.New("an object member name is not a string")
				}
				if _, seen := object[name]; seen {
					return nil, fmt.Errorf("the member %q appears twice in one object", name)
				}
				member, err := parseValue(decoder)
				if err != nil {
					return nil, err
				}
				object[name] = member
			}
			if _, err := decoder.Token(); err != nil {
				return nil, err
			}
			return object, nil
		case '[':
			array := []any{}
			for decoder.More() {
				item, err := parseValue(decoder)
				if err != nil {
					return nil, err
				}
				array = append(array, item)
			}
			if _, err := decoder.Token(); err != nil {
				return nil, err
			}
			return array, nil
		default:
			return nil, fmt.Errorf("unexpected %q", token)
		}
	default:
		return token, nil
	}
}

// Decode decodes a JSON text into a tree with json.Number numbers, without the strictness
// checks of ParseStrict.
func Decode(data []byte) (any, error) {
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	var value any
	if err := decoder.Decode(&value); err != nil {
		return nil, err
	}
	if _, err := decoder.Token(); err != io.EOF {
		return nil, errors.New("more than one JSON text")
	}
	return value, nil
}

// Kind names the JSON type of a decoded value, for messages.
func Kind(value any) string {
	switch value.(type) {
	case nil:
		return "null"
	case bool:
		return "boolean"
	case json.Number, float64, int, int64:
		return "number"
	case string:
		return "string"
	case []any:
		return "array"
	case map[string]any:
		return "object"
	default:
		return fmt.Sprintf("%T", value)
	}
}

// Rat is the exact value of a JSON number.
func Rat(number json.Number) (*big.Rat, bool) {
	return new(big.Rat).SetString(string(number))
}

// Equal reports whether two decoded values are the same JSON value: numbers are compared by
// value (1 equals 1.0), objects member by member, arrays item by item.
func Equal(a, b any) bool {
	switch a := a.(type) {
	case nil:
		return b == nil
	case bool:
		other, ok := b.(bool)
		return ok && a == other
	case string:
		other, ok := b.(string)
		return ok && a == other
	case json.Number:
		other, ok := b.(json.Number)
		if !ok {
			return false
		}
		x, okA := Rat(a)
		y, okB := Rat(other)
		if !okA || !okB {
			return string(a) == string(other)
		}
		return x.Cmp(y) == 0
	case []any:
		other, ok := b.([]any)
		if !ok || len(a) != len(other) {
			return false
		}
		for index := range a {
			if !Equal(a[index], other[index]) {
				return false
			}
		}
		return true
	case map[string]any:
		other, ok := b.(map[string]any)
		if !ok || len(a) != len(other) {
			return false
		}
		for key, value := range a {
			counterpart, present := other[key]
			if !present || !Equal(value, counterpart) {
				return false
			}
		}
		return true
	default:
		return false
	}
}

// EqualJSON reports whether two JSON texts hold the same value.
func EqualJSON(a, b []byte) bool {
	x, errA := Decode(a)
	y, errB := Decode(b)
	return errA == nil && errB == nil && Equal(x, y)
}

// Canonical is the RFC 8785 (JSON Canonicalization Scheme) form of a JSON text, as
// reins-core's `hash::canonical_json` writes it.
func Canonical(data []byte) ([]byte, error) {
	value, err := Decode(data)
	if err != nil {
		return nil, err
	}
	var out strings.Builder
	writeCanonical(&out, value)
	return []byte(out.String()), nil
}

// CanonicalValue is the RFC 8785 form of a decoded value.
func CanonicalValue(value any) string {
	var out strings.Builder
	writeCanonical(&out, value)
	return out.String()
}

// Digest is `sha256:` followed by the lowercase hexadecimal SHA-256 of data.
func Digest(data []byte) string {
	sum := sha256.Sum256(data)
	return "sha256:" + hex.EncodeToString(sum[:])
}

// ArgsHash is the `args_hash` of a JSON text: the digest of its canonical form.
func ArgsHash(data []byte) (string, error) {
	canonical, err := Canonical(data)
	if err != nil {
		return "", err
	}
	return Digest(canonical), nil
}

func writeCanonical(out *strings.Builder, value any) {
	switch value := value.(type) {
	case nil:
		out.WriteString("null")
	case bool:
		if value {
			out.WriteString("true")
		} else {
			out.WriteString("false")
		}
	case json.Number:
		out.WriteString(canonicalNumber(string(value)))
	case string:
		writeString(out, value)
	case []any:
		out.WriteByte('[')
		for index, item := range value {
			if index > 0 {
				out.WriteByte(',')
			}
			writeCanonical(out, item)
		}
		out.WriteByte(']')
	case map[string]any:
		keys := make([]string, 0, len(value))
		for key := range value {
			keys = append(keys, key)
		}
		sort.Slice(keys, func(i, j int) bool { return LessUTF16(keys[i], keys[j]) })
		out.WriteByte('{')
		for index, key := range keys {
			if index > 0 {
				out.WriteByte(',')
			}
			writeString(out, key)
			out.WriteByte(':')
			writeCanonical(out, value[key])
		}
		out.WriteByte('}')
	default:
		// Not a decoded tree; encode it first.
		data, err := json.Marshal(value)
		if err != nil {
			out.WriteString("null")
			return
		}
		decoded, err := Decode(data)
		if err != nil {
			out.WriteString("null")
			return
		}
		writeCanonical(out, decoded)
	}
}

// LessUTF16 orders strings by their UTF-16 code units, as RFC 8785 orders object members.
func LessUTF16(a, b string) bool {
	x := utf16.Encode([]rune(a))
	y := utf16.Encode([]rune(b))
	for index := 0; index < len(x) && index < len(y); index++ {
		if x[index] != y[index] {
			return x[index] < y[index]
		}
	}
	return len(x) < len(y)
}

func writeString(out *strings.Builder, text string) {
	out.WriteByte('"')
	for _, character := range text {
		switch character {
		case '"':
			out.WriteString(`\"`)
		case '\\':
			out.WriteString(`\\`)
		case '\b':
			out.WriteString(`\b`)
		case '\t':
			out.WriteString(`\t`)
		case '\n':
			out.WriteString(`\n`)
		case '\f':
			out.WriteString(`\f`)
		case '\r':
			out.WriteString(`\r`)
		default:
			if character < 0x20 {
				fmt.Fprintf(out, `\u%04x`, character)
			} else {
				out.WriteRune(character)
			}
		}
	}
	out.WriteByte('"')
}

// canonicalNumber writes a JSON number as reins-core does: integers that fit 64 bits exactly,
// every other number as ECMAScript writes the nearest double.
func canonicalNumber(text string) string {
	if !strings.ContainsAny(text, ".eE") {
		if integer, err := strconv.ParseInt(text, 10, 64); err == nil {
			return strconv.FormatInt(integer, 10)
		}
		if integer, err := strconv.ParseUint(text, 10, 64); err == nil {
			return strconv.FormatUint(integer, 10)
		}
	}
	value, err := strconv.ParseFloat(text, 64)
	if err != nil && !math.IsInf(value, 0) {
		return text
	}
	return ESNumber(value)
}

// ESNumber is ECMAScript's Number::toString for a double (ECMA-262, 6.1.6.1.20); non-finite
// values become null.
func ESNumber(value float64) string {
	if value == 0 {
		return "0"
	}
	if math.IsInf(value, 0) || math.IsNaN(value) {
		return "null"
	}
	sign := ""
	if value < 0 {
		sign = "-"
		value = -value
	}
	// The shortest digits that round-trip, as d.ddde±x.
	scientific := strconv.FormatFloat(value, 'e', -1, 64)
	mantissa, exponentText, _ := strings.Cut(scientific, "e")
	digits := strings.ReplaceAll(mantissa, ".", "")
	exponent, _ := strconv.Atoi(exponentText)
	k := len(digits)
	n := exponent + 1
	var body string
	switch {
	case k <= n && n <= 21:
		body = digits + strings.Repeat("0", n-k)
	case 0 < n && n <= 21:
		body = digits[:n] + "." + digits[n:]
	case -6 < n && n <= 0:
		body = "0." + strings.Repeat("0", -n) + digits
	default:
		e := n - 1
		exponentSign := "+"
		if e < 0 {
			exponentSign = "-"
			e = -e
		}
		if len(digits) == 1 {
			body = digits + "e" + exponentSign + strconv.Itoa(e)
		} else {
			body = digits[:1] + "." + digits[1:] + "e" + exponentSign + strconv.Itoa(e)
		}
	}
	return sign + body
}
