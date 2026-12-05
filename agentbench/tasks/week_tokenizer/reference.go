// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strings"
)

func isDigit(c byte) bool { return c >= '0' && c <= '9' }
func isLetter(c byte) bool {
	return c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c == '_'
}

func isTwoCharOp(s string) bool {
	switch s {
	case "==", "!=", "<=", ">=", "**":
		return true
	}
	return false
}

func tokenize(line string) string {
	var tokens []string
	for i := 0; i < len(line); {
		c := line[i]
		switch {
		case c == ' ' || c == '\t':
			i++
		case isDigit(c):
			j := i
			for j < len(line) && isDigit(line[j]) {
				j++
			}
			if j+1 < len(line) && line[j] == '.' && isDigit(line[j+1]) {
				j++
				for j < len(line) && isDigit(line[j]) {
					j++
				}
			}
			tokens = append(tokens, "NUM("+line[i:j]+")")
			i = j
		case isLetter(c):
			j := i
			for j < len(line) && (isLetter(line[j]) || isDigit(line[j])) {
				j++
			}
			tokens = append(tokens, "IDENT("+line[i:j]+")")
			i = j
		case i+1 < len(line) && isTwoCharOp(line[i:i+2]):
			tokens = append(tokens, "OP("+line[i:i+2]+")")
			i += 2
		case strings.IndexByte("+-*/%<>=!", c) >= 0:
			tokens = append(tokens, "OP("+string(c)+")")
			i++
		case c == '(':
			tokens = append(tokens, "LPAREN")
			i++
		case c == ')':
			tokens = append(tokens, "RPAREN")
			i++
		default:
			return fmt.Sprintf("error: unexpected '%c' at %d", c, i+1)
		}
	}
	return strings.Join(tokens, " ")
}

func solve(input string) string {
	lines := strings.Split(input, "\n")
	out := make([]string, len(lines))
	for i, line := range lines {
		out[i] = tokenize(line)
	}
	return strings.Join(out, "\n")
}
