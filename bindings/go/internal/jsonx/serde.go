package jsonx

import (
	"encoding/json"
	"fmt"
	"math"
	"sort"
	"strconv"
	"strings"
	"unicode"
)

// SerdeText writes a decoded value (see Decode) the way the Rust reference implementation's
// serde_json writes it after parsing it: compact; object members sorted by their UTF-8 bytes;
// only '"', '\\' and control characters escaped (\b \t \n \f \r, others \u00xx); integer
// literals that fit an i64 or a u64 kept, every other number parsed as a double and written
// in the shortest form that round-trips, the way serde_json formats it ("1.0", "1e+21",
// "1.5e-7"). Script controllers use it to measure their journal exactly as the Rust ones do.
func SerdeText(value any) string {
	var out strings.Builder
	writeSerde(&out, value)
	return out.String()
}

func writeSerde(out *strings.Builder, value any) {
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
		out.WriteString(SerdeNumber(value.String()))
	case float64:
		out.WriteString(Ryu(value))
	case string:
		writeSerdeString(out, value)
	case []any:
		out.WriteByte('[')
		for index, item := range value {
			if index > 0 {
				out.WriteByte(',')
			}
			writeSerde(out, item)
		}
		out.WriteByte(']')
	case map[string]any:
		keys := make([]string, 0, len(value))
		for key := range value {
			keys = append(keys, key)
		}
		sort.Strings(keys)
		out.WriteByte('{')
		for index, key := range keys {
			if index > 0 {
				out.WriteByte(',')
			}
			writeSerdeString(out, key)
			out.WriteByte(':')
			writeSerde(out, value[key])
		}
		out.WriteByte('}')
	default:
		fmt.Fprintf(out, "%v", value)
	}
}

func writeSerdeString(out *strings.Builder, text string) {
	const hex = "0123456789abcdef"
	out.WriteByte('"')
	for index := 0; index < len(text); index++ {
		b := text[index]
		switch {
		case b == '"':
			out.WriteString(`\"`)
		case b == '\\':
			out.WriteString(`\\`)
		case b == '\b':
			out.WriteString(`\b`)
		case b == '\f':
			out.WriteString(`\f`)
		case b == '\n':
			out.WriteString(`\n`)
		case b == '\r':
			out.WriteString(`\r`)
		case b == '\t':
			out.WriteString(`\t`)
		case b < 0x20:
			out.WriteString(`\u00`)
			out.WriteByte(hex[b>>4])
			out.WriteByte(hex[b&0xF])
		default:
			out.WriteByte(b)
		}
	}
	out.WriteByte('"')
}

// SerdeNumber is how serde_json writes the number literal text after parsing it.
func SerdeNumber(text string) string {
	if !strings.ContainsAny(text, ".eE") {
		negative := strings.HasPrefix(text, "-")
		digits := strings.TrimPrefix(text, "-")
		if magnitude, err := strconv.ParseUint(digits, 10, 64); err == nil {
			switch {
			case !negative:
				return digits
			case magnitude == 0:
				return "-0.0"
			case magnitude <= 1<<63:
				return text
			}
		}
	}
	value, err := strconv.ParseFloat(text, 64)
	if err != nil && !math.IsInf(value, 0) {
		return text
	}
	return Ryu(value)
}

// Ryu formats a finite double as serde_json does: the shortest digits that round-trip (the
// ryu algorithm), in plain notation with ".0" for integers when the decimal exponent allows,
// otherwise in scientific notation with "e+" or "e-" and no padding.
func Ryu(value float64) string {
	if math.IsNaN(value) || math.IsInf(value, 0) {
		return "null"
	}
	var out strings.Builder
	if math.Signbit(value) {
		out.WriteByte('-')
		value = -value
	}
	if value == 0 {
		out.WriteString("0.0")
		return out.String()
	}
	// d.ddddde±x: the digits and the decimal exponent of the first digit.
	formatted := strconv.FormatFloat(value, 'e', -1, 64)
	mantissa, exponentText, _ := strings.Cut(formatted, "e")
	digits := strings.Replace(mantissa, ".", "", 1)
	exponent, _ := strconv.Atoi(exponentText)
	length := len(digits)
	kk := exponent + 1 // 10^(kk-1) <= value < 10^kk
	k := kk - length
	switch {
	case k >= 0 && kk <= 16:
		out.WriteString(digits)
		out.WriteString(strings.Repeat("0", k))
		out.WriteString(".0")
	case kk > 0 && kk <= 16:
		out.WriteString(digits[:kk])
		out.WriteByte('.')
		out.WriteString(digits[kk:])
	case kk > -5 && kk <= 0:
		out.WriteString("0.")
		out.WriteString(strings.Repeat("0", -kk))
		out.WriteString(digits)
	case length == 1:
		out.WriteString(digits)
		writeExponent(&out, kk-1)
	default:
		out.WriteString(digits[:1])
		out.WriteByte('.')
		out.WriteString(digits[1:])
		writeExponent(&out, kk-1)
	}
	return out.String()
}

func writeExponent(out *strings.Builder, exponent int) {
	out.WriteByte('e')
	if exponent >= 0 {
		out.WriteByte('+')
	}
	out.WriteString(strconv.Itoa(exponent))
}

// RustDebug quotes text the way Rust's {:?} formats a str: \0 \t \r \n \\ \" escaped,
// characters that are not printable or that extend a grapheme (Grapheme_Extend: Mn, Me and
// Other_Grapheme_Extend, such as U+09BE or U+FF9E) as \u{hex}, the rest as it is. Characters
// that one language's Unicode tables assign and the other's do not are escaped differently.
func RustDebug(text string) string {
	var out strings.Builder
	out.WriteByte('"')
	for _, r := range text {
		switch r {
		case 0:
			out.WriteString(`\0`)
		case '\t':
			out.WriteString(`\t`)
		case '\r':
			out.WriteString(`\r`)
		case '\n':
			out.WriteString(`\n`)
		case '\\':
			out.WriteString(`\\`)
		case '"':
			out.WriteString(`\"`)
		default:
			if !unicode.IsPrint(r) && r != ' ' || unicode.In(r, unicode.Mn, unicode.Me, unicode.Other_Grapheme_Extend) {
				fmt.Fprintf(&out, `\u{%x}`, r)
			} else {
				out.WriteRune(r)
			}
		}
	}
	out.WriteByte('"')
	return out.String()
}
