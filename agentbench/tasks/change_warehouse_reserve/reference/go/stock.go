// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Commands that change what sits in the bins. Each returns the error line to
// print, or "" when it worked.
package main

import "fmt"

func (w *Warehouse) AddItem(sku string, weight int, kind string) string {
	if _, ok := w.Items[sku]; ok {
		return fmt.Sprintf("error: item %s already exists", sku)
	}
	w.Items[sku] = Item{Weight: weight, Kind: kind}
	return ""
}

func (w *Warehouse) AddBin(id, zone, kind string, cap int) string {
	if _, ok := w.Bins[id]; ok {
		return fmt.Sprintf("error: bin %s already exists", id)
	}
	w.Bins[id] = NewBin(id, zone, kind, cap)
	return ""
}

// checkFits is the error for putting qty more units of sku into bin, if any.
func (w *Warehouse) checkFits(sku string, qty int, bin string) string {
	item, b := w.Items[sku], w.Bins[bin]
	if item.Kind != b.Kind {
		return fmt.Sprintf("error: %s is %s, bin %s is %s", sku, item.Kind, bin, b.Kind)
	}
	room := b.Cap - w.Load(bin)
	if item.Weight*qty > room {
		return fmt.Sprintf("error: bin %s has room for %d more %s", bin, room/item.Weight, sku)
	}
	return ""
}

func (w *Warehouse) Receive(sku string, qty int, bin string, out *[]string) string {
	if _, ok := w.Items[sku]; !ok {
		return "error: no item " + sku
	}
	if _, ok := w.Bins[bin]; !ok {
		return "error: no bin " + bin
	}
	if err := w.checkFits(sku, qty, bin); err != "" {
		return err
	}
	w.Bins[bin].AddUnits(sku, qty)
	w.Record(sku, fmt.Sprintf("received %d into %s", qty, bin))
	w.RetryWaiting(out)
	return ""
}

// MoveUnits moves units no order has claimed; reserved units stay where their
// order expects to pick them.
func (w *Warehouse) MoveUnits(sku string, qty int, from, to string) string {
	if _, ok := w.Items[sku]; !ok {
		return "error: no item " + sku
	}
	if _, ok := w.Bins[from]; !ok {
		return "error: no bin " + from
	}
	if _, ok := w.Bins[to]; !ok {
		return "error: no bin " + to
	}
	if from == to {
		return "error: move needs two different bins"
	}
	if free := w.Bins[from].Available(sku); free < qty {
		return fmt.Sprintf("error: bin %s holds only %d %s", from, free, sku)
	}
	if err := w.checkFits(sku, qty, to); err != "" {
		return err
	}
	w.Bins[from].AddUnits(sku, -qty)
	w.Bins[to].AddUnits(sku, qty)
	w.Record(sku, fmt.Sprintf("moved %d from %s to %s", qty, from, to))
	return ""
}

// Count sets a bin's units of sku to what a stock count found.
func (w *Warehouse) Count(bin, sku string, qty int, out *[]string) string {
	b, ok := w.Bins[bin]
	if !ok {
		return "error: no bin " + bin
	}
	item, ok := w.Items[sku]
	if !ok {
		return "error: no item " + sku
	}
	old := b.Held(sku)
	if qty > 0 && item.Kind != b.Kind {
		return fmt.Sprintf("error: %s is %s, bin %s is %s", sku, item.Kind, bin, b.Kind)
	}
	if w.Load(bin)+(qty-old)*item.Weight > b.Cap {
		return fmt.Sprintf("error: bin %s can't hold %d %s", bin, qty, sku)
	}
	if promised := b.Promised(sku); qty < promised {
		return fmt.Sprintf("error: bin %s has %d %s reserved", bin, promised, sku)
	}
	if qty == old {
		*out = append(*out, fmt.Sprintf("count ok %s %s", bin, sku))
		return ""
	}
	b.AddUnits(sku, qty-old)
	*out = append(*out, fmt.Sprintf("adjusted %s %s %d -> %d", bin, sku, old, qty))
	w.Record(sku, fmt.Sprintf("counted %d in %s (was %d)", qty, bin, old))
	w.RetryWaiting(out)
	return ""
}
