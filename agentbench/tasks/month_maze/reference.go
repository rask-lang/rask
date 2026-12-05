// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

type state struct {
	row, col int
	keys     int // bit k is set once key 'a'+k is held
}

func solve(input string) string {
	var rows []string
	width := 0
	for _, line := range strings.Split(input, "\n") {
		if line != "" {
			rows = append(rows, line)
			width = max(width, len(line))
		}
	}
	height := len(rows)
	// Cells past the end of a short row are walls.
	at := func(r, c int) byte {
		if c < len(rows[r]) {
			return rows[r][c]
		}
		return '#'
	}

	var start state
	for r := 0; r < height; r++ {
		for c := 0; c < len(rows[r]); c++ {
			if rows[r][c] == 'S' {
				start = state{r, c, 0}
			}
		}
	}

	dist := map[state]int{start: 0}
	queue := []state{start}
	for len(queue) > 0 {
		cur := queue[0]
		queue = queue[1:]
		if at(cur.row, cur.col) == 'E' {
			return strconv.Itoa(dist[cur])
		}
		for _, d := range [][2]int{{1, 0}, {-1, 0}, {0, 1}, {0, -1}} {
			r, c := cur.row+d[0], cur.col+d[1]
			if r < 0 || r >= height || c < 0 || c >= width {
				continue
			}
			cell := at(r, c)
			keys := cur.keys
			switch {
			case cell == '#':
				continue
			case cell >= 'A' && cell <= 'F' && keys&(1<<(cell-'A')) == 0:
				continue
			case cell >= 'a' && cell <= 'f':
				keys |= 1 << (cell - 'a')
			}
			next := state{r, c, keys}
			if _, seen := dist[next]; !seen {
				dist[next] = dist[cur] + 1
				queue = append(queue, next)
			}
		}
	}
	return "-1"
}
