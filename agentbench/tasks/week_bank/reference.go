// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

type ledger map[string]int64

func (l ledger) transfer(from, to string, amount int64) string {
	if _, ok := l[from]; !ok {
		return "error: no account " + from
	}
	if _, ok := l[to]; !ok {
		return "error: no account " + to
	}
	if amount <= 0 {
		return "error: amount must be positive"
	}
	if l[from] < amount {
		return "error: insufficient funds in " + from
	}
	l[from] -= amount
	l[to] += amount
	return ""
}

func solve(input string) string {
	accounts := ledger{}
	var out []string
	say := func(msg string) {
		if msg != "" {
			out = append(out, msg)
		}
	}
	amountAt := func(s string) int64 {
		n, _ := strconv.ParseInt(s, 10, 64)
		return n
	}

	for _, line := range strings.Split(input, "\n") {
		p := strings.Fields(line)
		if len(p) == 0 {
			continue
		}
		switch p[0] {
		case "open":
			if _, ok := accounts[p[1]]; ok {
				say("error: " + p[1] + " already exists")
			} else {
				accounts[p[1]] = 0
			}
		case "deposit":
			n := amountAt(p[2])
			if _, ok := accounts[p[1]]; !ok {
				say("error: no account " + p[1])
			} else if n <= 0 {
				say("error: amount must be positive")
			} else {
				accounts[p[1]] += n
			}
		case "withdraw":
			n := amountAt(p[2])
			if _, ok := accounts[p[1]]; !ok {
				say("error: no account " + p[1])
			} else if n <= 0 {
				say("error: amount must be positive")
			} else if accounts[p[1]] < n {
				say("error: insufficient funds in " + p[1])
			} else {
				accounts[p[1]] -= n
			}
		case "transfer":
			say(accounts.transfer(p[1], p[2], amountAt(p[3])))
		case "balance":
			if bal, ok := accounts[p[1]]; ok {
				say(fmt.Sprintf("%s %d", p[1], bal))
			} else {
				say("error: no account " + p[1])
			}
		case "report":
			names := make([]string, 0, len(accounts))
			for name := range accounts {
				names = append(names, name)
			}
			sort.Strings(names)
			for _, name := range names {
				say(fmt.Sprintf("%s %d", name, accounts[name]))
			}
		}
	}
	return strings.Join(out, "\n")
}
