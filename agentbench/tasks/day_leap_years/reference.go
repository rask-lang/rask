// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

func isLeap(year int) bool {
	return (year%4 == 0 && year%100 != 0) || year%400 == 0
}

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		year, _ := strconv.Atoi(line)
		if isLeap(year) {
			out = append(out, "leap")
		} else {
			out = append(out, "common")
		}
	}
	return strings.Join(out, "\n")
}
