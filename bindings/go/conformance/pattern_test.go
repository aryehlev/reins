package conformance

// The scenario format's templates and patterns (conformance/README.md, "Templates" and
// "Patterns"). JSON values are decoded with UseNumber, so numbers are json.Number.

import (
	"bytes"
	"encoding/json"
	"fmt"
	"math/big"
	"sort"
	"strconv"
	"strings"
	"unicode/utf8"
)

// vars holds what earlier steps saved.
type vars map[string]any

var templateNames = map[string]bool{"$var": true, "$repeat": true, "$from": true}

var matcherNames = map[string]bool{
	"$any": true, "$absent": true, "$type": true, "$contains": true, "$exact": true, "$len": true, "$prefix": true,
}

// decodeJSON decodes one JSON value with numbers kept as json.Number.
func decodeJSON(data []byte) (any, error) {
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	var value any
	if err := decoder.Decode(&value); err != nil {
		return nil, err
	}
	if decoder.More() {
		return nil, fmt.Errorf("more than one JSON value")
	}
	return value, nil
}

// toJSON re-encodes any Go value (a binding's struct, for instance) as a decoded JSON value.
func toJSON(value any) (any, error) {
	data, err := json.Marshal(value)
	if err != nil {
		return nil, err
	}
	return decodeJSON(data)
}

func mustJSON(value any) []byte {
	data, err := json.Marshal(value)
	if err != nil {
		panic(err)
	}
	return data
}

// keyword returns the member of a one-member object whose name starts with "$".
func keyword(value any) (string, any, bool) {
	object, ok := value.(map[string]any)
	if !ok || len(object) != 1 {
		return "", nil, false
	}
	for name, argument := range object {
		if strings.HasPrefix(name, "$") {
			return name, argument, true
		}
	}
	return "", nil, false
}

// expand replaces templates: {"$var": name}, {"$repeat": [text, n]} and, where from is not
// nil, {"$from": pointer}.
func expand(value any, saved vars, from any) (any, error) {
	if name, argument, ok := keyword(value); ok && templateNames[name] {
		return template(name, argument, saved, from)
	}
	switch value := value.(type) {
	case []any:
		items := make([]any, len(value))
		for index, item := range value {
			expanded, err := expand(item, saved, from)
			if err != nil {
				return nil, err
			}
			items[index] = expanded
		}
		return items, nil
	case map[string]any:
		object := make(map[string]any, len(value))
		for key, item := range value {
			expanded, err := expand(item, saved, from)
			if err != nil {
				return nil, err
			}
			object[key] = expanded
		}
		return object, nil
	default:
		return value, nil
	}
}

func template(name string, argument any, saved vars, from any) (any, error) {
	switch name {
	case "$var":
		key, _ := argument.(string)
		value, ok := saved[key]
		if !ok {
			return nil, fmt.Errorf("no step saved the variable %q", key)
		}
		return value, nil
	case "$repeat":
		pair, _ := argument.([]any)
		if len(pair) == 2 {
			text, textOK := pair[0].(string)
			count, countErr := asInt(pair[1])
			if textOK && countErr == nil && count >= 0 {
				return strings.Repeat(text, int(count)), nil
			}
		}
		return nil, fmt.Errorf("$repeat takes [text, count], not %v", argument)
	default: // $from
		if from == nil {
			return nil, fmt.Errorf("$from is only allowed in host replies and in the fake runtime's messages")
		}
		pointerText, _ := argument.(string)
		value, ok := pointer(from, pointerText)
		if !ok {
			return nil, fmt.Errorf("$from %q: the request has no such member", pointerText)
		}
		return value, nil
	}
}

// pointer resolves a JSON Pointer (RFC 6901).
func pointer(document any, path string) (any, bool) {
	if path == "" {
		return document, true
	}
	if !strings.HasPrefix(path, "/") {
		return nil, false
	}
	current := document
	for _, token := range strings.Split(path[1:], "/") {
		token = strings.ReplaceAll(strings.ReplaceAll(token, "~1", "/"), "~0", "~")
		switch node := current.(type) {
		case map[string]any:
			next, ok := node[token]
			if !ok {
				return nil, false
			}
			current = next
		case []any:
			index, err := strconv.Atoi(token)
			if err != nil || index < 0 || index >= len(node) {
				return nil, false
			}
			current = node[index]
		default:
			return nil, false
		}
	}
	return current, true
}

func asInt(value any) (int64, error) {
	switch value := value.(type) {
	case json.Number:
		return value.Int64()
	case float64:
		if value == float64(int64(value)) {
			return int64(value), nil
		}
	case int:
		return int64(value), nil
	case int64:
		return value, nil
	}
	return 0, fmt.Errorf("not an integer: %v", value)
}

func asNumber(value any) (*big.Float, bool) {
	var text string
	switch value := value.(type) {
	case json.Number:
		text = value.String()
	case float64:
		text = strconv.FormatFloat(value, 'g', -1, 64)
	case int:
		text = strconv.Itoa(value)
	case int64:
		text = strconv.FormatInt(value, 10)
	default:
		return nil, false
	}
	number, _, err := big.ParseFloat(text, 10, 256, big.ToNearestEven)
	return number, err == nil
}

// equal compares JSON values, numbers by value.
func equal(left, right any) bool {
	if a, ok := asNumber(left); ok {
		b, ok := asNumber(right)
		return ok && a.Cmp(b) == 0
	}
	switch left := left.(type) {
	case []any:
		right, ok := right.([]any)
		if !ok || len(left) != len(right) {
			return false
		}
		for index := range left {
			if !equal(left[index], right[index]) {
				return false
			}
		}
		return true
	case map[string]any:
		right, ok := right.(map[string]any)
		if !ok || len(left) != len(right) {
			return false
		}
		for key, item := range left {
			other, ok := right[key]
			if !ok || !equal(item, other) {
				return false
			}
		}
		return true
	default:
		return left == right
	}
}

func typeName(value any) string {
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
	}
	return fmt.Sprintf("%T", value)
}

func short(value any) string {
	data, err := json.Marshal(value)
	if err != nil {
		return fmt.Sprint(value)
	}
	text := string(data)
	if utf8.RuneCountInString(text) > 300 {
		runes := []rune(text)
		return fmt.Sprintf("%s... (%d bytes)", string(runes[:300]), len(text))
	}
	return text
}

// check matches actual (present false: the member is absent) against pattern; the error says
// where the first mismatch is.
func check(pattern, actual any, present bool, path string) error {
	return checkMode(pattern, actual, present, path, false)
}

// checkMode is check; strict (inside $exact) also refuses object members the pattern does not
// list.
func checkMode(pattern, actual any, present bool, path string, strict bool) error {
	at := path
	if at == "" {
		at = "/"
	}
	if name, argument, ok := keyword(pattern); ok {
		if matcherNames[name] {
			return matcher(name, argument, actual, present, at, strict)
		}
		if templateNames[name] {
			return fmt.Errorf("%s: the template %s was not expanded", at, name)
		}
		return fmt.Errorf("%s: unknown matcher %s", at, name)
	}
	if !present {
		return fmt.Errorf("%s: missing, expected %s", at, short(pattern))
	}
	switch expected := pattern.(type) {
	case map[string]any:
		object, ok := actual.(map[string]any)
		if !ok {
			return fmt.Errorf("%s: expected %s, got %s", at, short(pattern), short(actual))
		}
		keys := make([]string, 0, len(expected))
		for key := range expected {
			keys = append(keys, key)
		}
		sort.Strings(keys)
		for _, key := range keys {
			value, has := object[key]
			escaped := strings.ReplaceAll(strings.ReplaceAll(key, "~", "~0"), "/", "~1")
			if err := checkMode(expected[key], value, has, path+"/"+escaped, strict); err != nil {
				return err
			}
		}
		if strict {
			extra := []string{}
			for key := range object {
				if _, listed := expected[key]; !listed {
					extra = append(extra, key)
				}
			}
			if len(extra) > 0 {
				sort.Strings(extra)
				return fmt.Errorf("%s: unexpected members %s in %s", at, strings.Join(extra, ", "), short(actual))
			}
		}
		return nil
	case []any:
		items, ok := actual.([]any)
		if !ok {
			return fmt.Errorf("%s: expected %s, got %s", at, short(pattern), short(actual))
		}
		if len(items) != len(expected) {
			return fmt.Errorf("%s: expected %d items, got %d: %s", at, len(expected), len(items), short(actual))
		}
		for index := range expected {
			if err := checkMode(expected[index], items[index], true, fmt.Sprintf("%s/%d", path, index), strict); err != nil {
				return err
			}
		}
		return nil
	default:
		if equal(pattern, actual) {
			return nil
		}
		return fmt.Errorf("%s: expected %s, got %s", at, short(pattern), short(actual))
	}
}

func matcher(name string, argument, actual any, present bool, at string, strict bool) error {
	if name == "$absent" {
		if present {
			return fmt.Errorf("%s: expected no member, got %s", at, short(actual))
		}
		return nil
	}
	if !present {
		return fmt.Errorf("%s: missing, expected %s %s", at, name, short(argument))
	}
	switch name {
	case "$any":
		return nil
	case "$type":
		wanted, _ := argument.(string)
		got := typeName(actual)
		if wanted == "integer" {
			if _, err := asInt(actual); err == nil && got == "number" {
				return nil
			}
		} else if wanted == got {
			return nil
		}
		return fmt.Errorf("%s: expected a %s, got %s", at, wanted, short(actual))
	case "$contains":
		items, ok := actual.([]any)
		if !ok {
			return fmt.Errorf("%s: expected an array, got %s", at, short(actual))
		}
		for _, item := range items {
			if checkMode(argument, item, true, at, strict) == nil {
				return nil
			}
		}
		return fmt.Errorf("%s: no item matches %s: %s", at, short(argument), short(actual))
	case "$exact":
		return checkMode(argument, actual, true, at, true)
	case "$len":
		var length int
		switch actual := actual.(type) {
		case string:
			length = utf8.RuneCountInString(actual)
		case []any:
			length = len(actual)
		case map[string]any:
			length = len(actual)
		default:
			return fmt.Errorf("%s: $len of a %s", at, typeName(actual))
		}
		wanted, err := asInt(argument)
		if err != nil || wanted != int64(length) {
			return fmt.Errorf("%s: expected length %v, got %d", at, argument, length)
		}
		return nil
	default: // $prefix
		prefix, _ := argument.(string)
		text, ok := actual.(string)
		if !ok || !strings.HasPrefix(text, prefix) {
			return fmt.Errorf("%s: expected a string starting with %q, got %s", at, prefix, short(actual))
		}
		return nil
	}
}
