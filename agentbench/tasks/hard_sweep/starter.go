// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// Bank accounts driven by commands. After every move, the watch rules are
// checked in the order they were added.

type Watch struct {
	account string
	below   int64
}

type Bank struct {
	accounts map[string]int64
	watches  []Watch
	out      []string
}

func (b *Bank) check() {
	for _, w := range b.watches {
		if bal := b.accounts[w.account]; bal < w.below {
			b.out = append(b.out, fmt.Sprintf("alert %s %d", w.account, bal))
		}
	}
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
	b.accounts[from] -= amount
	b.accounts[to] += amount
	b.check()
}

func (b *Bank) watch(account string, below int64) {
	if _, ok := b.accounts[account]; !ok {
		b.out = append(b.out, "error: no account "+account)
		return
	}
	b.watches = append(b.watches, Watch{account, below})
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
		case "balance":
			b.balance(w[1])
		case "list":
			b.list()
		}
	}
	return strings.Join(b.out, "\n")
}
