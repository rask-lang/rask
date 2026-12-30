// SPDX-License-Identifier: (MIT OR Apache-2.0)
// The warehouse's data: items, bins, orders and the stock history.
package main

import "sort"

// Item is what an item weighs per unit, and whether it needs a cold bin.
type Item struct {
	Weight int
	Kind   string
}

// Bin holds units of any item of its kind, up to Cap weight. Reserved counts
// the units promised to orders that haven't shipped yet; they stay in the bin
// until the order ships.
type Bin struct {
	ID       string
	Zone     string
	Kind     string
	Cap      int
	Units    map[string]int
	Reserved map[string]int
}

func NewBin(id, zone, kind string, cap int) *Bin {
	return &Bin{ID: id, Zone: zone, Kind: kind, Cap: cap,
		Units: map[string]int{}, Reserved: map[string]int{}}
}

func (b *Bin) Held(sku string) int     { return b.Units[sku] }
func (b *Bin) Promised(sku string) int { return b.Reserved[sku] }

// Available is the units of sku that no order has claimed.
func (b *Bin) Available(sku string) int { return b.Held(sku) - b.Promised(sku) }

// AddUnits changes the units of sku by delta, dropping the entry at zero.
func (b *Bin) AddUnits(sku string, delta int) {
	now := b.Units[sku] + delta
	if now == 0 {
		delete(b.Units, sku)
	} else {
		b.Units[sku] = now
	}
}

func (b *Bin) AddReserved(sku string, delta int) {
	now := b.Reserved[sku] + delta
	if now == 0 {
		delete(b.Reserved, sku)
	} else {
		b.Reserved[sku] = now
	}
}

// Line is one line of an order: so many units of one item.
type Line struct {
	SKU string
	Qty int
}

// Pick is units taken from one bin for an order.
type Pick struct {
	Bin string
	SKU string
	Qty int
}

type Status int

const (
	Reserved Status = iota
	Waiting
	Shipped
	Cancelled
)

func (s Status) String() string {
	switch s {
	case Reserved:
		return "reserved"
	case Waiting:
		return "waiting"
	case Shipped:
		return "shipped"
	default:
		return "cancelled"
	}
}

// Order keeps the picks it reserved until it ships or is cancelled.
type Order struct {
	ID     string
	Lines  []Line
	Status Status
	Picks  []Pick
}

// Entry is a line of an item's history.
type Entry struct {
	SKU  string
	Text string
}

type Warehouse struct {
	Items   map[string]Item
	Bins    map[string]*Bin
	Orders  []*Order
	History []Entry
}

func NewWarehouse() *Warehouse {
	return &Warehouse{Items: map[string]Item{}, Bins: map[string]*Bin{}}
}

// Load is the total weight in a bin.
func (w *Warehouse) Load(bin string) int {
	total := 0
	for sku, qty := range w.Bins[bin].Units {
		total += qty * w.Items[sku].Weight
	}
	return total
}

// PickOrder is the bin ids in the order pickers walk them: by zone, then id.
func (w *Warehouse) PickOrder() []string {
	ids := make([]string, 0, len(w.Bins))
	for id := range w.Bins {
		ids = append(ids, id)
	}
	sort.Slice(ids, func(i, j int) bool {
		a, b := w.Bins[ids[i]], w.Bins[ids[j]]
		if a.Zone != b.Zone {
			return a.Zone < b.Zone
		}
		return a.ID < b.ID
	})
	return ids
}

func (w *Warehouse) FindOrder(id string) *Order {
	for _, o := range w.Orders {
		if o.ID == id {
			return o
		}
	}
	return nil
}

func (w *Warehouse) Record(sku, text string) {
	w.History = append(w.History, Entry{SKU: sku, Text: text})
}
