// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"sort"
	"strconv"
	"strings"
)

func classify(line string) string {
	var sides []int
	for _, f := range strings.Fields(line) {
		n, _ := strconv.Atoi(f)
		sides = append(sides, n)
	}
	sort.Ints(sides)
	a, b, c := sides[0], sides[1], sides[2]
	switch {
	case a <= 0 || a+b <= c:
		return "invalid"
	case a == c:
		return "equilateral"
	case a == b || b == c:
		return "isosceles"
	default:
		return "scalene"
	}
}

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		if strings.TrimSpace(line) == "" {
			continue
		}
		out = append(out, classify(line))
	}
	return strings.Join(out, "\n")
}
