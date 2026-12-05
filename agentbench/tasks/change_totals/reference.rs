// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const WORKERS: usize = 8;

/// One line of input.
struct Order {
    customer: String,
    item: String,
    quantity: i64,
}

/// What the workers add to, behind one lock.
#[derive(Default)]
struct Totals {
    owed: BTreeMap<String, i64>,
    unknown: usize,
}

/// Stands in for a price lookup over the network: every call takes about 100ms.
/// Returns the unit price, or -1 for an item the catalogue doesn't know.
fn slow(item: &str) -> i64 {
    thread::sleep(Duration::from_millis(100));
    if item.starts_with('x') {
        return -1;
    }
    item.len() as i64 * 7 % 50 + 3
}

fn parse(input: &str) -> Vec<Order> {
    input
        .lines()
        .filter_map(|line| {
            let w: Vec<&str> = line.split_whitespace().collect();
            let customer = w.first()?;
            Some(Order { customer: customer.to_string(), item: w[1].to_string(), quantity: w[2].parse().unwrap() })
        })
        .collect()
}

/// Workers claim the next order, look the price up with no lock held, then take
/// the lock just to add. Addition doesn't care about arrival order.
fn solve(input: &str) -> String {
    let orders = Arc::new(parse(input));
    let next = Arc::new(AtomicUsize::new(0));
    let totals = Arc::new(Mutex::new(Totals::default()));
    let workers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let (orders, next, totals) = (orders.clone(), next.clone(), totals.clone());
            thread::spawn(move || {
                while let Some(o) = orders.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let price = slow(&o.item);
                    let mut t = totals.lock().unwrap();
                    let delta = if price < 0 { 0 } else { price * o.quantity };
                    *t.owed.entry(o.customer.clone()).or_insert(0) += delta;
                    if price < 0 {
                        t.unknown += 1;
                    }
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    let t = totals.lock().unwrap();
    let mut out: Vec<String> = t.owed.iter().map(|(name, total)| format!("{name} {total}")).collect();
    out.push(format!("unknown {}", t.unknown));
    out.join("\n")
}
