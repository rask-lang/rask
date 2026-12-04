// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

type person struct {
	name string
	age  int
	city string
}

func names(people []person) string {
	n := make([]string, len(people))
	for i, p := range people {
		n[i] = p.name
	}
	return strings.Join(n, " ")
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

	var people []person
	for _, line := range lines[:sep] {
		if strings.TrimSpace(line) == "" {
			continue
		}
		f := strings.Split(line, ",")
		age, _ := strconv.Atoi(strings.TrimSpace(f[1]))
		people = append(people, person{strings.TrimSpace(f[0]), age, strings.TrimSpace(f[2])})
	}

	var out []string
	for _, q := range lines[sep+1:] {
		if strings.TrimSpace(q) == "" {
			continue
		}
		cmd, arg, _ := strings.Cut(q, " ")
		switch cmd {
		case "by_age":
			sorted := append([]person(nil), people...)
			sort.SliceStable(sorted, func(i, j int) bool { return sorted[i].age < sorted[j].age })
			out = append(out, names(sorted))
		case "city":
			var inCity []person
			for _, p := range people {
				if p.city == arg {
					inCity = append(inCity, p)
				}
			}
			out = append(out, names(inCity))
		case "average":
			if len(people) == 0 {
				out = append(out, "0.00")
				break
			}
			sum := 0
			for _, p := range people {
				sum += p.age
			}
			out = append(out, fmt.Sprintf("%.2f", float64(sum)/float64(len(people))))
		case "oldest":
			if len(people) == 0 {
				out = append(out, "none")
				break
			}
			oldest := people[0]
			for _, p := range people {
				if p.age > oldest.age {
					oldest = p
				}
			}
			out = append(out, oldest.name)
		}
	}
	return strings.Join(out, "\n")
}
