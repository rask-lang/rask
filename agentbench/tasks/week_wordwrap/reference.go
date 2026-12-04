// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

func solve(input string) string {
	first, text, _ := strings.Cut(input, "\n")
	width, _ := strconv.Atoi(strings.TrimSpace(first))

	var lines []string
	current := ""
	for _, word := range strings.Fields(text) {
		switch {
		case current == "":
			current = word
		case len(current)+1+len(word) <= width:
			current += " " + word
		default:
			lines = append(lines, current)
			current = word
		}
	}
	if current != "" {
		lines = append(lines, current)
	}
	return strings.Join(lines, "\n")
}
