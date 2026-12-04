// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strings"
)

// Person knows their boss as well as their reports. Top-level people report to
// a hidden root named "-".
type Person struct {
	name    string
	boss    *Person
	reports []*Person
}

type Org struct {
	root   *Person
	byName map[string]*Person
}

func NewOrg() *Org {
	root := &Person{name: "-"}
	return &Org{root: root, byName: map[string]*Person{"-": root}}
}

func (o *Org) Hire(name, boss string) error {
	if _, ok := o.byName[name]; ok {
		return fmt.Errorf("duplicate %s", name)
	}
	b, ok := o.byName[boss]
	if !ok {
		return fmt.Errorf("unknown boss %s", boss)
	}
	p := &Person{name: name, boss: b}
	b.reports = append(b.reports, p)
	o.byName[name] = p
	return nil
}

// within reports whether p is root or somewhere below it.
func within(p, root *Person) bool {
	for ; p != nil; p = p.boss {
		if p == root {
			return true
		}
	}
	return false
}

func (o *Org) Move(name, boss string) error {
	p, ok := o.byName[name]
	if !ok {
		return fmt.Errorf("unknown %s", name)
	}
	b, ok := o.byName[boss]
	if !ok {
		return fmt.Errorf("unknown boss %s", boss)
	}
	if within(b, p) {
		return fmt.Errorf("cycle")
	}
	old := p.boss
	for i, r := range old.reports {
		if r == p {
			old.reports = append(old.reports[:i], old.reports[i+1:]...)
			break
		}
	}
	p.boss = b
	b.reports = append(b.reports, p)
	return nil
}

// Chain is the path from a person up to the top.
func (o *Org) Chain(name string) (string, bool) {
	p, ok := o.byName[name]
	if !ok {
		return "", false
	}
	var names []string
	for ; p != o.root; p = p.boss {
		names = append(names, p.name)
	}
	return strings.Join(names, " > "), true
}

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
	org := NewOrg()
	var out []string
	fail := func(err error) {
		if err != nil {
			out = append(out, "error: "+err.Error())
		}
	}
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		switch w[0] {
		case "hire":
			fail(org.Hire(w[1], w[2]))
		case "move":
			fail(org.Move(w[1], w[2]))
		case "show":
			if len(org.root.reports) == 0 {
				out = append(out, "(empty)")
			} else {
				render(org.root.reports, 0, &out)
			}
		case "team":
			if p, ok := org.byName[w[1]]; ok {
				out = append(out, fmt.Sprint(headcount(p)))
			} else {
				out = append(out, fmt.Sprintf("error: unknown %s", w[1]))
			}
		case "chain":
			if path, ok := org.Chain(w[1]); ok {
				out = append(out, path)
			} else {
				out = append(out, fmt.Sprintf("error: unknown %s", w[1]))
			}
		}
	}
	return strings.Join(out, "\n")
}
