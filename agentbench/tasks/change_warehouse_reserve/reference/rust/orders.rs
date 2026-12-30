// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Orders: placing, reserving, shipping and cancelling them.

use crate::model::{Line, Order, Pick, Status, Warehouse};
use crate::stock::Outcome;

/// How an order would be picked from the units no other order has claimed:
/// the picks, or the first line that can't be filled and how many units it is
/// short.
pub enum Plan {
    Ready(Vec<Pick>),
    Short(i64, String),
}

/// Merges lines that name the same item, keeping the first one's place.
fn merge_lines(lines: Vec<Line>) -> Vec<Line> {
    let mut merged: Vec<Line> = Vec::new();
    for line in lines {
        match merged.iter_mut().find(|m| m.sku == line.sku) {
            Some(m) => m.qty += line.qty,
            None => merged.push(line),
        }
    }
    merged
}

impl Warehouse {
    /// Takes each line from the bins in pick order, as much as each can give.
    pub fn plan(&self, lines: &[Line]) -> Plan {
        let order = self.pick_order();
        let mut picks = Vec::new();
        for line in lines {
            let mut need = line.qty;
            for id in &order {
                if need == 0 {
                    break;
                }
                let amount = self.bins[id].available(&line.sku).min(need);
                if amount > 0 {
                    picks.push(Pick { bin: id.to_string(), sku: line.sku.to_string(), qty: amount });
                    need -= amount;
                }
            }
            if need > 0 {
                return Plan::Short(need, line.sku.to_string());
            }
        }
        Plan::Ready(picks)
    }

    pub fn place(&mut self, id: &str, lines: Vec<Line>, out: &mut Vec<String>) -> Outcome {
        if self.find_order(id).is_some() {
            return Err(format!("error: order {id} already exists"));
        }
        for line in &lines {
            self.need_item(&line.sku)?;
        }
        self.orders.push(Order {
            id: id.to_string(),
            lines: merge_lines(lines),
            status: Status::Waiting,
            picks: Vec::new(),
        });
        self.try_reserve(self.orders.len() - 1, out);
        Ok(())
    }

    /// Claims stock for a waiting order if all of it is there.
    fn try_reserve(&mut self, index: usize, out: &mut Vec<String>) {
        let Plan::Ready(picks) = self.plan(&self.orders[index].lines) else { return };
        for p in &picks {
            if let Some(bin) = self.bins.get_mut(&p.bin) {
                bin.add_reserved(&p.sku, p.qty);
            }
        }
        let order = &mut self.orders[index];
        order.picks = picks;
        order.status = Status::Reserved;
        out.push(format!("reserved {}", order.id));
    }

    /// Gives every waiting order, oldest first, another chance at the stock.
    pub fn retry_waiting(&mut self, out: &mut Vec<String>) {
        for i in 0..self.orders.len() {
            if self.orders[i].status == Status::Waiting {
                self.try_reserve(i, out);
            }
        }
    }

    fn live_order(&self, id: &str, allowed: &[Status]) -> Result<usize, String> {
        let index = self.find_order(id).ok_or(format!("error: no order {id}"))?;
        let status = self.orders[index].status;
        if !allowed.contains(&status) {
            return Err(format!("error: order {id} is {}", status.name()));
        }
        Ok(index)
    }

    pub fn ship(&mut self, id: &str, out: &mut Vec<String>) -> Outcome {
        let index = self.live_order(id, &[Status::Reserved])?;
        out.push(format!("shipped {id}"));
        let picks = std::mem::take(&mut self.orders[index].picks);
        for p in &picks {
            if let Some(bin) = self.bins.get_mut(&p.bin) {
                bin.add_units(&p.sku, -p.qty);
                bin.add_reserved(&p.sku, -p.qty);
            }
            out.push(format!("  pick {} {} {}", p.bin, p.sku, p.qty));
            self.record(&p.sku, format!("picked {} from {} for {id}", p.qty, p.bin));
        }
        self.orders[index].status = Status::Shipped;
        Ok(())
    }

    pub fn cancel(&mut self, id: &str, out: &mut Vec<String>) -> Outcome {
        let index = self.live_order(id, &[Status::Reserved, Status::Waiting])?;
        let picks = std::mem::take(&mut self.orders[index].picks);
        for p in &picks {
            if let Some(bin) = self.bins.get_mut(&p.bin) {
                bin.add_reserved(&p.sku, -p.qty);
            }
        }
        self.orders[index].status = Status::Cancelled;
        self.retry_waiting(out);
        Ok(())
    }
}
