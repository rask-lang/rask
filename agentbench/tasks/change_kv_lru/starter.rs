// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

/// A key-value store driven by command lines: set, get, del, size, keys.
struct Store {
    values: HashMap<String, String>,
}

impl Store {
    fn new() -> Store {
        Store { values: HashMap::new() }
    }

    fn set(&mut self, key: &str, value: &str) {
        self.values.insert(key.to_string(), value.to_string());
    }

    fn get(&self, key: &str) -> Option<&String> {
        self.values.get(key)
    }

    fn del(&mut self, key: &str) -> bool {
        self.values.remove(key).is_some()
    }

    fn size(&self) -> usize {
        self.values.len()
    }

    fn keys(&self) -> Vec<&String> {
        let mut keys: Vec<&String> = self.values.keys().collect();
        keys.sort();
        keys
    }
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
            "set" => store.set(w[1], w[2]),
            "get" => match store.get(w[1]) {
                Some(v) => out.push(v.clone()),
                None => out.push("none".to_string()),
            },
            "del" => out.push(if store.del(w[1]) { "deleted" } else { "absent" }.to_string()),
            "size" => out.push(store.size().to_string()),
            "keys" => {
                let keys = store.keys();
                if keys.is_empty() {
                    out.push("(empty)".to_string());
                } else {
                    out.push(keys.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(" "));
                }
            }
            _ => {}
        }
    }
    out.join("\n")
}
