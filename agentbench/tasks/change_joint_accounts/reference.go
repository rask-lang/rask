// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// Account is shared by every member who holds it; the pointer is its identity.
type Account struct {
	balance int64
}

// Bank maps each member to the account they hold.
type Bank struct {
	members map[string]*Account
}

func NewBank() *Bank {
	return &Bank{members: map[string]*Account{}}
}

func (b *Bank) join(name string) string {
	if _, ok := b.members[name]; ok {
		return "error: duplicate " + name
	}
	b.members[name] = &Account{}
	return ""
}

func (b *Bank) deposit(name string, amount int64) string {
	m, ok := b.members[name]
	if !ok {
		return "error: unknown " + name
	}
	m.balance += amount
	return ""
}

func (b *Bank) withdraw(name string, amount int64) string {
	m, ok := b.members[name]
	if !ok {
		return "error: unknown " + name
	}
	if m.balance < amount {
		return "error: insufficient funds"
	}
	m.balance -= amount
	return ""
}

func (b *Bank) transfer(from, to string, amount int64) string {
	f, ok := b.members[from]
	if !ok {
		return "error: unknown " + from
	}
	t, ok := b.members[to]
	if !ok {
		return "error: unknown " + to
	}
	if f.balance < amount {
		return "error: insufficient funds"
	}
	f.balance -= amount
	t.balance += amount
	return ""
}

// share makes a and c hold one account, along with everyone who held either.
func (b *Bank) share(a, c string) string {
	x, ok := b.members[a]
	if !ok {
		return "error: unknown " + a
	}
	y, ok := b.members[c]
	if !ok {
		return "error: unknown " + c
	}
	if x == y {
		return ""
	}
	x.balance += y.balance
	for name, acct := range b.members {
		if acct == y {
			b.members[name] = x
		}
	}
	return ""
}

func (b *Bank) holders(name string) []string {
	var out []string
	for _, n := range b.names() {
		if b.members[n] == b.members[name] {
			out = append(out, n)
		}
	}
	return out
}

func (b *Bank) names() []string {
	names := make([]string, 0, len(b.members))
	for n := range b.members {
		names = append(names, n)
	}
	sort.Strings(names)
	return names
}

func solve(input string) string {
	bank := NewBank()
	var out []string
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		err := ""
		switch w[0] {
		case "join":
			err = bank.join(w[1])
		case "deposit":
			n, _ := strconv.ParseInt(w[2], 10, 64)
			err = bank.deposit(w[1], n)
		case "withdraw":
			n, _ := strconv.ParseInt(w[2], 10, 64)
			err = bank.withdraw(w[1], n)
		case "transfer":
			n, _ := strconv.ParseInt(w[3], 10, 64)
			err = bank.transfer(w[1], w[2], n)
		case "share":
			err = bank.share(w[1], w[2])
		case "holders":
			if _, ok := bank.members[w[1]]; ok {
				out = append(out, strings.Join(bank.holders(w[1]), " "))
			} else {
				err = "error: unknown " + w[1]
			}
		case "balance":
			if m, ok := bank.members[w[1]]; ok {
				out = append(out, fmt.Sprintf("%s: %d", w[1], m.balance))
			} else {
				err = "error: unknown " + w[1]
			}
		case "report":
			var total int64
			counted := map[*Account]bool{}
			for _, name := range bank.names() {
				acct := bank.members[name]
				out = append(out, fmt.Sprintf("%s %d", name, acct.balance))
				if !counted[acct] {
					counted[acct] = true
					total += acct.balance
				}
			}
			out = append(out, fmt.Sprintf("total %d", total))
		}
		if err != "" {
			out = append(out, err)
		}
	}
	return strings.Join(out, "\n")
}
