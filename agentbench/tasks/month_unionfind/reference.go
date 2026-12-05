// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

// groups is a disjoint-set forest over named items.
type groups struct {
	ids    map[string]int
	parent []int
	size   []int
	count  int
}

func (g *groups) find(x int) int {
	for g.parent[x] != x {
		g.parent[x] = g.parent[g.parent[x]] // path halving
		x = g.parent[x]
	}
	return x
}

// add makes sure the item exists and returns its id.
func (g *groups) add(name string) int {
	if id, ok := g.ids[name]; ok {
		return id
	}
	id := len(g.parent)
	g.ids[name] = id
	g.parent = append(g.parent, id)
	g.size = append(g.size, 1)
	g.count++
	return id
}

func (g *groups) union(a, b int) {
	ra, rb := g.find(a), g.find(b)
	if ra == rb {
		return
	}
	if g.size[ra] > g.size[rb] {
		ra, rb = rb, ra
	}
	g.parent[ra] = rb
	g.size[rb] += g.size[ra]
	g.count--
}

func solve(input string) string {
	g := &groups{ids: map[string]int{}}
	var out []string
	for _, line := range strings.Split(input, "\n") {
		p := strings.Fields(line)
		if len(p) == 0 {
			continue
		}
		switch p[0] {
		case "union":
			g.union(g.add(p[1]), g.add(p[2]))
		case "same":
			a, okA := g.ids[p[1]]
			b, okB := g.ids[p[2]]
			if p[1] == p[2] || (okA && okB && g.find(a) == g.find(b)) {
				out = append(out, "yes")
			} else {
				out = append(out, "no")
			}
		case "size":
			if id, ok := g.ids[p[1]]; ok {
				out = append(out, strconv.Itoa(g.size[g.find(id)]))
			} else {
				out = append(out, "1")
			}
		case "groups":
			out = append(out, strconv.Itoa(g.count))
		}
	}
	return strings.Join(out, "\n")
}
