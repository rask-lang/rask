// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

func solve(input string) string {
	first, text, _ := strings.Cut(input, "\n")
	shift, _ := strconv.Atoi(strings.TrimSpace(first))
	shift = ((shift % 26) + 26) % 26

	out := []byte(text)
	for i, c := range out {
		switch {
		case c >= 'a' && c <= 'z':
			out[i] = 'a' + (c-'a'+byte(shift))%26
		case c >= 'A' && c <= 'Z':
			out[i] = 'A' + (c-'A'+byte(shift))%26
		}
	}
	return string(out)
}
