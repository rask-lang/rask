// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strings"
)

// A number is a sign and a magnitude. The magnitude holds decimal digits,
// least significant first, with no leading zeros; zero is the empty slice and
// is never negative.
type number struct {
	negative  bool
	magnitude []byte
}

func parse(s string) number {
	negative := strings.HasPrefix(s, "-")
	s = strings.TrimLeft(strings.TrimPrefix(s, "-"), "0")
	mag := make([]byte, len(s))
	for i := 0; i < len(s); i++ {
		mag[len(s)-1-i] = s[i] - '0'
	}
	return number{negative && len(mag) > 0, mag}
}

func (n number) String() string {
	if len(n.magnitude) == 0 {
		return "0"
	}
	var sb strings.Builder
	if n.negative {
		sb.WriteByte('-')
	}
	for i := len(n.magnitude) - 1; i >= 0; i-- {
		sb.WriteByte('0' + n.magnitude[i])
	}
	return sb.String()
}

func trim(m []byte) []byte {
	for len(m) > 0 && m[len(m)-1] == 0 {
		m = m[:len(m)-1]
	}
	return m
}

func compareMagnitudes(a, b []byte) int {
	if len(a) != len(b) {
		if len(a) < len(b) {
			return -1
		}
		return 1
	}
	for i := len(a) - 1; i >= 0; i-- {
		if a[i] != b[i] {
			if a[i] < b[i] {
				return -1
			}
			return 1
		}
	}
	return 0
}

func addMagnitudes(a, b []byte) []byte {
	var sum []byte
	carry := byte(0)
	for i := 0; i < len(a) || i < len(b) || carry > 0; i++ {
		d := carry
		if i < len(a) {
			d += a[i]
		}
		if i < len(b) {
			d += b[i]
		}
		sum = append(sum, d%10)
		carry = d / 10
	}
	return sum
}

// subMagnitudes returns a - b, where a >= b.
func subMagnitudes(a, b []byte) []byte {
	diff := make([]byte, len(a))
	borrow := 0
	for i := range a {
		d := int(a[i]) - borrow
		if i < len(b) {
			d -= int(b[i])
		}
		borrow = 0
		if d < 0 {
			d += 10
			borrow = 1
		}
		diff[i] = byte(d)
	}
	return trim(diff)
}

func mulMagnitudes(a, b []byte) []byte {
	if len(a) == 0 || len(b) == 0 {
		return nil
	}
	cells := make([]int, len(a)+len(b))
	for i, x := range a {
		for j, y := range b {
			cells[i+j] += int(x) * int(y)
		}
	}
	prod := make([]byte, len(cells))
	carry := 0
	for i, c := range cells {
		c += carry
		prod[i] = byte(c % 10)
		carry = c / 10
	}
	return trim(prod)
}

func negate(n number) number {
	return number{!n.negative && len(n.magnitude) > 0, n.magnitude}
}

func add(a, b number) number {
	if a.negative == b.negative {
		return number{a.negative, addMagnitudes(a.magnitude, b.magnitude)}
	}
	switch compareMagnitudes(a.magnitude, b.magnitude) {
	case 0:
		return number{}
	case 1:
		return number{a.negative, subMagnitudes(a.magnitude, b.magnitude)}
	default:
		return number{b.negative, subMagnitudes(b.magnitude, a.magnitude)}
	}
}

func mul(a, b number) number {
	prod := mulMagnitudes(a.magnitude, b.magnitude)
	return number{a.negative != b.negative && len(prod) > 0, prod}
}

func solve(input string) string {
	var out []string
	for _, line := range strings.Split(input, "\n") {
		f := strings.Fields(line)
		if len(f) != 3 {
			continue
		}
		a, b := parse(f[0]), parse(f[2])
		var result number
		switch f[1] {
		case "+":
			result = add(a, b)
		case "-":
			result = add(a, negate(b))
		default:
			result = mul(a, b)
		}
		out = append(out, result.String())
	}
	return strings.Join(out, "\n")
}
