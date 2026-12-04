// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

type parser struct {
	s   string
	pos int
}

// peek skips spaces and returns the next character, if there is one.
func (p *parser) peek() (byte, bool) {
	for p.pos < len(p.s) && p.s[p.pos] == ' ' {
		p.pos++
	}
	if p.pos == len(p.s) {
		return 0, false
	}
	return p.s[p.pos], true
}

func (p *parser) unexpected() error {
	c, ok := p.peek()
	if !ok {
		return fmt.Errorf("unexpected end")
	}
	return fmt.Errorf("unexpected '%c' at %d", c, p.pos+1)
}

func (p *parser) expr() (int64, error) {
	v, err := p.term()
	if err != nil {
		return 0, err
	}
	for {
		op, ok := p.peek()
		if !ok || (op != '+' && op != '-') {
			return v, nil
		}
		p.pos++
		r, err := p.term()
		if err != nil {
			return 0, err
		}
		if op == '+' {
			v += r
		} else {
			v -= r
		}
	}
}

func (p *parser) term() (int64, error) {
	v, err := p.unary()
	if err != nil {
		return 0, err
	}
	for {
		op, ok := p.peek()
		if !ok || (op != '*' && op != '/' && op != '%') {
			return v, nil
		}
		column := p.pos + 1
		p.pos++
		r, err := p.unary()
		if err != nil {
			return 0, err
		}
		switch {
		case op == '*':
			v *= r
		case r == 0:
			return 0, fmt.Errorf("division by zero at %d", column)
		case op == '/':
			v /= r
		default:
			v %= r
		}
	}
}

func (p *parser) unary() (int64, error) {
	if c, ok := p.peek(); ok && c == '-' {
		p.pos++
		v, err := p.unary()
		return -v, err
	}
	return p.atom()
}

func (p *parser) atom() (int64, error) {
	c, ok := p.peek()
	switch {
	case !ok:
		return 0, fmt.Errorf("unexpected end")
	case c == '(':
		p.pos++
		v, err := p.expr()
		if err != nil {
			return 0, err
		}
		if c, ok := p.peek(); !ok || c != ')' {
			return 0, p.unexpected()
		}
		p.pos++
		return v, nil
	case c >= '0' && c <= '9':
		start := p.pos
		for p.pos < len(p.s) && p.s[p.pos] >= '0' && p.s[p.pos] <= '9' {
			p.pos++
		}
		n, _ := strconv.ParseInt(p.s[start:p.pos], 10, 64)
		return n, nil
	}
	return 0, p.unexpected()
}

func evaluate(line string) string {
	p := &parser{s: line}
	if _, ok := p.peek(); !ok {
		return "error: empty"
	}
	v, err := p.expr()
	if err == nil {
		if _, ok := p.peek(); ok {
			err = p.unexpected()
		}
	}
	if err != nil {
		return "error: " + err.Error()
	}
	return strconv.FormatInt(v, 10)
}

func solve(input string) string {
	lines := strings.Split(input, "\n")
	// A "\n" ends a line: an empty input has none, and a final "\n" starts no new one.
	if lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	out := make([]string, len(lines))
	for i, line := range lines {
		out[i] = evaluate(line)
	}
	return strings.Join(out, "\n")
}
