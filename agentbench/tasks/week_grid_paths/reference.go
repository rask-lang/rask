// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

const modulus = 1_000_000_007

func solve(input string) string {
	var grid []string
	for _, line := range strings.Split(input, "\n") {
		if strings.TrimSpace(line) != "" {
			grid = append(grid, line)
		}
	}
	h, w := len(grid), len(grid[0])

	// paths[i][j] counts the ways to reach cell (i, j).
	paths := make([][]int, h)
	for i := range paths {
		paths[i] = make([]int, w)
	}
	for i := 0; i < h; i++ {
		for j := 0; j < w; j++ {
			switch {
			case grid[i][j] == '#':
				continue
			case i == 0 && j == 0:
				paths[i][j] = 1
			default:
				if i > 0 {
					paths[i][j] += paths[i-1][j]
				}
				if j > 0 {
					paths[i][j] += paths[i][j-1]
				}
				paths[i][j] %= modulus
			}
		}
	}
	return strconv.Itoa(paths[h-1][w-1])
}
