// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strings"
)

// Node is a vertex. Edges are pointers to their targets, so deleting a node
// means removing that pointer from every list that holds it.
type Node struct {
	name string
	out  []*Node
}

type Graph struct {
	nodes map[string]*Node
}

func NewGraph() *Graph {
	return &Graph{nodes: map[string]*Node{}}
}

func (g *Graph) addNode(name string) string {
	if _, ok := g.nodes[name]; ok {
		return "error: duplicate " + name
	}
	g.nodes[name] = &Node{name: name}
	return ""
}

func (g *Graph) addEdge(from, to string) string {
	a, ok := g.nodes[from]
	if !ok {
		return "error: unknown " + from
	}
	b, ok := g.nodes[to]
	if !ok {
		return "error: unknown " + to
	}
	for _, t := range a.out {
		if t == b {
			return ""
		}
	}
	a.out = append(a.out, b)
	return ""
}

func (g *Graph) delete(name string) string {
	dead, ok := g.nodes[name]
	if !ok {
		return "error: unknown " + name
	}
	delete(g.nodes, name)
	for _, n := range g.nodes {
		kept := n.out[:0]
		for _, t := range n.out {
			if t != dead {
				kept = append(kept, t)
			}
		}
		n.out = kept
	}
	return ""
}

func (g *Graph) edgeCount() int {
	total := 0
	for _, n := range g.nodes {
		total += len(n.out)
	}
	return total
}

func names(nodes []*Node) []string {
	var out []string
	for _, n := range nodes {
		out = append(out, n.name)
	}
	return out
}

// path finds the fewest-hop route, trying edges in the order they were added.
func (g *Graph) path(from, to *Node) []string {
	prev := map[*Node]*Node{}
	seen := map[*Node]bool{from: true}
	queue := []*Node{from}
	for head := 0; head < len(queue); head++ {
		at := queue[head]
		if at == to {
			var route []string
			for step := at; step != nil; step = prev[step] {
				route = append([]string{step.name}, route...)
			}
			return route
		}
		for _, next := range at.out {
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
		case "delete":
			err = g.delete(w[1])
		case "out":
			n, ok := g.nodes[w[1]]
			if !ok {
				err = "error: unknown " + w[1]
				break
			}
			if len(n.out) == 0 {
				out = append(out, "(none)")
			} else {
				out = append(out, strings.Join(names(n.out), " "))
			}
		case "in":
			target, ok := g.nodes[w[1]]
			if !ok {
				err = "error: unknown " + w[1]
				break
			}
			var from []string
			for _, n := range g.nodes {
				for _, t := range n.out {
					if t == target {
						from = append(from, n.name)
					}
				}
			}
			sort.Strings(from)
			if len(from) == 0 {
				out = append(out, "(none)")
			} else {
				out = append(out, strings.Join(from, " "))
			}
		case "count":
			out = append(out, fmt.Sprintf("%d nodes %d edges", len(g.nodes), g.edgeCount()))
		case "path":
			a, ok := g.nodes[w[1]]
			if !ok {
				err = "error: unknown " + w[1]
				break
			}
			b, ok := g.nodes[w[2]]
			if !ok {
				err = "error: unknown " + w[2]
				break
			}
			if route := g.path(a, b); route != nil {
				out = append(out, strings.Join(route, " > "))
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
