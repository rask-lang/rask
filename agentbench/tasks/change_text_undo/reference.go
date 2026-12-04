// SPDX-License-Identifier: (MIT OR Apache-2.0)
package main

import (
	"fmt"
	"strconv"
	"strings"
)

// Edit is one change to the buffer, with what it needs to be reversed.
type Edit struct {
	insert bool // false: a delete
	pos    int
	text   string // inserted text, or the text a delete removed
}

// Buffer is a text buffer driven by command lines. History is two stacks of edits.
type Buffer struct {
	text string
	undo []Edit
	redo []Edit
}

func (b *Buffer) put(pos int, text string) {
	b.text = b.text[:pos] + text + b.text[pos:]
}

func (b *Buffer) cut(pos, n int) {
	b.text = b.text[:pos] + b.text[pos+n:]
}

func (b *Buffer) apply(e Edit, forward bool) {
	if e.insert == forward {
		b.put(e.pos, e.text)
	} else {
		b.cut(e.pos, len(e.text))
	}
}

func (b *Buffer) Insert(pos int, text string) bool {
	if pos > len(b.text) {
		return false
	}
	b.put(pos, text)
	b.undo = append(b.undo, Edit{true, pos, text})
	b.redo = nil
	return true
}

func (b *Buffer) Delete(pos, n int) bool {
	if pos+n > len(b.text) {
		return false
	}
	removed := b.text[pos : pos+n]
	b.cut(pos, n)
	b.undo = append(b.undo, Edit{false, pos, removed})
	b.redo = nil
	return true
}

func (b *Buffer) Undo() bool {
	if len(b.undo) == 0 {
		return false
	}
	e := b.undo[len(b.undo)-1]
	b.undo = b.undo[:len(b.undo)-1]
	b.apply(e, false)
	b.redo = append(b.redo, e)
	return true
}

func (b *Buffer) Redo() bool {
	if len(b.redo) == 0 {
		return false
	}
	e := b.redo[len(b.redo)-1]
	b.redo = b.redo[:len(b.redo)-1]
	b.apply(e, true)
	b.undo = append(b.undo, e)
	return true
}

// cut splits off the first word; the rest keeps its spaces.
func cutWord(line string) (string, string) {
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
		cmd, rest := cutWord(line)
		switch cmd {
		case "insert":
			posText, text := cutWord(rest)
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
		case "undo":
			if !buf.Undo() {
				out = append(out, "nothing to undo")
			}
		case "redo":
			if !buf.Redo() {
				out = append(out, "nothing to redo")
			}
		case "show":
			out = append(out, "|"+buf.text+"|")
		case "len":
			out = append(out, strconv.Itoa(len(buf.text)))
		}
	}
	return strings.Join(out, "\n")
}
