// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"container/heap"
	"strconv"
	"strings"
)

type edge struct {
	to     string
	weight int64
}

type entry struct {
	dist int64
	node string
}

type queue []entry

func (q queue) Len() int           { return len(q) }
func (q queue) Less(i, j int) bool { return q[i].dist < q[j].dist }
func (q queue) Swap(i, j int)      { q[i], q[j] = q[j], q[i] }
func (q *queue) Push(x any)        { *q = append(*q, x.(entry)) }
func (q *queue) Pop() any {
	old := *q
	last := old[len(old)-1]
	*q = old[:len(old)-1]
	return last
}

func shortest(graph map[string][]edge, from, to string) (int64, bool) {
	dist := map[string]int64{from: 0}
	pq := &queue{{0, from}}
	for pq.Len() > 0 {
		cur := heap.Pop(pq).(entry)
		if cur.dist > dist[cur.node] {
			continue // a cheaper route to this node was already settled
		}
		for _, e := range graph[cur.node] {
			nd := cur.dist + e.weight
			if d, seen := dist[e.to]; !seen || nd < d {
				dist[e.to] = nd
				heap.Push(pq, entry{nd, e.to})
			}
		}
	}
	d, ok := dist[to]
	return d, ok
}

func solve(input string) string {
	lines := strings.Split(input, "\n")
	sep := 0
	for i, line := range lines {
		if line == "---" {
			sep = i
			break
		}
	}

	graph := map[string][]edge{}
	for _, line := range lines[:sep] {
		f := strings.Fields(line)
		if len(f) != 3 {
			continue
		}
		w, _ := strconv.ParseInt(f[2], 10, 64)
		graph[f[0]] = append(graph[f[0]], edge{f[1], w})
	}

	var out []string
	for _, line := range lines[sep+1:] {
		f := strings.Fields(line)
		if len(f) != 2 {
			continue
		}
		if d, ok := shortest(graph, f[0], f[1]); ok {
			out = append(out, strconv.FormatInt(d, 10))
		} else {
			out = append(out, "unreachable")
		}
	}
	return strings.Join(out, "\n")
}
