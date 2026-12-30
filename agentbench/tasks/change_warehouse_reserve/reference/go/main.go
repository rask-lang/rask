// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Runs a warehouse script: one command per line, output lines in order.
package main

import "strings"

func run(w *Warehouse, c Command, out *[]string) string {
	switch c.Kind {
	case CmdNewItem:
		return w.AddItem(c.SKU, c.Qty, c.ItemKind)
	case CmdNewBin:
		return w.AddBin(c.ID, c.Zone, c.ItemKind, c.Qty)
	case CmdReceive:
		return w.Receive(c.SKU, c.Qty, c.ID, out)
	case CmdMove:
		return w.MoveUnits(c.SKU, c.Qty, c.From, c.To)
	case CmdCount:
		return w.Count(c.ID, c.SKU, c.Qty, out)
	case CmdPlace:
		return w.Place(c.ID, c.Lines, out)
	case CmdShip:
		return w.Ship(c.ID, out)
	case CmdCancel:
		return w.Cancel(c.ID, out)
	case CmdStock:
		return w.Stock(c.SKU, out)
	case CmdBins:
		w.ListBins(c.Zone, c.HasZone, out)
	case CmdOrders:
		w.ListOrders(out)
	case CmdLow:
		w.Low(c.Qty, out)
	case CmdHistory:
		return w.ShowHistory(c.SKU, out)
	case CmdZones:
		w.Zones(out)
	case CmdBadArguments:
		return "error: bad arguments to " + c.Name
	case CmdUnknown:
		return "error: unknown command " + c.Name
	}
	return ""
}

func solve(input string) string {
	w := NewWarehouse()
	var out []string
	for _, line := range strings.Split(input, "\n") {
		c, ok := Parse(line)
		if !ok {
			continue
		}
		if err := run(w, c, &out); err != "" {
			out = append(out, err)
		}
	}
	return strings.Join(out, "\n")
}
