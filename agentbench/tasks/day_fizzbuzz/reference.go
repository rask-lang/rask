// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

func solve(input string) string {
	n, _ := strconv.Atoi(strings.TrimSpace(input))
	lines := []string{}
	for i := 1; i <= n; i++ {
		switch {
		case i%15 == 0:
			lines = append(lines, "FizzBuzz")
		case i%3 == 0:
			lines = append(lines, "Fizz")
		case i%5 == 0:
			lines = append(lines, "Buzz")
		default:
			lines = append(lines, strconv.Itoa(i))
		}
	}
	return strings.Join(lines, "\n")
}
