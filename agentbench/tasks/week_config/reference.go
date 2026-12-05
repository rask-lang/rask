// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strings"
)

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

// normalizeInteger drops leading zeros from a valid integer, and the sign of zero.
func normalizeInteger(s string) string {
	sign := ""
	if strings.HasPrefix(s, "-") {
		sign = "-"
		s = s[1:]
	}
	s = strings.TrimLeft(s, "0")
	if s == "" {
		return "0"
	}
	return sign + s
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

	cfg := map[string]string{}
	for _, line := range lines[:sep] {
		s := strings.TrimSpace(line)
		if strings.HasPrefix(s, "#") {
			continue
		}
		if k, v, ok := strings.Cut(s, "="); ok {
			cfg[strings.TrimSpace(k)] = strings.TrimSpace(v)
		}
	}

	var out []string
	for _, line := range lines[sep+1:] {
		q := strings.TrimSpace(line)
		if q == "" {
			continue
		}
		kind, key, _ := strings.Cut(q, " ")
		value, ok := cfg[key]
		switch {
		case !ok:
			out = append(out, "missing key: "+key)
		case kind == "text":
			out = append(out, value)
		case isInteger(value):
			out = append(out, normalizeInteger(value))
		default:
			out = append(out, "not a number for "+key+": "+value)
		}
	}
	return strings.Join(out, "\n")
}
