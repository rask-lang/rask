// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

// Line is one item in the cart; prices are in cents.
type Line struct {
	item  string
	qty   int64
	price int64
}

// Cart keeps its lines in the order the items were first added.
type Cart struct {
	lines []Line
}

func (c *Cart) find(item string) int {
	for i, l := range c.lines {
		if l.item == item {
			return i
		}
	}
	return -1
}

func (c *Cart) add(item string, n, price int64) string {
	if i := c.find(item); i >= 0 {
		if c.lines[i].price != price {
			return fmt.Sprintf("error: %s is priced %d", item, c.lines[i].price)
		}
		c.lines[i].qty += n
		return ""
	}
	c.lines = append(c.lines, Line{item: item, qty: n, price: price})
	return ""
}

func (c *Cart) remove(item string, n int64) string {
	i := c.find(item)
	if i < 0 {
		return "error: unknown " + item
	}
	if c.lines[i].qty < n {
		return fmt.Sprintf("error: only %d %s in cart", c.lines[i].qty, item)
	}
	c.lines[i].qty -= n
	if c.lines[i].qty == 0 {
		c.lines = append(c.lines[:i], c.lines[i+1:]...)
	}
	return ""
}

func (c *Cart) total() int64 {
	var sum int64
	for _, l := range c.lines {
		sum += l.qty * l.price
	}
	return sum
}

func solve(input string) string {
	cart := &Cart{}
	var out []string
	for _, line := range strings.Split(input, "\n") {
		w := strings.Fields(line)
		if len(w) == 0 {
			continue
		}
		err := ""
		switch w[0] {
		case "add":
			n, _ := strconv.ParseInt(w[2], 10, 64)
			price, _ := strconv.ParseInt(w[3], 10, 64)
			err = cart.add(w[1], n, price)
		case "remove":
			n, _ := strconv.ParseInt(w[2], 10, 64)
			err = cart.remove(w[1], n)
		case "total":
			out = append(out, fmt.Sprintf("total %d", cart.total()))
		case "show":
			if len(cart.lines) == 0 {
				out = append(out, "(empty)")
				break
			}
			for _, l := range cart.lines {
				out = append(out, fmt.Sprintf("%s x%d @%d", l.item, l.qty, l.price))
			}
			out = append(out, fmt.Sprintf("total %d", cart.total()))
		}
		if err != "" {
			out = append(out, err)
		}
	}
	return strings.Join(out, "\n")
}
