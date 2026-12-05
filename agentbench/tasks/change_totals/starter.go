// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
	"time"
)

// Order is one line of input.
type Order struct {
	customer string
	item     string
	quantity int64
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

func solve(input string) string {
	orders := parse(input)
	totals := map[string]int64{}
	unknown := 0
	for _, o := range orders {
		price := slow(o.item)
		if _, ok := totals[o.customer]; !ok {
			totals[o.customer] = 0
		}
		if price < 0 {
			unknown++
		} else {
			totals[o.customer] += price * o.quantity
		}
	}
	names := make([]string, 0, len(totals))
	for name := range totals {
		names = append(names, name)
	}
	sort.Strings(names)
	var out []string
	for _, name := range names {
		out = append(out, fmt.Sprintf("%s %d", name, totals[name]))
	}
	out = append(out, fmt.Sprintf("unknown %d", unknown))
	return strings.Join(out, "\n")
}
