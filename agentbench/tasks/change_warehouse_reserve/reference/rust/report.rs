// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Commands that only read the warehouse and print about it.

use crate::model::{Status, Warehouse};
use crate::orders::Plan;
use crate::stock::Outcome;

impl Warehouse {
    pub fn stock(&self, sku: &str, out: &mut Vec<String>) -> Outcome {
        self.need_item(sku)?;
        let (mut total, mut promised) = (0, 0);
        let mut places = Vec::new();
        for id in self.pick_order() {
            let held = self.bins[&id].held(sku);
            promised += self.bins[&id].promised(sku);
            if held > 0 {
                total += held;
                places.push(format!("{id}:{held}"));
            }
        }
        let text = if places.is_empty() { "-".to_string() } else { places.join(",") };
        out.push(format!("{sku} total={total} reserved={promised} bins={text}"));
        Ok(())
    }

    pub fn list_bins(&self, zone: Option<&str>, out: &mut Vec<String>) {
        let mut shown = 0;
        for id in self.pick_order() {
            let b = &self.bins[&id];
            if zone.is_some_and(|z| z != b.zone) {
                continue;
            }
            out.push(format!(
                "{id} zone={} {} load={}/{} skus={}",
                b.zone,
                b.kind,
                self.load(&id),
                b.cap,
                b.units.len()
            ));
            shown += 1;
        }
        if shown == 0 {
            out.push("no bins".to_string());
        }
    }

    pub fn list_orders(&self, out: &mut Vec<String>) {
        if self.orders.is_empty() {
            out.push("no orders".to_string());
            return;
        }
        for order in &self.orders {
            let parts: Vec<String> = order.lines.iter().map(|l| format!("{}:{}", l.sku, l.qty)).collect();
            let mut text = format!("{} {} {}", order.id, order.status.name(), parts.join(","));
            if order.status == Status::Waiting {
                match self.plan(&order.lines) {
                    Plan::Ready(_) => text.push_str(" (ready)"),
                    Plan::Short(qty, sku) => text.push_str(&format!(" (short {qty} {sku})")),
                }
            }
            out.push(text);
        }
    }

    /// Items with fewer unclaimed units than `threshold`, by name.
    pub fn low(&self, threshold: i64, out: &mut Vec<String>) {
        let mut names: Vec<&String> = self.items.keys().collect();
        names.sort();
        let mut found = false;
        for sku in names {
            let total: i64 = self.bins.values().map(|b| b.available(sku)).sum();
            if total < threshold {
                out.push(format!("low {sku} {total}"));
                found = true;
            }
        }
        if !found {
            out.push("low none".to_string());
        }
    }

    pub fn show_history(&self, sku: &str, out: &mut Vec<String>) -> Outcome {
        self.need_item(sku)?;
        let rows: Vec<String> = self
            .history
            .iter()
            .filter(|e| e.sku == sku)
            .map(|e| format!("  {}", e.text))
            .collect();
        if rows.is_empty() {
            out.push(format!("history {sku} empty"));
        } else {
            out.push(format!("history {sku}"));
            out.extend(rows);
        }
        Ok(())
    }

    pub fn zones(&self, out: &mut Vec<String>) {
        let mut names: Vec<&String> = self.bins.values().map(|b| &b.zone).collect();
        names.sort();
        names.dedup();
        if names.is_empty() {
            out.push("no zones".to_string());
        }
        for zone in names {
            let (mut count, mut load, mut cap) = (0, 0, 0);
            for (id, b) in &self.bins {
                if &b.zone == zone {
                    count += 1;
                    load += self.load(id);
                    cap += b.cap;
                }
            }
            out.push(format!("zone {zone} bins={count} load={load}/{cap} fill={}%", load * 100 / cap));
        }
    }
}
