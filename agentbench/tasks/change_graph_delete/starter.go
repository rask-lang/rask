// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strings"
)

// Node is a vertex; an edge is the position of its target in Graph.nodes.
type Node struct {
	name string
	out  []int
}

// Graph keeps nodes in the order they were added.
type Graph struct {
	nodes []Node
	index map[string]int
}

func NewGraph() *Graph {
	return &Graph{index: map[string]int{}}
}

func (g *Graph) addNode(name string) string {
	if _, ok := g.index[name]; ok {
		return "error: duplicate " + name
	}
	g.index[name] = len(g.nodes)
	g.nodes = append(g.nodes, Node{name: name})
	return ""
}

func (g *Graph) addEdge(from, to string) string {
	a, ok := g.index[from]
	if !ok {
		return "error: unknown " + from
	}
	b, ok := g.index[to]
	if !ok {
		return "error: unknown " + to
	}
	for _, t := range g.nodes[a].out {
		if t == b {
			return ""
		}
	}
	g.nodes[a].out = append(g.nodes[a].out, b)
	return ""
}

func (g *Graph) edgeCount() int {
	total := 0
	for _, n := range g.nodes {
		total += len(n.out)
	}
	return total
}

// path finds the fewest-hop route, trying edges in the order they were added.
func (g *Graph) path(from, to int) []string {
	prev := make([]int, len(g.nodes))
	seen := make([]bool, len(g.nodes))
	queue := []int{from}
	seen[from] = true
	for head := 0; head < len(queue); head++ {
		at := queue[head]
		if at == to {
			var names []string
			for step := at; ; step = prev[step] {
				names = append([]string{g.nodes[step].name}, names...)
				if step == from {
					break
				}
			}
			return names
		}
		for _, next := range g.nodes[at].out {
			if !seen[next] {
				seen[next] = true
				prev[next] = at
				queue = append(queue, next)
			}
		}
	}
	return nil
}

func solve(input string) string {
	g := NewGraph()
	var out []string
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		err := ""
		switch w[0] {
		case "node":
			err = g.addNode(w[1])
		case "edge":
			err = g.addEdge(w[1], w[2])
		case "out":
			i, ok := g.index[w[1]]
			if !ok {
				err = "error: unknown " + w[1]
				break
			}
			var names []string
			for _, t := range g.nodes[i].out {
				names = append(names, g.nodes[t].name)
			}
			if len(names) == 0 {
				out = append(out, "(none)")
			} else {
				out = append(out, strings.Join(names, " "))
			}
		case "count":
			out = append(out, fmt.Sprintf("%d nodes %d edges", len(g.nodes), g.edgeCount()))
		case "path":
			a, ok := g.index[w[1]]
			if !ok {
				err = "error: unknown " + w[1]
				break
			}
			b, ok := g.index[w[2]]
			if !ok {
				err = "error: unknown " + w[2]
				break
			}
			if names := g.path(a, b); names != nil {
				out = append(out, strings.Join(names, " > "))
			} else {
				out = append(out, "no path")
			}
		}
		if err != "" {
			out = append(out, err)
		}
	}
	return strings.Join(out, "\n")
}
