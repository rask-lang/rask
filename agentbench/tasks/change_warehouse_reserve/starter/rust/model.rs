// SPDX-License-Identifier: (MIT OR Apache-2.0)
// The warehouse's data: items, bins, orders and the stock history.

use std::collections::HashMap;

/// What an item weighs per unit, and whether it needs a cold bin.
pub struct Item {
    pub weight: i64,
    pub kind: String,
}

/// A bin holds units of any item of its kind, up to `cap` weight.
pub struct Bin {
    pub id: String,
    pub zone: String,
    pub kind: String,
    pub cap: i64,
    pub units: HashMap<String, i64>,
}

impl Bin {
    pub fn new(id: &str, zone: &str, kind: &str, cap: i64) -> Bin {
        Bin {
            id: id.to_string(),
            zone: zone.to_string(),
            kind: kind.to_string(),
            cap,
            units: HashMap::new(),
        }
    }

    pub fn held(&self, sku: &str) -> i64 {
        self.units.get(sku).copied().unwrap_or(0)
    }

    /// Changes the units of `sku` by `delta`, dropping the entry at zero.
    pub fn add_units(&mut self, sku: &str, delta: i64) {
        let now = self.held(sku) + delta;
        if now == 0 {
            self.units.remove(sku);
        } else {
            self.units.insert(sku.to_string(), now);
        }
    }
}

/// One line of an order: so many units of one item.
#[derive(Clone)]
pub struct Line {
    pub sku: String,
    pub qty: i64,
}

/// Units taken from one bin for an order.
pub struct Pick {
    pub bin: String,
    pub sku: String,
    pub qty: i64,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Status {
    Open,
    Shipped,
    Cancelled,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Shipped => "shipped",
            Status::Cancelled => "cancelled",
        }
    }
}

pub struct Order {
    pub id: String,
    pub lines: Vec<Line>,
    pub status: Status,
}

/// A line of an item's history.
pub struct Entry {
    pub sku: String,
    pub text: String,
}

pub struct Warehouse {
    pub items: HashMap<String, Item>,
    pub bins: HashMap<String, Bin>,
    pub orders: Vec<Order>,
    pub history: Vec<Entry>,
}

impl Warehouse {
    pub fn new() -> Warehouse {
        Warehouse {
            items: HashMap::new(),
            bins: HashMap::new(),
            orders: Vec::new(),
            history: Vec::new(),
        }
    }

    /// Total weight in a bin.
    pub fn load(&self, bin: &str) -> i64 {
        self.bins[bin]
            .units
            .iter()
            .map(|(sku, qty)| qty * self.items[sku].weight)
            .sum()
    }

    /// Bin ids in the order pickers walk them: by zone, then by id.
    pub fn pick_order(&self) -> Vec<String> {
        let mut bins: Vec<&Bin> = self.bins.values().collect();
        bins.sort_by(|a, b| (&a.zone, &a.id).cmp(&(&b.zone, &b.id)));
        bins.iter().map(|b| b.id.to_string()).collect()
    }

    pub fn find_order(&self, id: &str) -> Option<usize> {
        self.orders.iter().position(|o| o.id == id)
    }

    pub fn record(&mut self, sku: &str, text: String) {
        self.history.push(Entry { sku: sku.to_string(), text });
    }
}
