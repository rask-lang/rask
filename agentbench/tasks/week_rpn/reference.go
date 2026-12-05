// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

func isInteger(s string) bool {
	digits := strings.TrimPrefix(s, "-")
	if digits == "" {
		return false
	}
	for i := 0; i < len(digits); i++ {
		if digits[i] < '0' || digits[i] > '9' {
			return false
		}
	}
	return true
}

func evaluate(line string) string {
	tokens := strings.Fields(line)
	if len(tokens) == 0 {
		return "error: empty expression"
	}
	var stack []int64
	for _, tok := range tokens {
		switch tok {
		case "+", "-", "*":
			if len(stack) < 2 {
				return "error: not enough operands"
			}
			b, a := stack[len(stack)-1], stack[len(stack)-2]
			stack = stack[:len(stack)-2]
			switch tok {
			case "+":
				stack = append(stack, a+b)
			case "-":
				stack = append(stack, a-b)
			default:
				stack = append(stack, a*b)
			}
		default:
			if !isInteger(tok) {
				return "error: bad token: " + tok
			}
			n, _ := strconv.ParseInt(tok, 10, 64)
			stack = append(stack, n)
		}
	}
	if len(stack) > 1 {
		return "error: leftover operands"
	}
	return strconv.FormatInt(stack[0], 10)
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
