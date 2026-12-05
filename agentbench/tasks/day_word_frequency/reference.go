// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

func solve(input string) string {
	first, rest, _ := strings.Cut(input, "\n")
	k, _ := strconv.Atoi(strings.TrimSpace(first))

	counts := map[string]int{}
	for _, word := range strings.Fields(strings.ToLower(rest)) {
		counts[word]++
	}
	words := make([]string, 0, len(counts))
	for w := range counts {
		words = append(words, w)
	}
	sort.Slice(words, func(i, j int) bool {
		a, b := words[i], words[j]
		if counts[a] != counts[b] {
			return counts[a] > counts[b]
		}
		return a < b
	})
	if k < len(words) {
		words = words[:k]
	}
	lines := make([]string, len(words))
	for i, w := range words {
		lines[i] = fmt.Sprintf("%s %d", w, counts[w])
	}
	return strings.Join(lines, "\n")
}
