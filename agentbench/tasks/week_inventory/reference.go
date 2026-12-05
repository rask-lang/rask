// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

type item struct {
	name  string
	sku   string // empty means no SKU
	price int
}

func solve(input string) string {
	lines := strings.Split(input, "\n")
	sep := 0
	for i, line := range lines {
		if line == "---" {
			sep = i
			break
		}
	}

	var items []item
	for _, line := range lines[:sep] {
		if strings.TrimSpace(line) == "" {
			continue
		}
		f := strings.Split(line, "|")
		price, _ := strconv.Atoi(strings.TrimSpace(f[2]))
		items = append(items, item{strings.TrimSpace(f[0]), strings.TrimSpace(f[1]), price})
	}

	find := func(name string) *item {
		for i := range items {
			if items[i].name == name {
				return &items[i]
			}
		}
		return nil
	}

	var out []string
	for _, q := range lines[sep+1:] {
		if strings.TrimSpace(q) == "" {
			continue
		}
		cmd, arg, _ := strings.Cut(q, " ")
		switch cmd {
		case "sku":
			if it := find(arg); it != nil && it.sku != "" {
				out = append(out, it.sku)
			} else {
				out = append(out, "unknown")
			}
		case "price":
			if it := find(arg); it != nil {
				out = append(out, strconv.Itoa(it.price))
			} else {
				out = append(out, "-1")
			}
		case "labels":
			labels := make([]string, len(items))
			for i, it := range items {
				labels[i] = it.name
				if it.sku != "" {
					labels[i] += " (" + it.sku + ")"
				}
			}
			out = append(out, strings.Join(labels, ", "))
		}
	}
	return strings.Join(out, "\n")
}
