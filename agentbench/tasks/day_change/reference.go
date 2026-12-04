// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

func solve(input string) string {
	var lines []string
	for _, line := range strings.Split(input, "\n") {
		if strings.TrimSpace(line) != "" {
			lines = append(lines, line)
		}
	}
	var coins []int
	for _, f := range strings.Fields(lines[0]) {
		c, _ := strconv.Atoi(f)
		coins = append(coins, c)
	}

	var out []string
	for _, line := range lines[1:] {
		amount, _ := strconv.Atoi(strings.TrimSpace(line))
		// best[a] is the fewest coins that make a, or -1 if none do.
		best := make([]int, amount+1)
		for a := 1; a <= amount; a++ {
			best[a] = -1
			for _, c := range coins {
				if c <= a && best[a-c] >= 0 && (best[a] < 0 || best[a-c]+1 < best[a]) {
					best[a] = best[a-c] + 1
				}
			}
		}
		if best[amount] < 0 {
			out = append(out, "impossible")
		} else {
			out = append(out, strconv.Itoa(best[amount]))
		}
	}
	return strings.Join(out, "\n")
}
