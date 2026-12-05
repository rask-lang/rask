// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// A small spreadsheet. A cell holds a number or a formula: cells and integers
// joined by `+` and `-`. A formula's value is stored and worked out again only
// when something it reads changes.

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
	terms   []Term
	refs    []string
}

type Sheet struct {
	cells   map[string]*Cell
	values  map[string]int64
	readers map[string]map[string]bool // cell → formulas that read it
	evals   int
}

func (s *Sheet) value(cell string) int64 { return s.values[cell] }

func (s *Sheet) isFormula(cell string) bool {
	c, ok := s.cells[cell]
	return ok && c.formula != ""
}

// Does start read goal, directly or through other formulas?
func (s *Sheet) reaches(start, goal string) bool {
	seen := map[string]bool{}
	stack := []string{start}
	for len(stack) > 0 {
		c := stack[len(stack)-1]
		stack = stack[:len(stack)-1]
		if c == goal {
			return true
		}
		if seen[c] {
			continue
		}
		seen[c] = true
		if cell, ok := s.cells[c]; ok {
			stack = append(stack, cell.refs...)
		}
	}
	return false
}

// Every formula that reads cell, directly or through other formulas.
func (s *Sheet) dependents(cell string) map[string]bool {
	seen := map[string]bool{}
	stack := []string{cell}
	for len(stack) > 0 {
		c := stack[len(stack)-1]
		stack = stack[:len(stack)-1]
		for d := range s.readers[c] {
			if !seen[d] {
				seen[d] = true
				stack = append(stack, d)
			}
		}
	}
	return seen
}

func sortedCells(set map[string]bool) []string {
	var names []string
	for n := range set {
		names = append(names, n)
	}
	sort.Slice(names, func(i, j int) bool { return cellKey(names[i]) < cellKey(names[j]) })
	return names
}

func (s *Sheet) evaluate(cell string) {
	c := s.cells[cell]
	s.evals++
	var total int64
	for _, t := range c.terms {
		if t.cell == "" {
			total += t.sign * t.number
		} else {
			total += t.sign * s.value(t.cell)
		}
	}
	s.values[cell] = total
}

// cell changed: work out it and everything that reads it, once each, each
// after every cell it reads.
func (s *Sheet) recompute(cell string) {
	pending := s.dependents(cell)
	if s.isFormula(cell) {
		pending[cell] = true
	}
	done := map[string]bool{}
	var order []string
	var visit func(c string)
	visit = func(c string) {
		if done[c] {
			return
		}
		done[c] = true
		for _, r := range s.cells[c].refs {
			if pending[r] {
				visit(r)
			}
		}
		order = append(order, c)
	}
	for _, c := range sortedCells(pending) {
		visit(c)
	}
	for _, c := range order {
		s.evaluate(c)
	}
}

func (s *Sheet) unlink(cell string) {
	c, ok := s.cells[cell]
	if !ok {
		return
	}
	for _, r := range c.refs {
		delete(s.readers[r], cell)
	}
}

func (s *Sheet) set(cell, text string) string {
	if strings.HasPrefix(text, "=") {
		formula := text[1:]
		terms := parseTerms(formula)
		var refs []string
		for _, t := range terms {
			if t.cell != "" {
				refs = append(refs, t.cell)
			}
		}
		for _, r := range refs {
			if s.reaches(r, cell) {
				return "error: cycle at " + cell
			}
		}
		s.unlink(cell)
		for _, r := range refs {
			if s.readers[r] == nil {
				s.readers[r] = map[string]bool{}
			}
			s.readers[r][cell] = true
		}
		s.cells[cell] = &Cell{formula: formula, terms: terms, refs: refs}
	} else {
		s.unlink(cell)
		n, _ := strconv.ParseInt(text, 10, 64)
		s.cells[cell] = &Cell{number: n}
		s.values[cell] = n
	}
	s.recompute(cell)
	return ""
}

func (s *Sheet) clear(cell string) {
	if _, ok := s.cells[cell]; !ok {
		return
	}
	s.unlink(cell)
	delete(s.cells, cell)
	delete(s.values, cell)
	s.recompute(cell)
}

func (s *Sheet) deps(cell string) string {
	names := sortedCells(s.dependents(cell))
	if len(names) == 0 {
		return "(none)"
	}
	return strings.Join(names, " ")
}

func (s *Sheet) show() []string {
	all := map[string]bool{}
	for name := range s.cells {
		all[name] = true
	}
	if len(all) == 0 {
		return []string{"(empty)"}
	}
	var out []string
	for _, name := range sortedCells(all) {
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
	sheet := &Sheet{cells: map[string]*Cell{}, values: map[string]int64{}, readers: map[string]map[string]bool{}}
	var out []string
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		switch w[0] {
		case "set":
			if e := sheet.set(w[1], w[2]); e != "" {
				out = append(out, e)
			}
		case "clear":
			sheet.clear(w[1])
		case "get":
			out = append(out, strconv.FormatInt(sheet.value(w[1]), 10))
		case "show":
			out = append(out, sheet.show()...)
		case "deps":
			out = append(out, sheet.deps(w[1]))
		case "evals":
			out = append(out, strconv.Itoa(sheet.evals))
		}
	}
	return strings.Join(out, "\n")
}
