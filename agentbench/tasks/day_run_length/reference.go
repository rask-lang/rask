// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
	"unicode"
)

func encode(text string) string {
	runes := []rune(text)
	var sb strings.Builder
	for i := 0; i < len(runes); {
		j := i
		for j < len(runes) && runes[j] == runes[i] {
			j++
		}
		sb.WriteString(strconv.Itoa(j - i))
		sb.WriteRune(runes[i])
		i = j
	}
	return sb.String()
}

func decode(text string) string {
	var sb strings.Builder
	count := 0
	for _, r := range text {
		if unicode.IsDigit(r) {
			count = count*10 + int(r-'0')
		} else {
			sb.WriteString(strings.Repeat(string(r), count))
			count = 0
		}
	}
	return sb.String()
}

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		if line == "" {
			continue
		}
		cmd, arg, _ := strings.Cut(line, " ")
		if cmd == "encode" {
			out = append(out, encode(arg))
		} else {
			out = append(out, decode(arg))
		}
	}
	return strings.Join(out, "\n")
}
