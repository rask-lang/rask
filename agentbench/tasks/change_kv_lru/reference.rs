// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::{BTreeMap, HashMap};

/// A key-value store driven by command lines. Every use stamps the key with the
/// next tick; `by_tick` is the same keys ordered by that stamp, so the oldest
/// is always first.
struct Store {
    values: HashMap<String, (String, u64)>,
    by_tick: BTreeMap<u64, String>,
    tick: u64,
    capacity: Option<usize>,
}

impl Store {
    fn new() -> Store {
        Store { values: HashMap::new(), by_tick: BTreeMap::new(), tick: 0, capacity: None }
    }

    fn touch(&mut self, key: &str) {
        self.tick += 1;
        if let Some((_, old)) = self.values.get_mut(key) {
            self.by_tick.remove(old);
            *old = self.tick;
        }
        self.by_tick.insert(self.tick, key.to_string());
    }

    /// Evicts the oldest keys until the store fits, returning them.
    fn shrink(&mut self) -> Vec<String> {
        let mut evicted = Vec::new();
        if let Some(cap) = self.capacity {
            while self.values.len() > cap {
                let Some((_, key)) = self.by_tick.pop_first() else {
                    break;
                };
                self.values.remove(&key);
                evicted.push(key);
            }
        }
        evicted
    }

    fn set(&mut self, key: &str, value: &str) -> Vec<String> {
        let existed = self.values.contains_key(key);
        self.values.entry(key.to_string()).or_insert_with(|| (String::new(), 0)).0 = value.to_string();
        self.touch(key);
        if existed { Vec::new() } else { self.shrink() }
    }

    fn get(&mut self, key: &str) -> Option<String> {
        let value = self.values.get(key)?.0.clone();
        self.touch(key);
        Some(value)
    }

    fn del(&mut self, key: &str) -> bool {
        match self.values.remove(key) {
            Some((_, tick)) => {
                self.by_tick.remove(&tick);
                true
            }
            None => false,
        }
    }

    fn keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = self.values.keys().map(String::as_str).collect();
        keys.sort();
        keys
    }

    fn order(&self) -> Vec<&str> {
        self.by_tick.values().map(String::as_str).collect()
    }
}

fn or_empty(keys: Vec<&str>) -> String {
    if keys.is_empty() { "(empty)".to_string() } else { keys.join(" ") }
}

fn solve(input: &str) -> String {
    let mut store = Store::new();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = w.first() else {
            continue;
        };
        match cmd {
            "set" => out.extend(store.set(w[1], w[2]).into_iter().map(|k| format!("evict {k}"))),
            "get" => out.push(store.get(w[1]).unwrap_or_else(|| "none".to_string())),
            "del" => out.push(if store.del(w[1]) { "deleted" } else { "absent" }.to_string()),
            "size" => out.push(store.values.len().to_string()),
            "keys" => out.push(or_empty(store.keys())),
            "cap" => {
                store.capacity = Some(w[1].parse().unwrap());
                out.extend(store.shrink().into_iter().map(|k| format!("evict {k}")));
            }
            "order" => out.push(or_empty(store.order())),
            _ => {}
        }
    }
    out.join("\n")
}
