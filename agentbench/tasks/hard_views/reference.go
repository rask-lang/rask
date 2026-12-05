// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// A one-line text editor with several views of the same text, each with its
// own cursor, and undo.

// One edit, enough to take it back: s went in at `at` (or came out of it),
// made through view, whose cursor was at before just before.
type Edit struct {
	insert bool
	at     int
	s      string
	view   string
	before int
}

type Editor struct {
	text    string
	views   map[string]int
	active  string
	history []Edit
}

func (e *Editor) cursor() int  { return e.views[e.active] }
func (e *Editor) moveTo(p int) { e.views[e.active] = p }

// k characters went in at `at`: cursors above it move up. skip is left alone.
func (e *Editor) shiftInsert(at, k int, skip string) {
	for name, p := range e.views {
		if name != skip && p > at {
			e.views[name] = p + k
		}
	}
}

// [a, b) came out: cursors inside it go to a, cursors above it move down.
func (e *Editor) shiftDelete(a, b int, skip string) {
	for name, p := range e.views {
		if name == skip {
			continue
		}
		if p > a && p <= b {
			e.views[name] = a
		} else if p > b {
			e.views[name] = p - (b - a)
		}
	}
}

func (e *Editor) typeText(s string) {
	at := e.cursor()
	e.history = append(e.history, Edit{true, at, s, e.active, at})
	e.text = e.text[:at] + s + e.text[at:]
	e.moveTo(at + len(s))
	e.shiftInsert(at, len(s), e.active)
}

func (e *Editor) back(n int) {
	b := e.cursor()
	n = min(n, b)
	if n == 0 {
		return
	}
	a := b - n
	e.history = append(e.history, Edit{false, a, e.text[a:b], e.active, b})
	e.text = e.text[:a] + e.text[b:]
	e.moveTo(a)
	e.shiftDelete(a, b, e.active)
}

func (e *Editor) undo() string {
	if len(e.history) == 0 {
		return "error: nothing to undo"
	}
	ed := e.history[len(e.history)-1]
	e.history = e.history[:len(e.history)-1]
	// A closed view has no cursor to restore, so every open one shifts.
	_, open := e.views[ed.view]
	skip := ""
	if open {
		skip = ed.view
	}
	if ed.insert {
		e.text = e.text[:ed.at] + e.text[ed.at+len(ed.s):]
		e.shiftDelete(ed.at, ed.at+len(ed.s), skip)
	} else {
		e.text = e.text[:ed.at] + ed.s + e.text[ed.at:]
		e.shiftInsert(ed.at, len(ed.s), skip)
	}
	if open {
		e.views[ed.view] = ed.before
	}
	return ""
}

func (e *Editor) list() []string {
	var names []string
	for name := range e.views {
		names = append(names, name)
	}
	sort.Strings(names)
	var out []string
	for _, name := range names {
		mark := ""
		if name == e.active {
			mark = " *"
		}
		out = append(out, fmt.Sprintf("%s %d%s", name, e.views[name], mark))
	}
	return out
}

func solve(input string) string {
	editor := &Editor{views: map[string]int{"main": 0}, active: "main"}
	var out []string
	for _, line := range strings.Split(input, "\n") {
		command, rest, _ := strings.Cut(line, " ")
		n, _ := strconv.Atoi(rest)
		errText := ""
		switch command {
		case "type":
			editor.typeText(rest)
		case "back":
			editor.back(n)
		case "left":
			editor.moveTo(max(0, editor.cursor()-n))
		case "right":
			editor.moveTo(min(len(editor.text), editor.cursor()+n))
		case "home":
			editor.moveTo(0)
		case "end":
			editor.moveTo(len(editor.text))
		case "show":
			c := editor.cursor()
			out = append(out, editor.text[:c]+"|"+editor.text[c:])
		case "open":
			if _, ok := editor.views[rest]; ok {
				errText = "error: view " + rest + " exists"
			} else {
				editor.views[rest] = 0
			}
		case "use":
			if _, ok := editor.views[rest]; !ok {
				errText = "error: no view " + rest
			} else {
				editor.active = rest
			}
		case "close":
			if _, ok := editor.views[rest]; !ok {
				errText = "error: no view " + rest
			} else if rest == editor.active {
				errText = "error: " + rest + " is active"
			} else {
				delete(editor.views, rest)
			}
		case "views":
			out = append(out, editor.list()...)
		case "undo":
			errText = editor.undo()
		}
		if errText != "" {
			out = append(out, errText)
		}
	}
	return strings.Join(out, "\n")
}
