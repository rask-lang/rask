// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// A small spreadsheet. A cell holds a number or a formula: cells and integers
// joined by `+` and `-`. A formula is worked out whenever something reads it.

type Term struct {
	sign   int64
	cell   string // empty when the term is a number
	number int64
}

// `A1+3-B2` → +A1, +3, -B2.
func parseTerms(expr string) []Term {
	var terms []Term
	sign := int64(1)
	body := ""
	flush := func() {
		if body == "" {
			return
		}
		if n, err := strconv.ParseInt(body, 10, 64); err == nil {
			terms = append(terms, Term{sign: sign, number: n})
		} else {
			terms = append(terms, Term{sign: sign, cell: body})
		}
	}
	for _, c := range expr {
		if c == '+' || c == '-' {
			flush()
			body = ""
			sign = 1
			if c == '-' {
				sign = -1
			}
		} else {
			body += string(c)
		}
	}
	flush()
	return terms
}

// Column first, then row as a number: A2 < A10 < B1.
func cellKey(cell string) int {
	row, _ := strconv.Atoi(cell[1:])
	return int(cell[0])*1000 + row
}

type Cell struct {
	number  int64
	formula string // empty for a plain number
}

type Sheet struct {
	cells map[string]Cell
}

func (s *Sheet) value(cell string) int64 {
	c, ok := s.cells[cell]
	if !ok {
		return 0
	}
	if c.formula == "" {
		return c.number
	}
	var total int64
	for _, t := range parseTerms(c.formula) {
		if t.cell == "" {
			total += t.sign * t.number
		} else {
			total += t.sign * s.value(t.cell)
		}
	}
	return total
}

func (s *Sheet) set(cell, text string) {
	if strings.HasPrefix(text, "=") {
		s.cells[cell] = Cell{formula: text[1:]}
	} else {
		n, _ := strconv.ParseInt(text, 10, 64)
		s.cells[cell] = Cell{number: n}
	}
}

func (s *Sheet) clear(cell string) {
	delete(s.cells, cell)
}

func (s *Sheet) show() []string {
	var names []string
	for name := range s.cells {
		names = append(names, name)
	}
	if len(names) == 0 {
		return []string{"(empty)"}
	}
	sort.Slice(names, func(i, j int) bool { return cellKey(names[i]) < cellKey(names[j]) })
	var out []string
	for _, name := range names {
		c := s.cells[name]
		if c.formula == "" {
			out = append(out, fmt.Sprintf("%s = %d", name, s.value(name)))
		} else {
			out = append(out, fmt.Sprintf("%s = %d (%s)", name, s.value(name), c.formula))
		}
	}
	return out
}

func solve(input string) string {
	sheet := &Sheet{cells: map[string]Cell{}}
	var out []string
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		switch w[0] {
		case "set":
			sheet.set(w[1], w[2])
		case "clear":
			sheet.clear(w[1])
		case "get":
			out = append(out, strconv.FormatInt(sheet.value(w[1]), 10))
		case "show":
			out = append(out, sheet.show()...)
		}
	}
	return strings.Join(out, "\n")
}
