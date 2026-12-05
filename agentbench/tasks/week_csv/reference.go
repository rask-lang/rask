// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

type row struct {
	name  string
	score int
}

func isInteger(s string) bool {
	digits := strings.TrimPrefix(s, "-")
	if digits == "" {
		return false
	}
	for i := 0; i < len(digits); i++ {
		if digits[i] < '0' || digits[i] > '9' {
			return false
		}
	}
	return true
}

func solve(input string) string {
	var rows []row
	for _, line := range strings.Split(input, "\n")[1:] {
		if strings.TrimSpace(line) == "" {
			continue
		}
		fields := strings.Split(line, ",")
		if len(fields) != 2 {
			continue
		}
		name, score := strings.TrimSpace(fields[0]), strings.TrimSpace(fields[1])
		if !isInteger(score) {
			continue
		}
		n, _ := strconv.Atoi(score)
		rows = append(rows, row{name, n})
	}
	if len(rows) == 0 {
		return "rows 0\ntotal 0\nbest none"
	}
	total, best := 0, rows[0]
	for _, r := range rows {
		total += r.score
		if r.score > best.score {
			best = r
		}
	}
	return fmt.Sprintf("rows %d\ntotal %d\nbest %s %d", len(rows), total, best.name, best.score)
}
