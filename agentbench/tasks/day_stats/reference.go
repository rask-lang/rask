// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

func solve(input string) string {
	var vals []float64
	for _, line := range strings.Split(input, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		v, _ := strconv.ParseFloat(line, 64)
		vals = append(vals, v)
	}
	if len(vals) == 0 {
		return "no data"
	}
	sum, lo, hi := 0.0, vals[0], vals[0]
	for _, v := range vals {
		sum += v
		lo = min(lo, v)
		hi = max(hi, v)
	}
	return strings.Join([]string{
		fmt.Sprintf("count %d", len(vals)),
		fmt.Sprintf("sum %.2f", sum),
		fmt.Sprintf("min %.2f", lo),
		fmt.Sprintf("max %.2f", hi),
		fmt.Sprintf("mean %.2f", sum/float64(len(vals))),
		fmt.Sprintf("span %.2f", hi-lo),
	}, "\n")
}
