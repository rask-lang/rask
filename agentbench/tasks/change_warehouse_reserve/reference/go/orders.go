// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Orders: placing, reserving, shipping and cancelling them.
package main

import "fmt"

// Plan is how an order would be picked from the units no other order has
// claimed: the picks, or the first line that can't be filled and how many
// units it is short.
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
			amount := w.Bins[id].Available(line.SKU)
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

func (w *Warehouse) Place(id string, lines []Line, out *[]string) string {
	if w.FindOrder(id) != nil {
		return fmt.Sprintf("error: order %s already exists", id)
	}
	for _, line := range lines {
		if _, ok := w.Items[line.SKU]; !ok {
			return "error: no item " + line.SKU
		}
	}
	o := &Order{ID: id, Lines: mergeLines(lines), Status: Waiting}
	w.Orders = append(w.Orders, o)
	w.tryReserve(o, out)
	return ""
}

// tryReserve claims stock for a waiting order if all of it is there.
func (w *Warehouse) tryReserve(o *Order, out *[]string) {
	plan := w.Plan(o.Lines)
	if !plan.Ready {
		return
	}
	for _, p := range plan.Picks {
		w.Bins[p.Bin].AddReserved(p.SKU, p.Qty)
	}
	o.Picks = plan.Picks
	o.Status = Reserved
	*out = append(*out, "reserved "+o.ID)
}

// RetryWaiting gives every waiting order, oldest first, another chance at the
// stock.
func (w *Warehouse) RetryWaiting(out *[]string) {
	for _, o := range w.Orders {
		if o.Status == Waiting {
			w.tryReserve(o, out)
		}
	}
}

func (w *Warehouse) Ship(id string, out *[]string) string {
	o := w.FindOrder(id)
	if o == nil {
		return "error: no order " + id
	}
	if o.Status != Reserved {
		return fmt.Sprintf("error: order %s is %s", id, o.Status)
	}
	*out = append(*out, "shipped "+id)
	for _, p := range o.Picks {
		w.Bins[p.Bin].AddUnits(p.SKU, -p.Qty)
		w.Bins[p.Bin].AddReserved(p.SKU, -p.Qty)
		*out = append(*out, fmt.Sprintf("  pick %s %s %d", p.Bin, p.SKU, p.Qty))
		w.Record(p.SKU, fmt.Sprintf("picked %d from %s for %s", p.Qty, p.Bin, id))
	}
	o.Picks = nil
	o.Status = Shipped
	return ""
}

func (w *Warehouse) Cancel(id string, out *[]string) string {
	o := w.FindOrder(id)
	if o == nil {
		return "error: no order " + id
	}
	if o.Status != Reserved && o.Status != Waiting {
		return fmt.Sprintf("error: order %s is %s", id, o.Status)
	}
	for _, p := range o.Picks {
		w.Bins[p.Bin].AddReserved(p.SKU, -p.Qty)
	}
	o.Picks = nil
	o.Status = Cancelled
	w.RetryWaiting(out)
	return ""
}
