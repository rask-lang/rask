// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::{BTreeMap, HashMap};

/// What the warehouse holds of one item and how much of it is reserved.
struct Stock {
    units: i64,
    reserved: i64,
}

impl Stock {
    fn available(&self) -> i64 {
        self.units - self.reserved
    }
}

/// A reservation remembers its item and size, so ending it needs only its name.
struct Reservation {
    item: String,
    units: i64,
}

struct Warehouse {
    items: BTreeMap<String, Stock>,
    held: HashMap<String, Reservation>,
}

impl Warehouse {
    fn new() -> Warehouse {
        Warehouse { items: BTreeMap::new(), held: HashMap::new() }
    }

    fn stock(&mut self, item: &str, n: i64) {
        self.items.entry(item.to_string()).or_insert(Stock { units: 0, reserved: 0 }).units += n;
    }

    fn take(&mut self, item: &str, n: i64) -> Result<(), String> {
        let s = self.items.get_mut(item).ok_or_else(|| format!("unknown {item}"))?;
        if s.available() < n {
            return Err(format!("only {} {item} available", s.available()));
        }
        s.units -= n;
        Ok(())
    }

    fn reserve(&mut self, id: &str, item: &str, n: i64) -> Result<(), String> {
        if self.held.contains_key(id) {
            return Err(format!("duplicate reservation {id}"));
        }
        let s = self.items.get_mut(item).ok_or_else(|| format!("unknown {item}"))?;
        if s.available() < n {
            return Err(format!("only {} {item} available", s.available()));
        }
        s.reserved += n;
        self.held.insert(id.to_string(), Reservation { item: item.to_string(), units: n });
        Ok(())
    }

    /// Finishes a reservation; `ship` also takes its units out of the warehouse.
    fn end(&mut self, id: &str, ship: bool) -> Result<(), String> {
        let r = self.held.remove(id).ok_or_else(|| format!("unknown reservation {id}"))?;
        let s = self.items.get_mut(&r.item).expect("a reservation names a stocked item");
        s.reserved -= r.units;
        if ship {
            s.units -= r.units;
        }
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
            "reserve" => result = house.reserve(w[1], w[2], w[3].parse().unwrap()),
            "release" => result = house.end(w[1], false),
            "collect" => result = house.end(w[1], true),
            "count" => match house.items.get(w[1]) {
                Some(s) => out.push(s.available().to_string()),
                None => result = Err(format!("unknown {}", w[1])),
            },
            "report" => {
                if house.items.is_empty() {
                    out.push("(empty)".to_string());
                }
                for (item, s) in &house.items {
                    if s.reserved > 0 {
                        out.push(format!("{item} {} ({} reserved)", s.units, s.reserved));
                    } else {
                        out.push(format!("{item} {}", s.units));
                    }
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
