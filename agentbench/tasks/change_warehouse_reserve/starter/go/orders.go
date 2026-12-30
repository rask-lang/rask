// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Orders: placing, shipping and cancelling them.
package main

import "fmt"

// Plan is how an order would be picked from the bins as they are now: the
// picks, or the first line that can't be filled and how many units it is
// short.
type Plan struct {
	Ready    bool
	Picks    []Pick
	ShortQty int
	ShortSKU string
}

// mergeLines merges lines that name the same item, keeping the first one's
// place.
func mergeLines(lines []Line) []Line {
	var merged []Line
	for _, line := range lines {
		found := false
		for i := range merged {
			if merged[i].SKU == line.SKU {
				merged[i].Qty += line.Qty
				found = true
				break
			}
		}
		if !found {
			merged = append(merged, line)
		}
	}
	return merged
}

// Plan takes each line from the bins in pick order, as much as each can give.
func (w *Warehouse) Plan(lines []Line) Plan {
	order := w.PickOrder()
	var picks []Pick
	for _, line := range lines {
		need := line.Qty
		for _, id := range order {
			if need == 0 {
				break
			}
			amount := w.Bins[id].Held(line.SKU)
			if amount > need {
				amount = need
			}
			if amount > 0 {
				picks = append(picks, Pick{Bin: id, SKU: line.SKU, Qty: amount})
				need -= amount
			}
		}
		if need > 0 {
			return Plan{ShortQty: need, ShortSKU: line.SKU}
		}
	}
	return Plan{Ready: true, Picks: picks}
}

func (w *Warehouse) Place(id string, lines []Line) string {
	if w.FindOrder(id) != nil {
		return fmt.Sprintf("error: order %s already exists", id)
	}
	for _, line := range lines {
		if _, ok := w.Items[line.SKU]; !ok {
			return "error: no item " + line.SKU
		}
	}
	w.Orders = append(w.Orders, &Order{ID: id, Lines: mergeLines(lines), Status: Open})
	return ""
}

// Ship picks an open order from the bins in pick order.
func (w *Warehouse) Ship(id string, out *[]string) string {
	o := w.FindOrder(id)
	if o == nil {
		return "error: no order " + id
	}
	if o.Status != Open {
		return fmt.Sprintf("error: order %s is %s", id, o.Status)
	}
	plan := w.Plan(o.Lines)
	if !plan.Ready {
		return fmt.Sprintf("error: order %s short %d %s", id, plan.ShortQty, plan.ShortSKU)
	}
	*out = append(*out, "shipped "+id)
	for _, p := range plan.Picks {
		w.Bins[p.Bin].AddUnits(p.SKU, -p.Qty)
		*out = append(*out, fmt.Sprintf("  pick %s %s %d", p.Bin, p.SKU, p.Qty))
		w.Record(p.SKU, fmt.Sprintf("picked %d from %s for %s", p.Qty, p.Bin, id))
	}
	o.Status = Shipped
	return ""
}

func (w *Warehouse) Cancel(id string) string {
	o := w.FindOrder(id)
	if o == nil {
		return "error: no order " + id
	}
	if o.Status != Open {
		return fmt.Sprintf("error: order %s is %s", id, o.Status)
	}
	o.Status = Cancelled
	return ""
}
