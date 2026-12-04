// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

var weekdays = []string{"Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"}

func isLeap(year int) bool {
	return (year%4 == 0 && year%100 != 0) || year%400 == 0
}

func daysInMonth(year, month int) int {
	switch month {
	case 2:
		if isLeap(year) {
			return 29
		}
		return 28
	case 4, 6, 9, 11:
		return 30
	}
	return 31
}

func allDigits(s string) bool {
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return false
		}
	}
	return s != ""
}

// parseDate returns the number of days from 0001-01-01 (a Monday) to the date.
func parseDate(s string) (int, bool) {
	parts := strings.Split(s, "-")
	if len(parts) != 3 || len(parts[0]) != 4 || len(parts[1]) != 2 || len(parts[2]) != 2 {
		return 0, false
	}
	for _, p := range parts {
		if !allDigits(p) {
			return 0, false
		}
	}
	year, _ := strconv.Atoi(parts[0])
	month, _ := strconv.Atoi(parts[1])
	day, _ := strconv.Atoi(parts[2])
	if year < 1 || month < 1 || month > 12 || day < 1 || day > daysInMonth(year, month) {
		return 0, false
	}

	y := year - 1
	days := 365*y + y/4 - y/100 + y/400
	for m := 1; m < month; m++ {
		days += daysInMonth(year, m)
	}
	return days + day - 1, true
}

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		p := strings.Fields(line)
		if len(p) == 0 {
			continue
		}
		first, ok := parseDate(p[1])
		if !ok {
			out = append(out, "invalid date: "+p[1])
			continue
		}
		if p[0] == "weekday" {
			out = append(out, weekdays[first%7])
			continue
		}
		second, ok := parseDate(p[2])
		if !ok {
			out = append(out, "invalid date: "+p[2])
			continue
		}
		out = append(out, strconv.Itoa(second-first))
	}
	return strings.Join(out, "\n")
}
