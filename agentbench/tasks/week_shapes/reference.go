// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

const pi = 3.14159

func area(kind string, nums []float64) float64 {
	switch kind {
	case "circle":
		return pi * nums[0] * nums[0]
	case "rectangle":
		return nums[0] * nums[1]
	default: // triangle
		return 0.5 * nums[0] * nums[1]
	}
}

func solve(input string) string {
	var out []string
	var kinds []string
	var areas []float64
	for _, line := range strings.Split(input, "\n") {
		parts := strings.Fields(line)
		if len(parts) == 0 {
			continue
		}
		var nums []float64
		for _, p := range parts[1:] {
			v, _ := strconv.ParseFloat(p, 64)
			nums = append(nums, v)
		}
		kinds = append(kinds, parts[0])
		areas = append(areas, area(parts[0], nums))
	}

	total, largest := 0.0, -1
	for i, a := range areas {
		out = append(out, fmt.Sprintf("%s %.2f", kinds[i], a))
		total += a
		if largest < 0 || a > areas[largest] {
			largest = i
		}
	}
	out = append(out, fmt.Sprintf("total %.2f", total))
	if largest < 0 {
		out = append(out, "largest none")
	} else {
		out = append(out, "largest "+kinds[largest])
	}
	return strings.Join(out, "\n")
}
