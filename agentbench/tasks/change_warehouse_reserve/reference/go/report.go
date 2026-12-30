// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Commands that only read the warehouse and print about it.
package main

import (
	"fmt"
	"sort"
	"strings"
)

func (w *Warehouse) Stock(sku string, out *[]string) string {
	if _, ok := w.Items[sku]; !ok {
		return "error: no item " + sku
	}
	total, promised := 0, 0
	var places []string
	for _, id := range w.PickOrder() {
		held := w.Bins[id].Held(sku)
		promised += w.Bins[id].Promised(sku)
		if held > 0 {
			total += held
			places = append(places, fmt.Sprintf("%s:%d", id, held))
		}
	}
	text := "-"
	if len(places) > 0 {
		text = strings.Join(places, ",")
	}
	*out = append(*out, fmt.Sprintf("%s total=%d reserved=%d bins=%s", sku, total, promised, text))
	return ""
}

func (w *Warehouse) ListBins(zone string, hasZone bool, out *[]string) {
	shown := 0
	for _, id := range w.PickOrder() {
		b := w.Bins[id]
		if hasZone && b.Zone != zone {
			continue
		}
		*out = append(*out, fmt.Sprintf("%s zone=%s %s load=%d/%d skus=%d",
			id, b.Zone, b.Kind, w.Load(id), b.Cap, len(b.Units)))
		shown++
	}
	if shown == 0 {
		*out = append(*out, "no bins")
	}
}

func (w *Warehouse) ListOrders(out *[]string) {
	if len(w.Orders) == 0 {
		*out = append(*out, "no orders")
		return
	}
	for _, o := range w.Orders {
		parts := make([]string, len(o.Lines))
		for i, line := range o.Lines {
			parts[i] = fmt.Sprintf("%s:%d", line.SKU, line.Qty)
		}
		text := fmt.Sprintf("%s %s %s", o.ID, o.Status, strings.Join(parts, ","))
		if o.Status == Waiting {
			if plan := w.Plan(o.Lines); plan.Ready {
				text += " (ready)"
			} else {
				text += fmt.Sprintf(" (short %d %s)", plan.ShortQty, plan.ShortSKU)
			}
		}
		*out = append(*out, text)
	}
}

// Low lists items with fewer unclaimed units than threshold, by name.
func (w *Warehouse) Low(threshold int, out *[]string) {
	names := make([]string, 0, len(w.Items))
	for sku := range w.Items {
		names = append(names, sku)
	}
	sort.Strings(names)
	found := false
	for _, sku := range names {
		total := 0
		for _, b := range w.Bins {
			total += b.Available(sku)
		}
		if total < threshold {
			*out = append(*out, fmt.Sprintf("low %s %d", sku, total))
			found = true
		}
	}
	if !found {
		*out = append(*out, "low none")
	}
}

func (w *Warehouse) ShowHistory(sku string, out *[]string) string {
	if _, ok := w.Items[sku]; !ok {
		return "error: no item " + sku
	}
	var rows []string
	for _, e := range w.History {
		if e.SKU == sku {
			rows = append(rows, "  "+e.Text)
		}
	}
	if len(rows) == 0 {
		*out = append(*out, fmt.Sprintf("history %s empty", sku))
		return ""
	}
	*out = append(*out, "history "+sku)
	*out = append(*out, rows...)
	return ""
}

func (w *Warehouse) Zones(out *[]string) {
	seen := map[string]bool{}
	var names []string
	for _, b := range w.Bins {
		if !seen[b.Zone] {
			seen[b.Zone] = true
			names = append(names, b.Zone)
		}
	}
	sort.Strings(names)
	if len(names) == 0 {
		*out = append(*out, "no zones")
	}
	for _, zone := range names {
		count, load, cap := 0, 0, 0
		for id, b := range w.Bins {
			if b.Zone == zone {
				count++
				load += w.Load(id)
				cap += b.Cap
			}
		}
		*out = append(*out, fmt.Sprintf("zone %s bins=%d load=%d/%d fill=%d%%", zone, count, load, cap, load*100/cap))
	}
}
