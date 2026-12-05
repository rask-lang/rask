// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

func solve(input string) string {
	var out []string
	counts := map[string]int{}
	for _, line := range strings.Split(input, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		score, _ := strconv.Atoi(line)
		var grade string
		switch {
		case score < 0 || score > 100:
			grade = "invalid"
		case score >= 90:
			grade = "A"
		case score >= 80:
			grade = "B"
		case score >= 70:
			grade = "C"
		case score >= 60:
			grade = "D"
		default:
			grade = "F"
		}
		out = append(out, grade)
		if grade != "invalid" {
			counts[grade]++
		}
	}
	var tally []string
	for _, letter := range []string{"A", "B", "C", "D", "F"} {
		if n, ok := counts[letter]; ok {
			tally = append(tally, fmt.Sprintf("%s=%d", letter, n))
		}
	}
	out = append(out, strings.Join(tally, " "))
	return strings.Join(out, "\n")
}
