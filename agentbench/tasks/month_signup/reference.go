// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

var problems = []string{
	"missing field", "bad email", "bad age", "age out of range", "duplicate email",
}

func asciiLower(s string) string {
	b := []byte(s)
	for i, c := range b {
		if c >= 'A' && c <= 'Z' {
			b[i] = c + 'a' - 'A'
		}
	}
	return string(b)
}

func validEmail(email string) bool {
	parts := strings.Split(email, "@")
	if len(parts) != 2 || parts[0] == "" {
		return false
	}
	domain := parts[1]
	return strings.Contains(domain, ".") &&
		!strings.HasPrefix(domain, ".") && !strings.HasSuffix(domain, ".")
}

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

// validate returns the first problem with a record, or "" if it is fine.
func validate(fields []string, seen map[string]bool) string {
	if len(fields) != 3 || fields[0] == "" || fields[1] == "" || fields[2] == "" {
		return "missing field"
	}
	email, age := fields[1], fields[2]
	if !validEmail(email) {
		return "bad email"
	}
	if !isInteger(age) {
		return "bad age"
	}
	// A number too long to parse is out of range either way.
	if n, err := strconv.Atoi(age); err != nil || n < 13 || n > 120 {
		return "age out of range"
	}
	if seen[asciiLower(email)] {
		return "duplicate email"
	}
	return ""
}

func solve(input string) string {
	var out []string
	counts := map[string]int{}
	seen := map[string]bool{}
	for i, line := range strings.Split(input, "\n") {
		if strings.TrimSpace(line) == "" {
			continue
		}
		fields := strings.Split(line, ";")
		for j := range fields {
			fields[j] = strings.TrimSpace(fields[j])
		}
		if problem := validate(fields, seen); problem != "" {
			out = append(out, fmt.Sprintf("line %d: %s", i+1, problem))
			counts[problem]++
		} else {
			seen[asciiLower(fields[1])] = true
			out = append(out, fmt.Sprintf("line %d: ok %s", i+1, fields[0]))
		}
	}
	out = append(out, fmt.Sprintf("accepted %d", len(seen)))
	for _, p := range problems {
		if counts[p] > 0 {
			out = append(out, fmt.Sprintf("%s: %d", p, counts[p]))
		}
	}
	return strings.Join(out, "\n")
}
