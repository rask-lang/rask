// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::BTreeMap;

/// A warehouse keeps a count of units per item, in name order.
struct Warehouse {
    units: BTreeMap<String, i64>,
}

impl Warehouse {
    fn new() -> Warehouse {
        Warehouse { units: BTreeMap::new() }
    }

    fn stock(&mut self, item: &str, n: i64) {
        *self.units.entry(item.to_string()).or_insert(0) += n;
    }

    fn take(&mut self, item: &str, n: i64) -> Result<(), String> {
        let have = self.units.get_mut(item).ok_or_else(|| format!("unknown {item}"))?;
        if *have < n {
            return Err(format!("only {have} {item} on hand"));
        }
        *have -= n;
        Ok(())
    }
}

fn solve(input: &str) -> String {
    let mut house = Warehouse::new();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = w.first() else {
            continue;
        };
        let mut result: Result<(), String> = Ok(());
        match cmd {
            "stock" => house.stock(w[1], w[2].parse().unwrap()),
            "take" => result = house.take(w[1], w[2].parse().unwrap()),
            "count" => match house.units.get(w[1]) {
                Some(have) => out.push(have.to_string()),
                None => result = Err(format!("unknown {}", w[1])),
            },
            "report" => {
                if house.units.is_empty() {
                    out.push("(empty)".to_string());
                }
                for (item, have) in &house.units {
                    out.push(format!("{item} {have}"));
                }
            }
            _ => {}
        }
        if let Err(e) = result {
            out.push(format!("error: {e}"));
        }
    }
    out.join("\n")
}
