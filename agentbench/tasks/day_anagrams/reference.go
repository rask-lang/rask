// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"sort"
	"strings"
)

// letters returns the ASCII letters of s, lowercased and sorted.
func letters(s string) string {
	var b []byte
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c >= 'A' && c <= 'Z' {
			c += 'a' - 'A'
		}
		if c >= 'a' && c <= 'z' {
			b = append(b, c)
		}
	}
	sort.Slice(b, func(i, j int) bool { return b[i] < b[j] })
	return string(b)
}

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		if strings.TrimSpace(line) == "" {
			continue
		}
		a, b, _ := strings.Cut(line, ",")
		if letters(a) == letters(b) {
			out = append(out, "yes")
		} else {
			out = append(out, "no")
		}
	}
	return strings.Join(out, "\n")
}
