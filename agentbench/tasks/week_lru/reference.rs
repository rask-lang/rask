// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::{HashMap, VecDeque};

/// Keys are kept ordered from least to most recently used.
struct Cache {
    capacity: usize,
    order: VecDeque<String>,
    values: HashMap<String, String>,
}

impl Cache {
    fn touch(&mut self, key: &str) {
        if let Some(i) = self.order.iter().position(|k| k == key) {
            self.order.remove(i);
        }
        self.order.push_back(key.to_string());
    }

    /// Returns the evicted key, if the cache overflowed.
    fn put(&mut self, key: &str, value: &str) -> Option<String> {
        self.values.insert(key.to_string(), value.to_string());
        self.touch(key);
        if self.order.len() > self.capacity {
            let oldest = self.order.pop_front()?;
            self.values.remove(&oldest);
            return Some(oldest);
        }
        None
    }

    fn get(&mut self, key: &str) -> Option<String> {
        let value = self.values.get(key)?.clone();
        self.touch(key);
        Some(value)
    }
}

fn solve(input: &str) -> String {
    let mut lines = input.lines();
    let capacity: usize = lines.next().unwrap().trim().parse().unwrap();
    let mut cache = Cache { capacity, order: VecDeque::new(), values: HashMap::new() };

    let mut out: Vec<String> = Vec::new();
    for line in lines {
        let p: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = p.first() else {
            continue;
        };
        match cmd {
            "put" => {
                if let Some(evicted) = cache.put(p[1], p[2]) {
                    out.push(format!("evict {evicted}"));
                }
            }
            "get" => out.push(cache.get(p[1]).unwrap_or_else(|| "miss".to_string())),
            "keys" => {
                if cache.order.is_empty() {
                    out.push("(empty)".to_string());
                } else {
                    let newest_first: Vec<&str> = cache.order.iter().rev().map(String::as_str).collect();
                    out.push(newest_first.join(" "));
                }
            }
            _ => {}
        }
    }
    out.join("\n")
}
