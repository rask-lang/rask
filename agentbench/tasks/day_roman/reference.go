// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

var numerals = []struct {
	value  int
	symbol string
}{
	{1000, "M"}, {900, "CM"}, {500, "D"}, {400, "CD"}, {100, "C"}, {90, "XC"},
	{50, "L"}, {40, "XL"}, {10, "X"}, {9, "IX"}, {5, "V"}, {4, "IV"}, {1, "I"},
}

func toRoman(n int) string {
	var sb strings.Builder
	for _, nu := range numerals {
		for n >= nu.value {
			sb.WriteString(nu.symbol)
			n -= nu.value
		}
	}
	return sb.String()
}

// fromRoman reads the numeral greedily; the caller checks that it was canonical.
func fromRoman(s string) (int, bool) {
	total := 0
	for s != "" {
		matched := false
		for _, nu := range numerals {
			if strings.HasPrefix(s, nu.symbol) {
				total += nu.value
				s = s[len(nu.symbol):]
				matched = true
				break
			}
		}
		if !matched {
			return 0, false
		}
	}
	return total, true
}

func isDigits(s string) bool {
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return false
		}
	}
	return true
}

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		result := "error"
		if isDigits(line) {
			// A number too long to parse is out of range anyway.
			if n, err := strconv.Atoi(line); err == nil && n >= 1 && n <= 3999 {
				result = toRoman(n)
			}
		} else if n, ok := fromRoman(line); ok && n >= 1 && n <= 3999 && toRoman(n) == line {
			result = strconv.Itoa(n)
		}
		out = append(out, result)
	}
	return strings.Join(out, "\n")
}
