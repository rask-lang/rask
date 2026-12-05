// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strings"
)

func solve(input string) string {
	lines := strings.Split(input, "\n")
	// A "\n" ends a line: an empty input has none, and a final "\n" starts no new one.
	if lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	sep := 0
	for i, line := range lines {
		if line == "---" {
			sep = i
			break
		}
	}
	a, b := lines[:sep], lines[sep+1:]
	n, m := len(a), len(b)

	// lcs[i][j] is the longest common subsequence of a[i:] and b[j:].
	lcs := make([][]int, n+1)
	for i := range lcs {
		lcs[i] = make([]int, m+1)
	}
	for i := n - 1; i >= 0; i-- {
		for j := m - 1; j >= 0; j-- {
			if a[i] == b[j] {
				lcs[i][j] = lcs[i+1][j+1] + 1
			} else {
				lcs[i][j] = max(lcs[i+1][j], lcs[i][j+1])
			}
		}
	}

	var out []string
	i, j := 0, 0
	for i < n || j < m {
		switch {
		case i < n && j < m && a[i] == b[j]:
			out = append(out, "  "+a[i])
			i++
			j++
		case i < n && (j == m || lcs[i+1][j] >= lcs[i][j+1]):
			out = append(out, "- "+a[i])
			i++
		default:
			out = append(out, "+ "+b[j])
			j++
		}
	}
	return strings.Join(out, "\n")
}
