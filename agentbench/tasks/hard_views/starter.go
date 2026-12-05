// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"strconv"
	"strings"
)

// A one-line text editor with one cursor, driven by commands.

type Editor struct {
	text   string
	cursor int
}

func (e *Editor) typeText(s string) {
	at := e.cursor
	e.text = e.text[:at] + s + e.text[at:]
	e.cursor = at + len(s)
}

func (e *Editor) back(n int) {
	if n > e.cursor {
		n = e.cursor
	}
	a := e.cursor - n
	e.text = e.text[:a] + e.text[e.cursor:]
	e.cursor = a
}

func (e *Editor) left(n int) {
	e.cursor = max(0, e.cursor-n)
}

func (e *Editor) right(n int) {
	e.cursor = min(len(e.text), e.cursor+n)
}

func (e *Editor) show() string {
	return e.text[:e.cursor] + "|" + e.text[e.cursor:]
}

func solve(input string) string {
	editor := &Editor{}
	var out []string
	for _, line := range strings.Split(input, "\n") {
		command, rest, _ := strings.Cut(line, " ")
		n, _ := strconv.Atoi(rest)
		switch command {
		case "type":
			editor.typeText(rest)
		case "back":
			editor.back(n)
		case "left":
			editor.left(n)
		case "right":
			editor.right(n)
		case "home":
			editor.cursor = 0
		case "end":
			editor.cursor = len(editor.text)
		case "show":
			out = append(out, editor.show())
		}
	}
	return strings.Join(out, "\n")
}
