// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strings"
)

// Person owns their reports, so the chart is a tree of nested values.
type Person struct {
	name    string
	reports []*Person
}

// find looks for a name anywhere in the list and below it.
func find(people []*Person, name string) *Person {
	for _, p := range people {
		if p.name == name {
			return p
		}
		if found := find(p.reports, name); found != nil {
			return found
		}
	}
	return nil
}

// headcount is everyone below this person, at any depth.
func headcount(p *Person) int {
	n := len(p.reports)
	for _, r := range p.reports {
		n += headcount(r)
	}
	return n
}

func render(people []*Person, depth int, out *[]string) {
	for _, p := range people {
		*out = append(*out, strings.Repeat("  ", depth)+p.name)
		render(p.reports, depth+1, out)
	}
}

func solve(input string) string {
	var tops []*Person
	var out []string
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		switch w[0] {
		case "hire":
			name, boss := w[1], w[2]
			if find(tops, name) != nil {
				out = append(out, fmt.Sprintf("error: duplicate %s", name))
			} else if boss == "-" {
				tops = append(tops, &Person{name: name})
			} else if b := find(tops, boss); b != nil {
				b.reports = append(b.reports, &Person{name: name})
			} else {
				out = append(out, fmt.Sprintf("error: unknown boss %s", boss))
			}
		case "show":
			if len(tops) == 0 {
				out = append(out, "(empty)")
			} else {
				render(tops, 0, &out)
			}
		case "team":
			if p := find(tops, w[1]); p != nil {
				out = append(out, fmt.Sprint(headcount(p)))
			} else {
				out = append(out, fmt.Sprintf("error: unknown %s", w[1]))
			}
		}
	}
	return strings.Join(out, "\n")
}
