// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// Warehouse keeps a count of units per item.
type Warehouse struct {
	units map[string]int64
}

func NewWarehouse() *Warehouse {
	return &Warehouse{units: map[string]int64{}}
}

func (h *Warehouse) stock(item string, n int64) {
	h.units[item] += n
}

func (h *Warehouse) take(item string, n int64) string {
	have, ok := h.units[item]
	if !ok {
		return "error: unknown " + item
	}
	if have < n {
		return fmt.Sprintf("error: only %d %s on hand", have, item)
	}
	h.units[item] -= n
	return ""
}

func (h *Warehouse) names() []string {
	names := make([]string, 0, len(h.units))
	for n := range h.units {
		names = append(names, n)
	}
	sort.Strings(names)
	return names
}

func solve(input string) string {
	house := NewWarehouse()
	var out []string
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		err := ""
		switch w[0] {
		case "stock":
			n, _ := strconv.ParseInt(w[2], 10, 64)
			house.stock(w[1], n)
		case "take":
			n, _ := strconv.ParseInt(w[2], 10, 64)
			err = house.take(w[1], n)
		case "count":
			if have, ok := house.units[w[1]]; ok {
				out = append(out, strconv.FormatInt(have, 10))
			} else {
				err = "error: unknown " + w[1]
			}
		case "report":
			if len(house.units) == 0 {
				out = append(out, "(empty)")
			}
			for _, item := range house.names() {
				out = append(out, fmt.Sprintf("%s %d", item, house.units[item]))
			}
		}
		if err != "" {
			out = append(out, err)
		}
	}
	return strings.Join(out, "\n")
}
