// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

func columnName(n int) string {
	var name []byte
	for ; n > 0; n /= 26 {
		n--
		name = append([]byte{byte('A' + n%26)}, name...)
	}
	return string(name)
}

func columnNumber(name string) int {
	n := 0
	for i := 0; i < len(name); i++ {
		n = n*26 + int(name[i]-'A') + 1
	}
	return n
}

func allBetween(s string, lo, hi byte) bool {
	for i := 0; i < len(s); i++ {
		if s[i] < lo || s[i] > hi {
			return false
		}
	}
	return true
}

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		line = strings.TrimSpace(line)
		switch {
		case line == "":
		case allBetween(line, '0', '9'):
			if n, err := strconv.Atoi(line); err == nil && n > 0 {
				out = append(out, columnName(n))
			} else {
				out = append(out, "error")
			}
		case allBetween(line, 'A', 'Z'):
			out = append(out, strconv.Itoa(columnNumber(line)))
		default:
			out = append(out, "error")
		}
	}
	return strings.Join(out, "\n")
}
