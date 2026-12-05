// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		n, _ := strconv.ParseInt(line, 10, 64)
		steps, peak := 0, n
		for n != 1 {
			if n%2 == 0 {
				n /= 2
			} else {
				n = 3*n + 1
			}
			steps++
			peak = max(peak, n)
		}
		out = append(out, fmt.Sprintf("%d %d", steps, peak))
	}
	return strings.Join(out, "\n")
}
