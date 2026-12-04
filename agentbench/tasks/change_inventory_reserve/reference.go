// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// Stock is what the warehouse holds of one item and how much of it is reserved.
type Stock struct {
	units    int64
	reserved int64
}

func (s *Stock) available() int64 { return s.units - s.reserved }

// Reservation remembers its item and size, so ending it needs only its name.
type Reservation struct {
	item  string
	units int64
}

type Warehouse struct {
	items map[string]*Stock
	held  map[string]Reservation
}

func NewWarehouse() *Warehouse {
	return &Warehouse{items: map[string]*Stock{}, held: map[string]Reservation{}}
}

func (h *Warehouse) stock(item string, n int64) {
	if s, ok := h.items[item]; ok {
		s.units += n
	} else {
		h.items[item] = &Stock{units: n}
	}
}

func (h *Warehouse) take(item string, n int64) string {
	s, ok := h.items[item]
	if !ok {
		return "error: unknown " + item
	}
	if s.available() < n {
		return fmt.Sprintf("error: only %d %s available", s.available(), item)
	}
	s.units -= n
	return ""
}

func (h *Warehouse) reserve(id, item string, n int64) string {
	if _, dup := h.held[id]; dup {
		return "error: duplicate reservation " + id
	}
	s, ok := h.items[item]
	if !ok {
		return "error: unknown " + item
	}
	if s.available() < n {
		return fmt.Sprintf("error: only %d %s available", s.available(), item)
	}
	s.reserved += n
	h.held[id] = Reservation{item: item, units: n}
	return ""
}

// end finishes a reservation; ship also takes its units out of the warehouse.
func (h *Warehouse) end(id string, ship bool) string {
	r, ok := h.held[id]
	if !ok {
		return "error: unknown reservation " + id
	}
	delete(h.held, id)
	s := h.items[r.item]
	s.reserved -= r.units
	if ship {
		s.units -= r.units
	}
	return ""
}

func (h *Warehouse) names() []string {
	names := make([]string, 0, len(h.items))
	for n := range h.items {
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
		case "reserve":
			n, _ := strconv.ParseInt(w[3], 10, 64)
			err = house.reserve(w[1], w[2], n)
		case "release":
			err = house.end(w[1], false)
		case "collect":
			err = house.end(w[1], true)
		case "count":
			if s, ok := house.items[w[1]]; ok {
				out = append(out, strconv.FormatInt(s.available(), 10))
			} else {
				err = "error: unknown " + w[1]
			}
		case "report":
			if len(house.items) == 0 {
				out = append(out, "(empty)")
			}
			for _, item := range house.names() {
				s := house.items[item]
				if s.reserved > 0 {
					out = append(out, fmt.Sprintf("%s %d (%d reserved)", item, s.units, s.reserved))
				} else {
					out = append(out, fmt.Sprintf("%s %d", item, s.units))
				}
			}
		}
		if err != "" {
			out = append(out, err)
		}
	}
	return strings.Join(out, "\n")
}
