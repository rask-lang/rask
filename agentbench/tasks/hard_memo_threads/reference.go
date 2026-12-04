// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strings"
	"sync"
	"time"
)

// Prices items from a recipe book. A base item's price comes from lookup; a
// recipe costs 1 plus its parts. Every price worked out is remembered.
//
// The base items the queries reach are found first and looked up on eight
// worker goroutines, so the waits overlap. The recipes are then priced in
// query order from those prices.

const workers = 8

// Stands in for a remote call: every lookup takes about 100ms.
func lookup(name string) int64 {
	time.Sleep(100 * time.Millisecond)
	var total int64
	for _, b := range []byte(name) {
		total += int64(b)
	}
	return total*7%90 + 10
}

type Recipe struct {
	base  bool
	parts []string
}

type Book struct {
	recipes map[string]Recipe
	prices  map[string]int64
	lookups int
}

func parseBook(lines []string) *Book {
	b := &Book{recipes: map[string]Recipe{}, prices: map[string]int64{}}
	for _, line := range lines {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		var parts []string
		if len(w) > 2 {
			parts = w[2:]
		}
		b.recipes[w[0]] = Recipe{base: w[1] == "base", parts: parts}
	}
	return b
}

func (b *Book) price(item string) int64 {
	if p, ok := b.prices[item]; ok {
		return p
	}
	r := b.recipes[item]
	var total int64
	if r.base {
		b.lookups++
		total = lookup(item)
	} else {
		total = 1
		for _, part := range r.parts {
			total += b.price(part)
		}
	}
	b.prices[item] = total
	return total
}

// Every base item behind items, each once.
func (b *Book) basesBehind(items []string) []string {
	seen := map[string]bool{}
	var bases []string
	var stack []string
	for _, item := range items {
		if _, ok := b.recipes[item]; ok {
			stack = append(stack, item)
		}
	}
	for len(stack) > 0 {
		item := stack[len(stack)-1]
		stack = stack[:len(stack)-1]
		if seen[item] {
			continue
		}
		seen[item] = true
		r := b.recipes[item]
		if r.base {
			bases = append(bases, item)
		} else {
			stack = append(stack, r.parts...)
		}
	}
	return bases
}

// Looks up every base on `workers` goroutines, worker w taking every w-th.
func (b *Book) fetch(bases []string) {
	results := make([]int64, len(bases))
	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func(w int) {
			defer wg.Done()
			for i := w; i < len(bases); i += workers {
				results[i] = lookup(bases[i])
			}
		}(w)
	}
	wg.Wait()
	for i, name := range bases {
		b.prices[name] = results[i]
		b.lookups++
	}
}

func solve(input string) string {
	var head, queries []string
	seenDivider := false
	for _, line := range strings.Split(input, "\n") {
		if strings.TrimSpace(line) == "---" {
			seenDivider = true
		} else if seenDivider {
			queries = append(queries, strings.TrimSpace(line))
		} else {
			head = append(head, line)
		}
	}
	book := parseBook(head)
	book.fetch(book.basesBehind(queries))
	var out []string
	for _, q := range queries {
		if q == "" {
			continue
		}
		if _, ok := book.recipes[q]; ok {
			out = append(out, fmt.Sprintf("%s %d", q, book.price(q)))
		} else {
			out = append(out, q+" unknown")
		}
	}
	out = append(out, fmt.Sprintf("lookups %d", book.lookups))
	return strings.Join(out, "\n")
}
