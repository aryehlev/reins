// Package ini parses a small INI dialect and writes it back in a canonical form.
//
// The dialect, line by line (lines end at LF; one CR before it is dropped; spaces and tabs
// around a line are ignored):
//
//   - an empty line, or one that starts with ';' or '#', is ignored;
//   - "[name]" opens a section; a section opened again continues where it was;
//   - "key = value" sets a key of the current section, or of the unnamed section before the
//     first header; setting a key again replaces its value and keeps its position;
//   - a value in double quotes may use the escapes \\ \" \n \t \r and \xHH (ASCII only), and
//     may be followed by a comment; an unquoted value ends at " ;" or " #".
//
// Section names and keys use the characters A-Z a-z 0-9 _ . - (section names also spaces
// inside). Parse stops at the first error and reports its line.
package ini

import (
	"bytes"
	"fmt"
	"strings"
	"unicode/utf8"
)

// File is a parsed document: its sections in the order they first appear. Keys before the
// first section header belong to the section named "".
type File struct {
	Sections []*Section
}

// Section is a named list of keys in the order they first appear.
type Section struct {
	Name string
	Keys []Key
}

// Key is one key and its value.
type Key struct {
	Name  string
	Value string
}

// Error is a parse error with its 1-based line number.
type Error struct {
	Line    int
	Message string
}

func (e *Error) Error() string { return fmt.Sprintf("line %d: %s", e.Line, e.Message) }

// Parse parses a document.
func Parse(data []byte) (*File, error) {
	file := &File{}
	var current *Section
	lines := bytes.Split(data, []byte("\n"))
	if len(lines) > 0 && len(lines[len(lines)-1]) == 0 {
		lines = lines[:len(lines)-1]
	}
	for index, raw := range lines {
		number := index + 1
		raw = bytes.TrimSuffix(raw, []byte("\r"))
		if !utf8.Valid(raw) {
			return nil, &Error{number, "invalid UTF-8"}
		}
		line := strings.Trim(string(raw), " \t")
		switch {
		case line == "" || line[0] == ';' || line[0] == '#':
			continue
		case line[0] == '[':
			if line[len(line)-1] != ']' {
				return nil, &Error{number, "unterminated section header"}
			}
			name := strings.Trim(line[1:len(line)-1], " \t")
			if name == "" {
				return nil, &Error{number, "empty section name"}
			}
			if !validName(name, true) {
				return nil, &Error{number, "invalid section name " + Quote(name)}
			}
			current = file.section(name)
		default:
			equals := strings.IndexByte(line, '=')
			if equals < 0 {
				return nil, &Error{number, "expected key = value"}
			}
			name := strings.Trim(line[:equals], " \t")
			if name == "" {
				return nil, &Error{number, "empty key"}
			}
			if !validName(name, false) {
				return nil, &Error{number, "invalid key " + Quote(name)}
			}
			value, message := parseValue(strings.Trim(line[equals+1:], " \t"))
			if message != "" {
				return nil, &Error{number, message}
			}
			if current == nil {
				current = file.section("")
			}
			current.set(name, value)
		}
	}
	return file, nil
}

func (f *File) section(name string) *Section {
	for _, section := range f.Sections {
		if section.Name == name {
			return section
		}
	}
	section := &Section{Name: name}
	f.Sections = append(f.Sections, section)
	return section
}

func (s *Section) set(name, value string) {
	for i := range s.Keys {
		if s.Keys[i].Name == name {
			s.Keys[i].Value = value
			return
		}
	}
	s.Keys = append(s.Keys, Key{name, value})
}

func validName(name string, section bool) bool {
	for i := 0; i < len(name); i++ {
		c := name[i]
		switch {
		case 'a' <= c && c <= 'z', 'A' <= c && c <= 'Z', '0' <= c && c <= '9', c == '_', c == '.', c == '-':
		case c == ' ' && section:
		default:
			return false
		}
	}
	return true
}

// parseValue returns the value of a trimmed value text, or an error message.
func parseValue(text string) (string, string) {
	if !strings.HasPrefix(text, `"`) {
		for i := 1; i < len(text); i++ {
			if (text[i] == ';' || text[i] == '#') && (text[i-1] == ' ' || text[i-1] == '\t') {
				return strings.TrimRight(text[:i], " \t"), ""
			}
		}
		return text, ""
	}
	var value strings.Builder
	for i := 1; i < len(text); i++ {
		c := text[i]
		switch c {
		case '"':
			rest := strings.TrimLeft(text[i+1:], " \t")
			if rest != "" && rest[0] != ';' && rest[0] != '#' {
				return "", "unexpected text after string"
			}
			return value.String(), ""
		case '\\':
			if i+1 >= len(text) {
				return "", "unterminated string"
			}
			i++
			switch text[i] {
			case '\\', '"':
				value.WriteByte(text[i])
			case 'n':
				value.WriteByte('\n')
			case 't':
				value.WriteByte('\t')
			case 'r':
				value.WriteByte('\r')
			case 'x':
				if i+2 >= len(text) || hex(text[i+1]) < 0 || hex(text[i+2]) < 0 {
					return "", "escape \\x needs two hexadecimal digits"
				}
				b := hex(text[i+1])<<4 | hex(text[i+2])
				if b >= 0x80 {
					return "", fmt.Sprintf("escape \\x%c%c is not ASCII", text[i+1], text[i+2])
				}
				value.WriteByte(byte(b))
				i += 2
			default:
				return "", "unknown escape " + Quote(`\`+string(text[i]))
			}
		default:
			value.WriteByte(c)
		}
	}
	return "", "unterminated string"
}

func hex(c byte) int {
	switch {
	case '0' <= c && c <= '9':
		return int(c - '0')
	case 'a' <= c && c <= 'f':
		return int(c-'a') + 10
	case 'A' <= c && c <= 'F':
		return int(c-'A') + 10
	}
	return -1
}

// Dump writes the document in canonical form: the unnamed section's keys first, then every
// named section as "[name]" followed by its keys, one `key = "value"` per line.
func (f *File) Dump() string {
	var out strings.Builder
	for _, section := range f.Sections {
		if section.Name != "" {
			out.WriteString("[" + section.Name + "]\n")
		}
		for _, key := range section.Keys {
			out.WriteString(key.Name + " = " + Quote(key.Value) + "\n")
		}
	}
	return out.String()
}

// Quote writes s in double quotes. Backslash, the double quote, LF, CR and tab are escaped as
// \\ \" \n \r \t, every other byte below 0x20 and 0x7f as \xHH (lowercase); everything else,
// UTF-8 included, is written as it is.
func Quote(s string) string {
	var out strings.Builder
	out.WriteByte('"')
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case c == '\\' || c == '"':
			out.WriteByte('\\')
			out.WriteByte(c)
		case c == '\n':
			out.WriteString(`\n`)
		case c == '\r':
			out.WriteString(`\r`)
		case c == '\t':
			out.WriteString(`\t`)
		case c < 0x20 || c == 0x7f:
			fmt.Fprintf(&out, `\x%02x`, c)
		default:
			out.WriteByte(c)
		}
	}
	out.WriteByte('"')
	return out.String()
}
