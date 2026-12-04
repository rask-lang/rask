// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::BTreeMap;
use std::thread::sleep;
use std::time::Duration;

/// One line of input.
struct Order {
    customer: String,
    item: String,
    quantity: i64,
}

/// Stands in for a price lookup over the network: every call takes about 100ms.
/// Returns the unit price, or -1 for an item the catalogue doesn't know.
fn slow(item: &str) -> i64 {
    sleep(Duration::from_millis(100));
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

fn solve(input: &str) -> String {
    let orders = parse(input);
    let mut owed: BTreeMap<String, i64> = BTreeMap::new();
    let mut unknown = 0;
    for o in &orders {
        let price = slow(&o.item);
        let total = owed.entry(o.customer.clone()).or_insert(0);
        if price < 0 {
            unknown += 1;
        } else {
            *total += price * o.quantity;
        }
    }
    let mut out: Vec<String> = owed.iter().map(|(name, total)| format!("{name} {total}")).collect();
    out.push(format!("unknown {unknown}"));
    out.join("\n")
}
