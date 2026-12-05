// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

const stepLimit = 100000

func isInteger(s string) bool {
	digits := strings.TrimPrefix(s, "-")
	if digits == "" {
		return false
	}
	for i := 0; i < len(digits); i++ {
		if digits[i] < '0' || digits[i] > '9' {
			return false
		}
	}
	return true
}

func solve(input string) string {
	var program [][]string
	for _, line := range strings.Split(input, "\n") {
		program = append(program, strings.Fields(line))
	}

	regs := map[string]int64{}
	value := func(x string) int64 {
		if isInteger(x) {
			n, _ := strconv.ParseInt(x, 10, 64)
			return n
		}
		return regs[x]
	}

	var out []string
	pc, steps := 0, 0
	for pc >= 0 && pc < len(program) {
		steps++
		if steps > stepLimit {
			out = append(out, "error: step limit")
			break
		}
		ins := program[pc]
		if len(ins) == 0 || strings.HasPrefix(ins[0], ";") {
			pc++
			continue
		}
		switch ins[0] {
		case "set":
			regs[ins[1]] = value(ins[2])
		case "add":
			regs[ins[1]] += value(ins[2])
		case "sub":
			regs[ins[1]] -= value(ins[2])
		case "mul":
			regs[ins[1]] *= value(ins[2])
		case "div":
			d := value(ins[2])
			if d == 0 {
				out = append(out, fmt.Sprintf("error: division by zero at line %d", pc+1))
				return strings.Join(out, "\n")
			}
			regs[ins[1]] /= d
		case "jnz":
			if value(ins[1]) != 0 {
				pc += int(value(ins[2]))
				continue
			}
		case "print":
			out = append(out, strconv.FormatInt(value(ins[1]), 10))
		default:
			out = append(out, fmt.Sprintf("error: unknown instruction at line %d", pc+1))
			return strings.Join(out, "\n")
		}
		pc++
	}
	return strings.Join(out, "\n")
}
