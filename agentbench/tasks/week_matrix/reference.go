// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

func parseMatrix(block string) [][]int64 {
	var m [][]int64
	for _, line := range strings.Split(strings.TrimSpace(block), "\n") {
		var row []int64
		for _, f := range strings.Fields(line) {
			n, _ := strconv.ParseInt(f, 10, 64)
			row = append(row, n)
		}
		m = append(m, row)
	}
	return m
}

func solve(input string) string {
	blocks := strings.Split(input, "\n\n")
	a, b := parseMatrix(blocks[0]), parseMatrix(blocks[1])
	if len(a[0]) != len(b) {
		return "error: shapes do not match"
	}

	lines := make([]string, len(a))
	for i := range a {
		cells := make([]string, len(b[0]))
		for j := range b[0] {
			var sum int64
			for k := range b {
				sum += a[i][k] * b[k][j]
			}
			cells[j] = strconv.FormatInt(sum, 10)
		}
		lines[i] = strings.Join(cells, " ")
	}
	return strings.Join(lines, "\n")
}
