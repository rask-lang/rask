// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strings"
)

func solve(input string) string {
	lines := strings.Split(input, "\n")
	sep := 0
	for i, line := range lines {
		if line == "---" {
			sep = i
			break
		}
	}

	edges := map[string]map[string]bool{}
	link := func(a, b string) {
		if edges[a] == nil {
			edges[a] = map[string]bool{}
		}
		edges[a][b] = true
	}
	for _, line := range lines[:sep] {
		if f := strings.Fields(line); len(f) == 2 {
			link(f[0], f[1])
			link(f[1], f[0])
		}
	}
	// Neighbours in byte order, which fixes which shortest path BFS finds.
	neighbours := map[string][]string{}
	for node, set := range edges {
		for n := range set {
			neighbours[node] = append(neighbours[node], n)
		}
		sort.Strings(neighbours[node])
	}

	var out []string
	for _, line := range lines[sep+1:] {
		f := strings.Fields(line)
		if len(f) != 2 {
			continue
		}
		from, to := f[0], f[1]
		if from == to {
			out = append(out, "0 "+from)
			continue
		}
		prev := map[string]string{from: ""}
		queue := []string{from}
		for len(queue) > 0 {
			if _, found := prev[to]; found {
				break
			}
			u := queue[0]
			queue = queue[1:]
			for _, v := range neighbours[u] {
				if _, seen := prev[v]; !seen {
					prev[v] = u
					queue = append(queue, v)
				}
			}
		}
		if _, found := prev[to]; !found {
			out = append(out, "no path")
			continue
		}
		path := []string{to}
		for node := to; node != from; {
			node = prev[node]
			path = append(path, node)
		}
		for i, j := 0, len(path)-1; i < j; i, j = i+1, j-1 {
			path[i], path[j] = path[j], path[i]
		}
		out = append(out, fmt.Sprintf("%d %s", len(path)-1, strings.Join(path, " ")))
	}
	return strings.Join(out, "\n")
}
