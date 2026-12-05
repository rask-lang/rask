// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strings"
)

func solve(input string) string {
	lines := strings.Split(input, "\n")
	// A "\n" ends a line: an empty input has none, and a final "\n" starts no new one.
	if lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	out := make([]string, len(lines))
	for i, line := range lines {
		vowels, consonants := 0, 0
		for j := 0; j < len(line); j++ {
			c := line[j] | 0x20 // lowercase if it's an ASCII letter
			if c < 'a' || c > 'z' || line[j] >= 0x80 {
				continue
			}
			if strings.IndexByte("aeiou", c) >= 0 {
				vowels++
			} else {
				consonants++
			}
		}
		out[i] = fmt.Sprintf("%d %d", vowels, consonants)
	}
	return strings.Join(out, "\n")
}
