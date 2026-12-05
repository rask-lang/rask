// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

func step(grid [][]byte) [][]byte {
	h := len(grid)
	next := make([][]byte, h)
	for i := range grid {
		next[i] = make([]byte, len(grid[i]))
		for j := range grid[i] {
			alive := 0
			for di := -1; di <= 1; di++ {
				for dj := -1; dj <= 1; dj++ {
					a, b := i+di, j+dj
					if (di != 0 || dj != 0) && a >= 0 && a < h && b >= 0 && b < len(grid[a]) && grid[a][b] == '#' {
						alive++
					}
				}
			}
			if alive == 3 || (alive == 2 && grid[i][j] == '#') {
				next[i][j] = '#'
			} else {
				next[i][j] = '.'
			}
		}
	}
	return next
}

func solve(input string) string {
	first, rest, _ := strings.Cut(input, "\n")
	generations, _ := strconv.Atoi(strings.TrimSpace(first))
	var grid [][]byte
	for _, line := range strings.Split(rest, "\n") {
		if line != "" {
			grid = append(grid, []byte(line))
		}
	}
	for g := 0; g < generations; g++ {
		grid = step(grid)
	}
	lines := make([]string, len(grid))
	for i, row := range grid {
		lines[i] = string(row)
	}
	return strings.Join(lines, "\n")
}
