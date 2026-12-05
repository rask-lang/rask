// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

// Buffer is a text buffer driven by command lines: insert, delete, show, len.
type Buffer struct {
	text string
}

func (b *Buffer) Insert(pos int, text string) bool {
	if pos > len(b.text) {
		return false
	}
	b.text = b.text[:pos] + text + b.text[pos:]
	return true
}

func (b *Buffer) Delete(pos, n int) bool {
	if pos+n > len(b.text) {
		return false
	}
	b.text = b.text[:pos] + b.text[pos+n:]
	return true
}

// cut splits off the first word; the rest keeps its spaces.
func cut(line string) (string, string) {
	word, rest, _ := strings.Cut(line, " ")
	return word, rest
}

func solve(input string) string {
	buf := &Buffer{}
	var out []string
	for _, line := range strings.Split(input, "\n") {
		if strings.TrimSpace(line) == "" {
			continue
		}
		cmd, rest := cut(line)
		switch cmd {
		case "insert":
			posText, text := cut(rest)
			pos, _ := strconv.Atoi(posText)
			if !buf.Insert(pos, text) {
				out = append(out, fmt.Sprintf("error: position %d out of range", pos))
			}
		case "delete":
			args := strings.Fields(rest)
			pos, _ := strconv.Atoi(args[0])
			n, _ := strconv.Atoi(args[1])
			if !buf.Delete(pos, n) {
				out = append(out, fmt.Sprintf("error: range %d+%d out of range", pos, n))
			}
		case "show":
			out = append(out, "|"+buf.text+"|")
		case "len":
			out = append(out, strconv.Itoa(len(buf.text)))
		}
	}
	return strings.Join(out, "\n")
}
