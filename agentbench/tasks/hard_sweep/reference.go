// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// Bank accounts driven by commands. After every move, the rules are checked in
// the order they were added; a sweep is a move too, so it checks them again.

// A watch rule alerts below limit; a sweep rule moves the excess above limit
// to dest.
type Rule struct {
	sweep   bool
	account string
	limit   int64
	dest    string
}

const maxSweeps = 20

type Bank struct {
	accounts map[string]int64
	rules    []Rule
	out      []string
}

// Checks every rule once, in order. Answers false when the sweeps it has set
// off pass maxSweeps.
func (b *Bank) check(sweeps *int, lines *[]string) bool {
	for _, r := range b.rules {
		bal := b.accounts[r.account]
		if !r.sweep {
			if bal < r.limit {
				*lines = append(*lines, fmt.Sprintf("alert %s %d", r.account, bal))
			}
			continue
		}
		if bal <= r.limit {
			continue
		}
		*sweeps++
		if *sweeps > maxSweeps {
			return false
		}
		excess := bal - r.limit
		b.accounts[r.account] -= excess
		b.accounts[r.dest] += excess
		*lines = append(*lines, fmt.Sprintf("sweep %s %d %s", r.account, excess, r.dest))
		if !b.check(sweeps, lines) {
			return false
		}
	}
	return true
}

func (b *Bank) open(account string, amount int64) {
	if _, ok := b.accounts[account]; ok {
		b.out = append(b.out, "error: "+account+" exists")
		return
	}
	b.accounts[account] = amount
}

func (b *Bank) transfer(from, to string, amount int64) {
	for _, name := range []string{from, to} {
		if _, ok := b.accounts[name]; !ok {
			b.out = append(b.out, "error: no account "+name)
			return
		}
	}
	if b.accounts[from] < amount {
		b.out = append(b.out, "error: insufficient "+from)
		return
	}
	before := map[string]int64{}
	for k, v := range b.accounts {
		before[k] = v
	}
	b.accounts[from] -= amount
	b.accounts[to] += amount
	sweeps := 0
	var lines []string
	if !b.check(&sweeps, &lines) {
		b.accounts = before
		b.out = append(b.out, "error: sweep loop")
		return
	}
	b.out = append(b.out, lines...)
}

func (b *Bank) watch(account string, below int64) {
	if _, ok := b.accounts[account]; !ok {
		b.out = append(b.out, "error: no account "+account)
		return
	}
	b.rules = append(b.rules, Rule{account: account, limit: below})
}

func (b *Bank) addSweep(account string, above int64, dest string) {
	for _, name := range []string{account, dest} {
		if _, ok := b.accounts[name]; !ok {
			b.out = append(b.out, "error: no account "+name)
			return
		}
	}
	if account == dest {
		b.out = append(b.out, "error: sweep to self")
		return
	}
	b.rules = append(b.rules, Rule{sweep: true, account: account, limit: above, dest: dest})
}

func (b *Bank) balance(account string) {
	bal, ok := b.accounts[account]
	if !ok {
		b.out = append(b.out, "error: no account "+account)
		return
	}
	b.out = append(b.out, strconv.FormatInt(bal, 10))
}

func (b *Bank) list() {
	var names []string
	for name := range b.accounts {
		names = append(names, name)
	}
	if len(names) == 0 {
		b.out = append(b.out, "(none)")
		return
	}
	sort.Strings(names)
	for _, name := range names {
		b.out = append(b.out, fmt.Sprintf("%s %d", name, b.accounts[name]))
	}
}

func num(s string) int64 {
	n, _ := strconv.ParseInt(s, 10, 64)
	return n
}

func solve(input string) string {
	b := &Bank{accounts: map[string]int64{}}
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		switch w[0] {
		case "open":
			b.open(w[1], num(w[2]))
		case "move":
			b.transfer(w[1], w[2], num(w[3]))
		case "watch":
			b.watch(w[1], num(w[3]))
		case "sweep":
			b.addSweep(w[1], num(w[3]), w[5])
		case "balance":
			b.balance(w[1])
		case "list":
			b.list()
		}
	}
	return strings.Join(b.out, "\n")
}
