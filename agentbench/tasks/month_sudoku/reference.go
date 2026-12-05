// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"math/bits"
	"strings"
)

const allDigits = 0x3FE // bits 1 through 9

// board tracks which digits each row, column and box already holds, so the
// candidates for a cell are three mask lookups.
type board struct {
	cells [81]int
	rows  [9]int
	cols  [9]int
	boxes [9]int
}

func box(i int) int { return i/27*3 + i%9/3 }

func (b *board) candidates(i int) int {
	return allDigits &^ (b.rows[i/9] | b.cols[i%9] | b.boxes[box(i)])
}

func (b *board) place(i, d int) {
	b.cells[i] = d
	b.rows[i/9] |= 1 << d
	b.cols[i%9] |= 1 << d
	b.boxes[box(i)] |= 1 << d
}

func (b *board) clear(i int) {
	d := b.cells[i]
	b.cells[i] = 0
	b.rows[i/9] &^= 1 << d
	b.cols[i%9] &^= 1 << d
	b.boxes[box(i)] &^= 1 << d
}

// fill always branches on the empty cell with the fewest candidates.
func (b *board) fill() bool {
	best, bestCount, bestMask := -1, 10, 0
	for i, d := range b.cells {
		if d != 0 {
			continue
		}
		mask := b.candidates(i)
		if count := bits.OnesCount(uint(mask)); count < bestCount {
			best, bestCount, bestMask = i, count, mask
		}
	}
	if best < 0 {
		return true
	}
	for d := 1; d <= 9; d++ {
		if bestMask&(1<<d) == 0 {
			continue
		}
		b.place(best, d)
		if b.fill() {
			return true
		}
		b.clear(best)
	}
	return false
}

func solve(input string) string {
	var rows []string
	for _, line := range strings.Split(input, "\n") {
		if line = strings.TrimSpace(line); line != "" {
			rows = append(rows, line)
		}
	}

	var b board
	for i := 0; i < 81; i++ {
		c := rows[i/9][i%9]
		if c == '.' {
			continue
		}
		d := int(c - '0')
		if b.candidates(i)&(1<<d) == 0 {
			return "no solution" // the givens already clash
		}
		b.place(i, d)
	}
	if !b.fill() {
		return "no solution"
	}

	lines := make([]string, 9)
	for i, d := range b.cells {
		lines[i/9] += string(rune('0' + d))
	}
	return strings.Join(lines, "\n")
}
