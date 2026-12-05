// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"sort"
	"strings"
)

func asciiLower(s string) string {
	b := []byte(s)
	for i, c := range b {
		if c >= 'A' && c <= 'Z' {
			b[i] = c + 'a' - 'A'
		}
	}
	return string(b)
}

// words splits text into lowercased runs of ASCII letters and digits.
func words(text string) []string {
	return strings.FieldsFunc(asciiLower(text), func(r rune) bool {
		return !(r >= 'a' && r <= 'z' || r >= '0' && r <= '9')
	})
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

	// index maps a word to the set of documents containing it.
	index := map[string]map[string]bool{}
	for _, line := range lines[:sep] {
		if strings.TrimSpace(line) == "" {
			continue
		}
		id, text, _ := strings.Cut(line, ":")
		id = strings.TrimSpace(id)
		for _, w := range words(text) {
			if index[w] == nil {
				index[w] = map[string]bool{}
			}
			index[w][id] = true
		}
	}

	var out []string
	for _, q := range lines[sep+1:] {
		if strings.TrimSpace(q) == "" {
			continue
		}
		matches := map[string]bool{}
		for _, alt := range strings.Split(q, "|") {
			terms := strings.Fields(asciiLower(alt))
			if len(terms) == 0 {
				continue
			}
			for id := range index[terms[0]] {
				all := true
				for _, t := range terms[1:] {
					if !index[t][id] {
						all = false
						break
					}
				}
				if all {
					matches[id] = true
				}
			}
		}
		if len(matches) == 0 {
			out = append(out, "none")
			continue
		}
		ids := make([]string, 0, len(matches))
		for id := range matches {
			ids = append(ids, id)
		}
		sort.Strings(ids)
		out = append(out, strings.Join(ids, " "))
	}
	return strings.Join(out, "\n")
}
