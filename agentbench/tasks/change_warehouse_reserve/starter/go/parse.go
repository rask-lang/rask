// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Turns an input line into a command. Only the shape of a line is checked
// here; whether its items, bins and orders exist is the warehouse's business.
package main

import (
	"strconv"
	"strings"
)

type CommandKind int

const (
	CmdNewItem CommandKind = iota
	CmdNewBin
	CmdReceive
	CmdMove
	CmdCount
	CmdPlace
	CmdShip
	CmdCancel
	CmdStock
	CmdBins
	CmdOrders
	CmdLow
	CmdHistory
	CmdZones
	CmdBadArguments
	CmdUnknown
)

// Command is a parsed line. Which fields mean something depends on Kind.
type Command struct {
	Kind     CommandKind
	Name     string // the command word, for errors
	SKU      string
	ID       string // an item, bin or order id
	Zone     string // for CmdNewBin, and for CmdBins when HasZone
	HasZone  bool
	ItemKind string
	From     string
	To       string
	Qty      int // a quantity, weight, capacity or threshold
	Lines    []Line
}

// number reads a whole number written with digits only. Zero counts only if
// zeroOK.
func number(text string, zeroOK bool) (int, bool) {
	if text == "" {
		return 0, false
	}
	for _, c := range text {
		if c < '0' || c > '9' {
			return 0, false
		}
	}
	v, err := strconv.Atoi(text)
	if err != nil || (v == 0 && !zeroOK) {
		return 0, false
	}
	return v, true
}

func isKind(text string) bool { return text == "dry" || text == "cold" }

// orderLines reads the sku:qty pairs after `order <id>`.
func orderLines(pairs []string) ([]Line, bool) {
	var lines []Line
	for _, pair := range pairs {
		parts := strings.Split(pair, ":")
		if len(parts) != 2 || parts[0] == "" {
			return nil, false
		}
		qty, ok := number(parts[1], false)
		if !ok {
			return nil, false
		}
		lines = append(lines, Line{SKU: parts[0], Qty: qty})
	}
	return lines, true
}

// Parse returns false for a blank line.
func Parse(line string) (Command, bool) {
	words := strings.Fields(line)
	if len(words) == 0 {
		return Command{}, false
	}
	name, args := words[0], words[1:]
	bad := Command{Kind: CmdBadArguments, Name: name}
	switch name {
	case "item":
		if len(args) != 3 || !isKind(args[2]) {
			return bad, true
		}
		weight, ok := number(args[1], false)
		if !ok {
			return bad, true
		}
		return Command{Kind: CmdNewItem, Name: name, SKU: args[0], Qty: weight, ItemKind: args[2]}, true
	case "bin":
		if len(args) != 4 || !isKind(args[2]) {
			return bad, true
		}
		cap, ok := number(args[3], false)
		if !ok {
			return bad, true
		}
		return Command{Kind: CmdNewBin, Name: name, ID: args[0], Zone: args[1], ItemKind: args[2], Qty: cap}, true
	case "receive":
		if len(args) != 3 {
			return bad, true
		}
		qty, ok := number(args[1], false)
		if !ok {
			return bad, true
		}
		return Command{Kind: CmdReceive, Name: name, SKU: args[0], Qty: qty, ID: args[2]}, true
	case "move":
		if len(args) != 4 {
			return bad, true
		}
		qty, ok := number(args[1], false)
		if !ok {
			return bad, true
		}
		return Command{Kind: CmdMove, Name: name, SKU: args[0], Qty: qty, From: args[2], To: args[3]}, true
	case "count":
		if len(args) != 3 {
			return bad, true
		}
		qty, ok := number(args[2], true)
		if !ok {
			return bad, true
		}
		return Command{Kind: CmdCount, Name: name, ID: args[0], SKU: args[1], Qty: qty}, true
	case "order":
		if len(args) < 2 {
			return bad, true
		}
		lines, ok := orderLines(args[1:])
		if !ok {
			return bad, true
		}
		return Command{Kind: CmdPlace, Name: name, ID: args[0], Lines: lines}, true
	case "ship", "cancel", "stock", "history":
		if len(args) != 1 {
			return bad, true
		}
		kinds := map[string]CommandKind{"ship": CmdShip, "cancel": CmdCancel, "stock": CmdStock, "history": CmdHistory}
		return Command{Kind: kinds[name], Name: name, ID: args[0], SKU: args[0]}, true
	case "bins":
		if len(args) > 1 {
			return bad, true
		}
		if len(args) == 0 {
			return Command{Kind: CmdBins, Name: name}, true
		}
		return Command{Kind: CmdBins, Name: name, Zone: args[0], HasZone: true}, true
	case "orders", "zones":
		if len(args) != 0 {
			return bad, true
		}
		if name == "orders" {
			return Command{Kind: CmdOrders, Name: name}, true
		}
		return Command{Kind: CmdZones, Name: name}, true
	case "low":
		if len(args) != 1 {
			return bad, true
		}
		threshold, ok := number(args[0], false)
		if !ok {
			return bad, true
		}
		return Command{Kind: CmdLow, Name: name, Qty: threshold}, true
	}
	return Command{Kind: CmdUnknown, Name: name}, true
}
