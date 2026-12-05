// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

// cache keeps keys ordered from least to most recently used.
type cache struct {
	capacity int
	order    []string
	values   map[string]string
}

func (c *cache) touch(key string) {
	for i, k := range c.order {
		if k == key {
			c.order = append(c.order[:i], c.order[i+1:]...)
			break
		}
	}
	c.order = append(c.order, key)
}

func solve(input string) string {
	lines := strings.Split(input, "\n")
	capacity, _ := strconv.Atoi(strings.TrimSpace(lines[0]))
	c := &cache{capacity: capacity, values: map[string]string{}}

	var out []string
	for _, line := range lines[1:] {
		p := strings.Fields(line)
		if len(p) == 0 {
			continue
		}
		switch p[0] {
		case "put":
			c.values[p[1]] = p[2]
			c.touch(p[1])
			if len(c.order) > c.capacity {
				oldest := c.order[0]
				c.order = c.order[1:]
				delete(c.values, oldest)
				out = append(out, "evict "+oldest)
			}
		case "get":
			if v, ok := c.values[p[1]]; ok {
				c.touch(p[1])
				out = append(out, v)
			} else {
				out = append(out, "miss")
			}
		case "keys":
			if len(c.order) == 0 {
				out = append(out, "(empty)")
				break
			}
			newestFirst := make([]string, len(c.order))
			for i, k := range c.order {
				newestFirst[len(c.order)-1-i] = k
			}
			out = append(out, strings.Join(newestFirst, " "))
		}
	}
	return strings.Join(out, "\n")
}
