// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

func solve(input string) string {
	f := strings.Fields(input)
	start, _ := strconv.Atoi(f[0])
	stop, _ := strconv.Atoi(f[1])
	step, _ := strconv.Atoi(f[2])
	if step <= 0 {
		return ""
	}
	var out []string
	for c := start; c <= stop; c += step {
		fahrenheit := float64(c)*9/5 + 32
		out = append(out, fmt.Sprintf("%d %.1f", c, fahrenheit))
	}
	return strings.Join(out, "\n")
}
