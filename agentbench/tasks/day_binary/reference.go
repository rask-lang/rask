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
		sign := ""
		magnitude := uint64(n)
		if n < 0 {
			sign = "-"
			magnitude = -magnitude
		}
		out = append(out, fmt.Sprintf("%s%b %s%x", sign, magnitude, sign, magnitude))
	}
	return strings.Join(out, "\n")
}
