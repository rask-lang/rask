// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		n, _ := strconv.ParseInt(line, 10, 64)
		negative := n < 0
		magnitude := uint64(n)
		if negative {
			magnitude = -magnitude
		}
		digits := strconv.FormatUint(magnitude, 10)

		sum := 0
		reversed := make([]byte, len(digits))
		for i := 0; i < len(digits); i++ {
			sum += int(digits[i] - '0')
			reversed[len(digits)-1-i] = digits[i]
		}
		// Parsing and printing drops the leading zeros the reversal can create.
		rev, _ := strconv.ParseUint(string(reversed), 10, 64)
		revText := strconv.FormatUint(rev, 10)
		if negative {
			revText = "-" + revText
		}

		palindrome := "no"
		if !negative && string(reversed) == digits {
			palindrome = "yes"
		}
		out = append(out, fmt.Sprintf("%d %s %s", sum, revText, palindrome))
	}
	return strings.Join(out, "\n")
}
