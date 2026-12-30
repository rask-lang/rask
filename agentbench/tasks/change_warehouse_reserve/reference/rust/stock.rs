// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Commands that change what sits in the bins. Each returns the error line to
// print, or Ok when it worked.

use crate::model::{Bin, Item, Warehouse};

pub type Outcome = Result<(), String>;

impl Warehouse {
    pub fn add_item(&mut self, sku: &str, weight: i64, kind: &str) -> Outcome {
        if self.items.contains_key(sku) {
            return Err(format!("error: item {sku} already exists"));
        }
        self.items.insert(sku.to_string(), Item { weight, kind: kind.to_string() });
        Ok(())
    }

    pub fn add_bin(&mut self, id: &str, zone: &str, kind: &str, cap: i64) -> Outcome {
        if self.bins.contains_key(id) {
            return Err(format!("error: bin {id} already exists"));
        }
        self.bins.insert(id.to_string(), Bin::new(id, zone, kind, cap));
        Ok(())
    }

    pub fn need_item(&self, sku: &str) -> Outcome {
        match self.items.contains_key(sku) {
            true => Ok(()),
            false => Err(format!("error: no item {sku}")),
        }
    }

    pub fn need_bin(&self, bin: &str) -> Outcome {
        match self.bins.contains_key(bin) {
            true => Ok(()),
            false => Err(format!("error: no bin {bin}")),
        }
    }

    /// The error for putting `qty` more units of `sku` into `bin`, if any.
    fn check_fits(&self, sku: &str, qty: i64, bin: &str) -> Outcome {
        let item = &self.items[sku];
        let kind = &self.bins[bin].kind;
        if &item.kind != kind {
            return Err(format!("error: {sku} is {}, bin {bin} is {kind}", item.kind));
        }
        let room = self.bins[bin].cap - self.load(bin);
        if item.weight * qty > room {
            return Err(format!("error: bin {bin} has room for {} more {sku}", room / item.weight));
        }
        Ok(())
    }

    pub fn receive(&mut self, sku: &str, qty: i64, bin: &str, out: &mut Vec<String>) -> Outcome {
        self.need_item(sku)?;
        self.need_bin(bin)?;
        self.check_fits(sku, qty, bin)?;
        if let Some(b) = self.bins.get_mut(bin) {
            b.add_units(sku, qty);
        }
        self.record(sku, format!("received {qty} into {bin}"));
        self.retry_waiting(out);
        Ok(())
    }

    /// Moves units no order has claimed; reserved units stay where their
    /// order expects to pick them.
    pub fn move_units(&mut self, sku: &str, qty: i64, from: &str, to: &str) -> Outcome {
        self.need_item(sku)?;
        self.need_bin(from)?;
        self.need_bin(to)?;
        if from == to {
            return Err("error: move needs two different bins".to_string());
        }
        let free = self.bins[from].available(sku);
        if free < qty {
            return Err(format!("error: bin {from} holds only {free} {sku}"));
        }
        self.check_fits(sku, qty, to)?;
        if let Some(b) = self.bins.get_mut(from) {
            b.add_units(sku, -qty);
        }
        if let Some(b) = self.bins.get_mut(to) {
            b.add_units(sku, qty);
        }
        self.record(sku, format!("moved {qty} from {from} to {to}"));
        Ok(())
    }

    /// Sets a bin's units of `sku` to what a stock count found.
    pub fn count(&mut self, bin: &str, sku: &str, qty: i64, out: &mut Vec<String>) -> Outcome {
        self.need_bin(bin)?;
        self.need_item(sku)?;
        let (weight, kind) = (self.items[sku].weight, &self.items[sku].kind);
        let b = &self.bins[bin];
        let old = b.held(sku);
        if qty > 0 && kind != &b.kind {
            return Err(format!("error: {sku} is {kind}, bin {bin} is {}", b.kind));
        }
        if self.load(bin) + (qty - old) * weight > b.cap {
            return Err(format!("error: bin {bin} can't hold {qty} {sku}"));
        }
        let promised = b.promised(sku);
        if qty < promised {
            return Err(format!("error: bin {bin} has {promised} {sku} reserved"));
        }
        if qty == old {
            out.push(format!("count ok {bin} {sku}"));
            return Ok(());
        }
        if let Some(b) = self.bins.get_mut(bin) {
            b.add_units(sku, qty - old);
        }
        out.push(format!("adjusted {bin} {sku} {old} -> {qty}"));
        self.record(sku, format!("counted {qty} in {bin} (was {old})"));
        self.retry_waiting(out);
        Ok(())
    }
}
