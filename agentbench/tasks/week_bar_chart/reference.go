// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

type row struct {
	label string
	value int
}

func solve(input string) string {
	var rows []row
	width, maxValue := 0, 0
	for _, line := range strings.Split(input, "\n") {
		if strings.TrimSpace(line) == "" {
			continue
		}
		cut := strings.LastIndex(line, " ")
		label := strings.TrimSpace(line[:cut])
		value, _ := strconv.Atoi(line[cut+1:])
		rows = append(rows, row{label, value})
		width = max(width, len(label))
		maxValue = max(maxValue, value)
	}

	out := make([]string, len(rows))
	for i, r := range rows {
		bar := 0
		if maxValue > 0 {
			bar = (r.value*20 + maxValue/2) / maxValue
		}
		out[i] = fmt.Sprintf("%-*s | %s %d", width, r.label, strings.Repeat("#", bar), r.value)
	}
	return strings.Join(out, "\n")
}
