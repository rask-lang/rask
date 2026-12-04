// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

func solve(input string) string {
	var stack []int64
	var out []string
	for _, line := range strings.Split(input, "\n") {
		parts := strings.Fields(line)
		if len(parts) == 0 {
			continue
		}
		n := len(stack)
		switch parts[0] {
		case "push":
			v, _ := strconv.ParseInt(parts[1], 10, 64)
			stack = append(stack, v)
		case "pop":
			if n == 0 {
				out = append(out, "empty")
			} else {
				out = append(out, strconv.FormatInt(stack[n-1], 10))
				stack = stack[:n-1]
			}
		case "peek":
			if n == 0 {
				out = append(out, "empty")
			} else {
				out = append(out, strconv.FormatInt(stack[n-1], 10))
			}
		case "size":
			out = append(out, strconv.Itoa(n))
		case "dup":
			if n == 0 {
				out = append(out, "empty")
			} else {
				stack = append(stack, stack[n-1])
			}
		case "swap":
			if n < 2 {
				out = append(out, "too few")
			} else {
				stack[n-1], stack[n-2] = stack[n-2], stack[n-1]
			}
		case "dump":
			if n == 0 {
				out = append(out, "(empty)")
				break
			}
			items := make([]string, n)
			for i, v := range stack {
				items[i] = strconv.FormatInt(v, 10)
			}
			out = append(out, strings.Join(items, " "))
		}
	}
	return strings.Join(out, "\n")
}
