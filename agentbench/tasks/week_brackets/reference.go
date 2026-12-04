// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strings"
)

type opener struct {
	char   byte
	column int
}

func check(line string) string {
	closers := map[byte]byte{')': '(', ']': '[', '}': '{'}
	var stack []opener
	for i := 0; i < len(line); i++ {
		c := line[i]
		switch c {
		case '(', '[', '{':
			stack = append(stack, opener{c, i + 1})
		case ')', ']', '}':
			if len(stack) == 0 || stack[len(stack)-1].char != closers[c] {
				return fmt.Sprintf("unexpected %c at %d", c, i+1)
			}
			stack = stack[:len(stack)-1]
		}
	}
	if len(stack) > 0 {
		top := stack[len(stack)-1]
		return fmt.Sprintf("unclosed %c at %d", top.char, top.column)
	}
	return "ok"
}

func solve(input string) string {
	lines := strings.Split(input, "\n")
	// A "\n" ends a line: an empty input has none, and a final "\n" starts no new one.
	if lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	out := make([]string, len(lines))
	for i, line := range lines {
		out[i] = check(line)
	}
	return strings.Join(out, "\n")
}
