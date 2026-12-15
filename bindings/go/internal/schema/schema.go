// Package schema validates protocol messages against the JSON Schemas of the specification.
//
// The files under v1/ are byte copies of protocol/schema/*.schema.json; the package's tests fail
// when they drift (refresh them with `go generate ./internal/schema`). The validator implements
// the part of JSON Schema draft 2020-12 those schemas use: $ref within and across the files,
// type, const, enum, properties, required, additionalProperties, patternProperties,
// propertyNames, dependentRequired, minProperties, maxProperties, items, minItems, maxItems,
// uniqueItems, minLength, maxLength, pattern, minimum, maximum, allOf, anyOf, oneOf, not and
// if/then/else. Annotations are ignored. Nothing is ever fetched.
package schema

//go:generate go run ./sync

import (
	"embed"
	"encoding/json"
	"fmt"
	"math/big"
	"path"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"unicode/utf8"

	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

//go:embed v1/*.schema.json
var files embed.FS

// Files are the names of the embedded schema files.
var Files = []string{
	"adapter.schema.json",
	"common.schema.json",
	"config.schema.json",
	"controller.schema.json",
	"events.schema.json",
	"host.schema.json",
	"model.schema.json",
}

// Raw is the content of an embedded schema file.
func Raw(name string) ([]byte, error) {
	return files.ReadFile("v1/" + name)
}

// Validator holds the parsed schemas.
type Validator struct {
	documents map[string]any
	mu        sync.Mutex
	patterns  map[string]*regexp.Regexp
}

var (
	loaded     *Validator
	loadedErr  error
	loadedOnce sync.Once
)

// Default is the validator of the embedded schemas.
func Default() *Validator {
	loadedOnce.Do(func() {
		loaded, loadedErr = Load()
	})
	if loadedErr != nil {
		panic(loadedErr)
	}
	return loaded
}

// Load parses the embedded schemas.
func Load() (*Validator, error) {
	validator := &Validator{documents: map[string]any{}, patterns: map[string]*regexp.Regexp{}}
	for _, name := range Files {
		data, err := Raw(name)
		if err != nil {
			return nil, err
		}
		document, err := jsonx.Decode(data)
		if err != nil {
			return nil, fmt.Errorf("schema %s: %w", name, err)
		}
		validator.documents[name] = document
	}
	return validator, nil
}

// Issue is one reason a value does not validate.
type Issue struct {
	// Path is the JSON Pointer of the offending member within the validated value.
	Path string
	// Reason explains the problem.
	Reason string
}

// Error is the result of a failed validation: the issues, the most specific first.
type Error struct {
	Definition string
	Issues     []Issue
}

func (e *Error) Error() string {
	if len(e.Issues) == 0 {
		return "does not validate against " + e.Definition
	}
	issue := e.Issues[0]
	where := issue.Path
	if where == "" {
		where = "the message"
	}
	return fmt.Sprintf("%s: %s", where, issue.Reason)
}

// Path is the JSON Pointer of the first issue.
func (e *Error) Path() string {
	if len(e.Issues) == 0 {
		return ""
	}
	return e.Issues[0].Path
}

// Validate checks a decoded value (see package jsonx) against a definition written as
// `<file>#/$defs/<Name>`, for example `host.schema.json#/$defs/StartReply`. It returns nil or
// an *Error.
func (v *Validator) Validate(definition string, value any) error {
	file, pointer, _ := strings.Cut(definition, "#")
	node, err := v.resolve(file, pointer)
	if err != nil {
		return &Error{Definition: definition, Issues: []Issue{{Reason: err.Error()}}}
	}
	issues := v.evaluate(file, node, value, "")
	if len(issues) == 0 {
		return nil
	}
	sort.SliceStable(issues, func(i, j int) bool {
		return strings.Count(issues[i].Path, "/") > strings.Count(issues[j].Path, "/")
	})
	return &Error{Definition: definition, Issues: issues}
}

// ValidateJSON decodes data and validates it.
func (v *Validator) ValidateJSON(definition string, data []byte) error {
	value, err := jsonx.Decode(data)
	if err != nil {
		return &Error{Definition: definition, Issues: []Issue{{Reason: err.Error()}}}
	}
	return v.Validate(definition, value)
}

// Def is the definition `<file>#/$defs/<name>`.
func Def(file, name string) string {
	return file + "#/$defs/" + name
}

func (v *Validator) resolve(file, pointer string) (any, error) {
	document, ok := v.documents[file]
	if !ok {
		return nil, fmt.Errorf("no schema file %q", file)
	}
	node := document
	if pointer == "" || pointer == "/" {
		return node, nil
	}
	for _, segment := range strings.Split(strings.TrimPrefix(pointer, "/"), "/") {
		segment = strings.ReplaceAll(strings.ReplaceAll(segment, "~1", "/"), "~0", "~")
		object, ok := node.(map[string]any)
		if !ok {
			return nil, fmt.Errorf("the pointer %s#%s does not resolve", file, pointer)
		}
		node, ok = object[segment]
		if !ok {
			return nil, fmt.Errorf("the pointer %s#%s does not resolve", file, pointer)
		}
	}
	return node, nil
}

func (v *Validator) pattern(text string) (*regexp.Regexp, error) {
	v.mu.Lock()
	defer v.mu.Unlock()
	if compiled, ok := v.patterns[text]; ok {
		return compiled, nil
	}
	compiled, err := regexp.Compile(text)
	if err != nil {
		return nil, err
	}
	v.patterns[text] = compiled
	return compiled, nil
}

func pointerAppend(base, segment string) string {
	segment = strings.ReplaceAll(strings.ReplaceAll(segment, "~", "~0"), "/", "~1")
	return base + "/" + segment
}

func issue(path, format string, args ...any) []Issue {
	return []Issue{{Path: path, Reason: fmt.Sprintf(format, args...)}}
}

// evaluate returns the issues of value against the schema node, which belongs to file.
func (v *Validator) evaluate(file string, node any, value any, at string) []Issue {
	switch node := node.(type) {
	case bool:
		if node {
			return nil
		}
		return issue(at, "no value is allowed here")
	case map[string]any:
		return v.evaluateObject(file, node, value, at)
	default:
		return issue(at, "the schema is not an object")
	}
}

func (v *Validator) evaluateObject(file string, schema map[string]any, value any, at string) []Issue {
	var issues []Issue
	if ref, ok := schema["$ref"].(string); ok {
		target, pointer, _ := strings.Cut(ref, "#")
		targetFile := file
		if target != "" {
			targetFile = path.Base(target)
		}
		node, err := v.resolve(targetFile, pointer)
		if err != nil {
			return issue(at, "%v", err)
		}
		issues = append(issues, v.evaluate(targetFile, node, value, at)...)
	}
	if expected, ok := schema["type"]; ok {
		if !typeMatches(expected, value) {
			return append(issues, issue(at, "must be %s, not %s", describeType(expected), jsonx.Kind(value))...)
		}
	}
	if constant, ok := schema["const"]; ok && !jsonx.Equal(constant, value) {
		issues = append(issues, issue(at, "must be %s", jsonx.CanonicalValue(constant))...)
	}
	if options, ok := schema["enum"].([]any); ok {
		found := false
		for _, option := range options {
			if jsonx.Equal(option, value) {
				found = true
				break
			}
		}
		if !found {
			issues = append(issues, issue(at, "must be one of %s", jsonx.CanonicalValue(options))...)
		}
	}
	switch value := value.(type) {
	case string:
		issues = append(issues, v.stringKeywords(schema, value, at)...)
	case json.Number:
		issues = append(issues, numberKeywords(schema, value, at)...)
	case []any:
		issues = append(issues, v.arrayKeywords(file, schema, value, at)...)
	case map[string]any:
		issues = append(issues, v.objectKeywords(file, schema, value, at)...)
	}
	if all, ok := schema["allOf"].([]any); ok {
		for _, branch := range all {
			issues = append(issues, v.evaluate(file, branch, value, at)...)
		}
	}
	if anyOf, ok := schema["anyOf"].([]any); ok {
		var closest []Issue
		matched := false
		for _, branch := range anyOf {
			branchIssues := v.evaluate(file, branch, value, at)
			if len(branchIssues) == 0 {
				matched = true
				break
			}
			closest = closer(closest, branchIssues)
		}
		if !matched {
			issues = append(issues, closest...)
			issues = append(issues, issue(at, "matches none of the allowed forms")...)
		}
	}
	if oneOf, ok := schema["oneOf"].([]any); ok {
		var closest []Issue
		matches := 0
		for _, branch := range oneOf {
			branchIssues := v.evaluate(file, branch, value, at)
			if len(branchIssues) == 0 {
				matches++
			} else {
				closest = closer(closest, branchIssues)
			}
		}
		switch {
		case matches == 0:
			issues = append(issues, closest...)
			issues = append(issues, issue(at, "matches none of the allowed forms")...)
		case matches > 1:
			issues = append(issues, issue(at, "matches more than one of the exclusive forms")...)
		}
	}
	if not, ok := schema["not"]; ok {
		if len(v.evaluate(file, not, value, at)) == 0 {
			issues = append(issues, issue(at, "matches a form that is not allowed")...)
		}
	}
	if condition, ok := schema["if"]; ok {
		if len(v.evaluate(file, condition, value, at)) == 0 {
			if then, ok := schema["then"]; ok {
				issues = append(issues, v.evaluate(file, then, value, at)...)
			}
		} else if otherwise, ok := schema["else"]; ok {
			issues = append(issues, v.evaluate(file, otherwise, value, at)...)
		}
	}
	return issues
}

// closer keeps the issues that reach deeper into the value: they usually belong to the branch
// that was meant.
func closer(current, candidate []Issue) []Issue {
	depth := func(issues []Issue) int {
		best := -1
		for _, issue := range issues {
			if d := strings.Count(issue.Path, "/"); d > best {
				best = d
			}
		}
		return best
	}
	if current == nil || depth(candidate) > depth(current) {
		return candidate
	}
	return current
}

func typeMatches(expected any, value any) bool {
	switch expected := expected.(type) {
	case string:
		return isType(expected, value)
	case []any:
		for _, option := range expected {
			if name, ok := option.(string); ok && isType(name, value) {
				return true
			}
		}
	}
	return false
}

func describeType(expected any) string {
	switch expected := expected.(type) {
	case string:
		return "a JSON " + expected
	case []any:
		names := make([]string, 0, len(expected))
		for _, option := range expected {
			names = append(names, fmt.Sprint(option))
		}
		return "a JSON " + strings.Join(names, " or ")
	}
	return "of the declared type"
}

func isType(name string, value any) bool {
	switch name {
	case "null":
		return value == nil
	case "boolean":
		_, ok := value.(bool)
		return ok
	case "string":
		_, ok := value.(string)
		return ok
	case "number":
		_, ok := value.(json.Number)
		return ok
	case "integer":
		number, ok := value.(json.Number)
		if !ok {
			return false
		}
		rational, ok := jsonx.Rat(number)
		return ok && rational.IsInt()
	case "array":
		_, ok := value.([]any)
		return ok
	case "object":
		_, ok := value.(map[string]any)
		return ok
	}
	return false
}

func integer(node any) (int, bool) {
	number, ok := node.(json.Number)
	if !ok {
		return 0, false
	}
	parsed, err := strconv.Atoi(string(number))
	return parsed, err == nil
}

func (v *Validator) stringKeywords(schema map[string]any, value string, at string) []Issue {
	var issues []Issue
	length := utf8.RuneCountInString(value)
	if minimum, ok := integer(schema["minLength"]); ok && length < minimum {
		issues = append(issues, issue(at, "must have at least %d characters", minimum)...)
	}
	if maximum, ok := integer(schema["maxLength"]); ok && length > maximum {
		issues = append(issues, issue(at, "must have at most %d characters", maximum)...)
	}
	if text, ok := schema["pattern"].(string); ok {
		compiled, err := v.pattern(text)
		if err != nil {
			issues = append(issues, issue(at, "the schema pattern %q does not compile: %v", text, err)...)
		} else if !compiled.MatchString(value) {
			issues = append(issues, issue(at, "must match %s", text)...)
		}
	}
	return issues
}

func numberKeywords(schema map[string]any, value json.Number, at string) []Issue {
	var issues []Issue
	rational, ok := jsonx.Rat(value)
	if !ok {
		return issue(at, "is not a number")
	}
	compare := func(keyword string) (*big.Rat, bool) {
		bound, ok := schema[keyword].(json.Number)
		if !ok {
			return nil, false
		}
		return jsonx.Rat(bound)
	}
	if minimum, ok := compare("minimum"); ok && rational.Cmp(minimum) < 0 {
		issues = append(issues, issue(at, "must be at least %s", minimum.RatString())...)
	}
	if maximum, ok := compare("maximum"); ok && rational.Cmp(maximum) > 0 {
		issues = append(issues, issue(at, "must be at most %s", maximum.RatString())...)
	}
	return issues
}

func (v *Validator) arrayKeywords(file string, schema map[string]any, value []any, at string) []Issue {
	var issues []Issue
	if minimum, ok := integer(schema["minItems"]); ok && len(value) < minimum {
		issues = append(issues, issue(at, "must have at least %d items", minimum)...)
	}
	if maximum, ok := integer(schema["maxItems"]); ok && len(value) > maximum {
		issues = append(issues, issue(at, "must have at most %d items", maximum)...)
	}
	if unique, ok := schema["uniqueItems"].(bool); ok && unique {
		for i := range value {
			for j := i + 1; j < len(value); j++ {
				if jsonx.Equal(value[i], value[j]) {
					issues = append(issues, issue(pointerAppend(at, strconv.Itoa(j)), "repeats item %d", i)...)
				}
			}
		}
	}
	if items, ok := schema["items"]; ok {
		for index, item := range value {
			issues = append(issues, v.evaluate(file, items, item, pointerAppend(at, strconv.Itoa(index)))...)
		}
	}
	return issues
}

func (v *Validator) objectKeywords(file string, schema map[string]any, value map[string]any, at string) []Issue {
	var issues []Issue
	if required, ok := schema["required"].([]any); ok {
		for _, name := range required {
			if name, ok := name.(string); ok {
				if _, present := value[name]; !present {
					issues = append(issues, issue(pointerAppend(at, name), "is required")...)
				}
			}
		}
	}
	if minimum, ok := integer(schema["minProperties"]); ok && len(value) < minimum {
		issues = append(issues, issue(at, "must have at least %d members", minimum)...)
	}
	if maximum, ok := integer(schema["maxProperties"]); ok && len(value) > maximum {
		issues = append(issues, issue(at, "must have at most %d members", maximum)...)
	}
	if dependent, ok := schema["dependentRequired"].(map[string]any); ok {
		for name, needs := range dependent {
			if _, present := value[name]; !present {
				continue
			}
			list, _ := needs.([]any)
			for _, other := range list {
				if other, ok := other.(string); ok {
					if _, present := value[other]; !present {
						issues = append(issues, issue(pointerAppend(at, other), "is required with %s", name)...)
					}
				}
			}
		}
	}
	properties, _ := schema["properties"].(map[string]any)
	patternProperties, _ := schema["patternProperties"].(map[string]any)
	additional, hasAdditional := schema["additionalProperties"]
	names := schema["propertyNames"]
	keys := make([]string, 0, len(value))
	for key := range value {
		keys = append(keys, key)
	}
	sort.Strings(keys)
	for _, key := range keys {
		member := value[key]
		where := pointerAppend(at, key)
		if names != nil {
			if nameIssues := v.evaluate(file, names, key, where); len(nameIssues) > 0 {
				issues = append(issues, issue(where, "is not an allowed member name: %s", nameIssues[0].Reason)...)
			}
		}
		matched := false
		if property, ok := properties[key]; ok {
			matched = true
			issues = append(issues, v.evaluate(file, property, member, where)...)
		}
		for text, property := range patternProperties {
			compiled, err := v.pattern(text)
			if err != nil {
				issues = append(issues, issue(where, "the schema pattern %q does not compile: %v", text, err)...)
				continue
			}
			if compiled.MatchString(key) {
				matched = true
				issues = append(issues, v.evaluate(file, property, member, where)...)
			}
		}
		if !matched && hasAdditional {
			if allowed, ok := additional.(bool); ok && !allowed {
				issues = append(issues, issue(where, "is not a member of this object")...)
			} else if !ok {
				issues = append(issues, v.evaluate(file, additional, member, where)...)
			}
		}
	}
	return issues
}
