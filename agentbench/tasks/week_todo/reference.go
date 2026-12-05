// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

type todo struct {
	id   int
	text string
	done bool
}

func solve(input string) string {
	var items []todo
	nextID := 1
	var out []string

	find := func(arg string) int {
		id, err := strconv.Atoi(strings.TrimSpace(arg))
		if err != nil {
			return -1
		}
		for i, it := range items {
			if it.id == id {
				return i
			}
		}
		return -1
	}

	for _, line := range strings.Split(input, "\n") {
		if strings.TrimSpace(line) == "" {
			continue
		}
		cmd, rest, _ := strings.Cut(line, " ")
		switch cmd {
		case "add":
			items = append(items, todo{id: nextID, text: rest})
			out = append(out, fmt.Sprintf("added %d", nextID))
			nextID++
		case "done", "remove":
			i := find(rest)
			if i < 0 {
				out = append(out, "error: no item "+rest)
			} else if cmd == "done" {
				items[i].done = true
			} else {
				items = append(items[:i], items[i+1:]...)
			}
		case "list":
			visible := func(it todo) bool {
				switch rest {
				case "":
					return true
				case "open":
					return !it.done
				case "done":
					return it.done
				}
				return false
			}
			shown := 0
			for _, it := range items {
				if !visible(it) {
					continue
				}
				mark := " "
				if it.done {
					mark = "x"
				}
				out = append(out, fmt.Sprintf("%d [%s] %s", it.id, mark, it.text))
				shown++
			}
			if shown == 0 {
				out = append(out, "(nothing)")
			}
		}
	}
	return strings.Join(out, "\n")
}
