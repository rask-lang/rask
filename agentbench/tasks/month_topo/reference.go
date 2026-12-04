// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"container/heap"
	"sort"
	"strings"
)

type nameHeap []string

func (h nameHeap) Len() int           { return len(h) }
func (h nameHeap) Less(i, j int) bool { return h[i] < h[j] }
func (h nameHeap) Swap(i, j int)      { h[i], h[j] = h[j], h[i] }
func (h *nameHeap) Push(x any)        { *h = append(*h, x.(string)) }
func (h *nameHeap) Pop() any {
	old := *h
	last := old[len(old)-1]
	*h = old[:len(old)-1]
	return last
}

func solve(input string) string {
	nodes := map[string]bool{}
	after := map[string]map[string]bool{} // after[a] holds the tasks that must follow a
	waiting := map[string]int{}           // how many distinct tasks each one still waits on

	for _, line := range strings.Split(input, "\n") {
		f := strings.Fields(line)
		switch len(f) {
		case 0:
		case 1:
			nodes[f[0]] = true
		default:
			a, b := f[0], f[2] // "a -> b"
			nodes[a], nodes[b] = true, true
			if after[a] == nil {
				after[a] = map[string]bool{}
			}
			if !after[a][b] {
				after[a][b] = true
				waiting[b]++
			}
		}
	}

	ready := &nameHeap{}
	for n := range nodes {
		if waiting[n] == 0 {
			heap.Push(ready, n)
		}
	}
	var order []string
	placed := map[string]bool{}
	for ready.Len() > 0 {
		u := heap.Pop(ready).(string)
		order = append(order, u)
		placed[u] = true
		for v := range after[u] {
			waiting[v]--
			if waiting[v] == 0 {
				heap.Push(ready, v)
			}
		}
	}

	if len(order) < len(nodes) {
		var stuck []string
		for n := range nodes {
			if !placed[n] {
				stuck = append(stuck, n)
			}
		}
		sort.Strings(stuck)
		return "cycle: " + strings.Join(stuck, " ")
	}
	return strings.Join(order, "\n")
}
