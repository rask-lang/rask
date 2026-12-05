// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strings"
)

type tokenKind int

const (
	literal tokenKind = iota
	anyRun            // *
	anyOne            // ?
	class             // [...]
)

type token struct {
	kind   tokenKind
	char   byte
	ranges [][2]byte
	negate bool
}

func (t token) matches(c byte) bool {
	switch t.kind {
	case anyOne:
		return true
	case class:
		hit := false
		for _, r := range t.ranges {
			if r[0] <= c && c <= r[1] {
				hit = true
			}
		}
		return hit != t.negate
	}
	return c == t.char
}

// parseClass reads a [...] class starting at p[start]. It returns false when
// the class is never closed.
func parseClass(p string, start int) (token, int, bool) {
	t := token{kind: class}
	j := start + 1
	if j < len(p) && p[j] == '!' {
		t.negate = true
		j++
	}
	first := true
	for j < len(p) && (p[j] != ']' || first) {
		first = false
		if j+2 < len(p) && p[j+1] == '-' && p[j+2] != ']' {
			t.ranges = append(t.ranges, [2]byte{p[j], p[j+2]})
			j += 3
		} else {
			t.ranges = append(t.ranges, [2]byte{p[j], p[j]})
			j++
		}
	}
	if j >= len(p) {
		return t, 0, false
	}
	return t, j + 1, true
}

func tokenize(p string) []token {
	var tokens []token
	for i := 0; i < len(p); {
		switch p[i] {
		case '*':
			tokens = append(tokens, token{kind: anyRun})
		case '?':
			tokens = append(tokens, token{kind: anyOne})
		case '[':
			if t, next, ok := parseClass(p, i); ok {
				tokens = append(tokens, t)
				i = next
				continue
			}
			tokens = append(tokens, token{kind: literal, char: '['})
		default:
			tokens = append(tokens, token{kind: literal, char: p[i]})
		}
		i++
	}
	return tokens
}

func match(tokens []token, s string) bool {
	// reach[k] reports whether the tokens so far can match exactly s[:k].
	reach := make([]bool, len(s)+1)
	reach[0] = true
	for _, t := range tokens {
		next := make([]bool, len(s)+1)
		if t.kind == anyRun {
			seen := false
			for k := 0; k <= len(s); k++ {
				seen = seen || reach[k]
				next[k] = seen
			}
		} else {
			for k := 0; k < len(s); k++ {
				if reach[k] && t.matches(s[k]) {
					next[k+1] = true
				}
			}
		}
		reach = next
	}
	return reach[len(s)]
}

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		if line == "" {
			continue
		}
		pattern, text, _ := strings.Cut(line, " ")
		if match(tokenize(pattern), text) {
			out = append(out, "match")
		} else {
			out = append(out, "no match")
		}
	}
	return strings.Join(out, "\n")
}
