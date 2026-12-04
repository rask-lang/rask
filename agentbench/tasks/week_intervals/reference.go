// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

type interval struct{ start, end int }

func solve(input string) string {
	var ivs []interval
	for _, line := range strings.Split(input, "\n") {
		f := strings.Fields(line)
		if len(f) == 0 {
			continue
		}
		a, _ := strconv.Atoi(f[0])
		b, _ := strconv.Atoi(f[1])
		ivs = append(ivs, interval{min(a, b), max(a, b)})
	}
	sort.Slice(ivs, func(i, j int) bool { return ivs[i].start < ivs[j].start })

	var merged []interval
	for _, iv := range ivs {
		if last := len(merged) - 1; last >= 0 && iv.start <= merged[last].end {
			merged[last].end = max(merged[last].end, iv.end)
		} else {
			merged = append(merged, iv)
		}
	}

	out := make([]string, len(merged))
	for i, iv := range merged {
		out[i] = fmt.Sprintf("%d %d", iv.start, iv.end)
	}
	return strings.Join(out, "\n")
}
