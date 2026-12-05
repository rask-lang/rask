// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

// Line is one item in the cart; prices are in cents. A deal lives on its line,
// so it goes when the line does.
type Line struct {
	item  string
	qty   int64
	price int64
	deal  int64
}

// Cart keeps its lines in the order the items were first added.
type Cart struct {
	lines  []Line
	coupon int64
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

func (c *Cart) setDeal(item string, k int64) string {
	if k < 2 {
		return fmt.Sprintf("error: bad deal %d", k)
	}
	i := c.find(item)
	if i < 0 {
		return "error: unknown " + item
	}
	c.lines[i].deal = k
	return ""
}

func (c *Cart) setCoupon(pct int64) string {
	if pct < 0 || pct > 99 {
		return fmt.Sprintf("error: bad percent %d", pct)
	}
	c.coupon = pct
	return ""
}

func (c *Cart) total() int64 {
	var sum int64
	for _, l := range c.lines {
		paid := l.qty
		if l.deal > 0 {
			paid -= l.qty / l.deal
		}
		sum += paid * l.price
	}
	return sum * (100 - c.coupon) / 100
}

func (c *Cart) totalText() string {
	if c.coupon > 0 {
		return fmt.Sprintf("total %d (%d%% off)", c.total(), c.coupon)
	}
	return fmt.Sprintf("total %d", c.total())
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
		case "deal":
			k, _ := strconv.ParseInt(w[2], 10, 64)
			err = cart.setDeal(w[1], k)
		case "coupon":
			pct, _ := strconv.ParseInt(w[1], 10, 64)
			err = cart.setCoupon(pct)
		case "total":
			out = append(out, cart.totalText())
		case "show":
			if len(cart.lines) == 0 {
				out = append(out, "(empty)")
				break
			}
			for _, l := range cart.lines {
				if l.deal > 0 {
					out = append(out, fmt.Sprintf("%s x%d @%d (every %dth free)", l.item, l.qty, l.price, l.deal))
				} else {
					out = append(out, fmt.Sprintf("%s x%d @%d", l.item, l.qty, l.price))
				}
			}
			out = append(out, cart.totalText())
		}
		if err != "" {
			out = append(out, err)
		}
	}
	return strings.Join(out, "\n")
}
