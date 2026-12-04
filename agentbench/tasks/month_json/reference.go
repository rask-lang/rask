// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"regexp"
	"strconv"
	"strings"
)

type kind int

const (
	null kind = iota
	boolean
	number
	str
	array
	object
)

// value is a parsed JSON value. text holds a number's digits, a string's
// contents, or "true"/"false"; items holds array elements or object member
// values, with keys alongside for objects (in document order).
type value struct {
	kind  kind
	text  string
	items []value
	keys  []string
}

type parser struct {
	s   string
	pos int
}

func (p *parser) skipSpace() {
	for p.pos < len(p.s) && strings.IndexByte(" \t\n\r", p.s[p.pos]) >= 0 {
		p.pos++
	}
}

func (p *parser) eat(c byte) bool {
	p.skipSpace()
	if p.pos < len(p.s) && p.s[p.pos] == c {
		p.pos++
		return true
	}
	return false
}

func (p *parser) value() (value, bool) {
	p.skipSpace()
	if p.pos >= len(p.s) {
		return value{}, false
	}
	switch c := p.s[p.pos]; {
	case c == '{':
		return p.object()
	case c == '[':
		return p.array()
	case c == '"':
		s, ok := p.str()
		return value{kind: str, text: s}, ok
	case c == '-' || (c >= '0' && c <= '9'):
		return p.number()
	}
	for _, lit := range []string{"true", "false", "null"} {
		if strings.HasPrefix(p.s[p.pos:], lit) {
			p.pos += len(lit)
			if lit == "null" {
				return value{kind: null}, true
			}
			return value{kind: boolean, text: lit}, true
		}
	}
	return value{}, false
}

func (p *parser) number() (value, bool) {
	start := p.pos
	if p.s[p.pos] == '-' {
		p.pos++
	}
	digitsFrom := p.pos
	for p.pos < len(p.s) && p.s[p.pos] >= '0' && p.s[p.pos] <= '9' {
		p.pos++
	}
	digits := p.s[digitsFrom:p.pos]
	if digits == "" || (len(digits) > 1 && digits[0] == '0') {
		return value{}, false
	}
	text := p.s[start:p.pos]
	if text == "-0" {
		text = "0"
	}
	return value{kind: number, text: text}, true
}

func (p *parser) str() (string, bool) {
	p.pos++ // opening quote
	var sb strings.Builder
	for p.pos < len(p.s) {
		c := p.s[p.pos]
		p.pos++
		switch {
		case c == '"':
			return sb.String(), true
		case c == '\\':
			if p.pos >= len(p.s) || (p.s[p.pos] != '"' && p.s[p.pos] != '\\') {
				return "", false
			}
			sb.WriteByte(p.s[p.pos])
			p.pos++
		case c < 0x20:
			return "", false
		default:
			sb.WriteByte(c)
		}
	}
	return "", false
}

func (p *parser) array() (value, bool) {
	v := value{kind: array}
	p.pos++ // [
	if p.eat(']') {
		return v, true
	}
	for {
		item, ok := p.value()
		if !ok {
			return value{}, false
		}
		v.items = append(v.items, item)
		if p.eat(']') {
			return v, true
		}
		if !p.eat(',') {
			return value{}, false
		}
	}
}

func (p *parser) object() (value, bool) {
	v := value{kind: object}
	p.pos++ // {
	if p.eat('}') {
		return v, true
	}
	for {
		p.skipSpace()
		if p.pos >= len(p.s) || p.s[p.pos] != '"' {
			return value{}, false
		}
		key, ok := p.str()
		if !ok || !p.eat(':') {
			return value{}, false
		}
		item, ok := p.value()
		if !ok {
			return value{}, false
		}
		v.keys = append(v.keys, key)
		v.items = append(v.items, item)
		if p.eat('}') {
			return v, true
		}
		if !p.eat(',') {
			return value{}, false
		}
	}
}

func quote(s string) string {
	s = strings.ReplaceAll(s, `\`, `\\`)
	return `"` + strings.ReplaceAll(s, `"`, `\"`) + `"`
}

func (v value) encode(sb *strings.Builder) {
	switch v.kind {
	case null:
		sb.WriteString("null")
	case boolean, number:
		sb.WriteString(v.text)
	case str:
		sb.WriteString(quote(v.text))
	case array:
		sb.WriteByte('[')
		for i, item := range v.items {
			if i > 0 {
				sb.WriteByte(',')
			}
			item.encode(sb)
		}
		sb.WriteByte(']')
	case object:
		sb.WriteByte('{')
		for i, item := range v.items {
			if i > 0 {
				sb.WriteByte(',')
			}
			sb.WriteString(quote(v.keys[i]))
			sb.WriteByte(':')
			item.encode(sb)
		}
		sb.WriteByte('}')
	}
}

var step = regexp.MustCompile(`\.([A-Za-z_][A-Za-z0-9_]*)|\[(\d+)\]`)

func query(root value, q string) (value, bool) {
	cur := root
	for _, m := range step.FindAllStringSubmatch(q, -1) {
		key, index := m[1], m[2]
		found := false
		if key != "" && cur.kind == object {
			for i, k := range cur.keys {
				if k == key {
					cur, found = cur.items[i], true
					break
				}
			}
		} else if index != "" && cur.kind == array {
			if n, err := strconv.Atoi(index); err == nil && n < len(cur.items) {
				cur, found = cur.items[n], true
			}
		}
		if !found {
			return value{}, false
		}
	}
	return cur, true
}

func solve(input string) string {
	lines := strings.Split(input, "\n")
	sep := 0
	for i, line := range lines {
		if line == "---" {
			sep = i
			break
		}
	}

	p := &parser{s: strings.Join(lines[:sep], "\n")}
	root, ok := p.value()
	p.skipSpace()
	if !ok || p.pos != len(p.s) {
		return "error: invalid document"
	}

	var out []string
	for _, q := range lines[sep+1:] {
		q = strings.TrimSpace(q)
		if q == "" {
			continue
		}
		v, ok := query(root, q)
		if !ok {
			out = append(out, "not found")
			continue
		}
		var sb strings.Builder
		v.encode(&sb)
		out = append(out, sb.String())
	}
	return strings.Join(out, "\n")
}
