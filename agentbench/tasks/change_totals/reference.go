// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
)

const workers = 8

// Order is one line of input.
type Order struct {
	customer string
	item     string
	quantity int64
}

// Totals is what the workers add to; the mutex guards both fields.
type Totals struct {
	mu      sync.Mutex
	owed    map[string]int64
	unknown int
}

// slow stands in for a price lookup over the network: every call takes about
// 100ms. It returns the unit price, or -1 for an item the catalogue doesn't know.
func slow(item string) int64 {
	time.Sleep(100 * time.Millisecond)
	if strings.HasPrefix(item, "x") {
		return -1
	}
	return int64(len(item))*7%50 + 3
}

func parse(input string) []Order {
	var orders []Order
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		q, _ := strconv.ParseInt(w[2], 10, 64)
		orders = append(orders, Order{customer: w[0], item: w[1], quantity: q})
	}
	return orders
}

// add takes the lock only for the update, never across the lookup.
func (t *Totals) add(o Order, price int64) {
	t.mu.Lock()
	defer t.mu.Unlock()
	if _, ok := t.owed[o.customer]; !ok {
		t.owed[o.customer] = 0
	}
	if price < 0 {
		t.unknown++
	} else {
		t.owed[o.customer] += price * o.quantity
	}
}

func solve(input string) string {
	orders := parse(input)
	totals := &Totals{owed: map[string]int64{}}
	next := make(chan Order)
	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for o := range next {
				totals.add(o, slow(o.item))
			}
		}()
	}
	for _, o := range orders {
		next <- o
	}
	close(next)
	wg.Wait()

	names := make([]string, 0, len(totals.owed))
	for name := range totals.owed {
		names = append(names, name)
	}
	sort.Strings(names)
	var out []string
	for _, name := range names {
		out = append(out, fmt.Sprintf("%s %d", name, totals.owed[name]))
	}
	out = append(out, fmt.Sprintf("unknown %d", totals.unknown))
	return strings.Join(out, "\n")
}
