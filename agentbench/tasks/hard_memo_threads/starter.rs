// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;
use std::thread;
use std::time::Duration;

// Prices items from a recipe book. A base item's price comes from `lookup`; a
// recipe costs 1 plus its parts. Every price worked out is remembered.

/// Stands in for a remote call: every lookup takes about 100ms.
fn lookup(name: &str) -> i64 {
    thread::sleep(Duration::from_millis(100));
    let total: i64 = name.bytes().map(i64::from).sum();
    total * 7 % 90 + 10
}

struct Recipe {
    base: bool,
    parts: Vec<String>,
}

struct Book {
    recipes: HashMap<String, Recipe>,
    prices: HashMap<String, i64>,
    lookups: usize,
}

impl Book {
    fn parse(lines: &[&str]) -> Book {
        let mut recipes = HashMap::new();
        for line in lines {
            let w: Vec<&str> = line.split_whitespace().collect();
            if w.is_empty() {
                continue;
            }
            let parts = w.iter().skip(2).map(|s| s.to_string()).collect();
            recipes.insert(w[0].to_string(), Recipe { base: w[1] == "base", parts });
        }
        Book { recipes, prices: HashMap::new(), lookups: 0 }
    }

    fn price(&mut self, item: &str) -> i64 {
        if let Some(&p) = self.prices.get(item) {
            return p;
        }
        let total = if self.recipes[item].base {
            self.lookups += 1;
            lookup(item)
        } else {
            let parts = self.recipes[item].parts.clone();
            1 + parts.iter().map(|p| self.price(p)).sum::<i64>()
        };
        self.prices.insert(item.to_string(), total);
        total
    }
}

fn solve(input: &str) -> String {
    let mut head = Vec::new();
    let mut queries = Vec::new();
    let mut seen_divider = false;
    for line in input.lines() {
        if line.trim() == "---" {
            seen_divider = true;
        } else if seen_divider {
            queries.push(line.trim());
        } else {
            head.push(line);
        }
    }
    let mut book = Book::parse(&head);
    let mut out = Vec::new();
    for q in queries {
        if q.is_empty() {
            continue;
        }
        if book.recipes.contains_key(q) {
            out.push(format!("{} {}", q, book.price(q)));
        } else {
            out.push(format!("{} unknown", q));
        }
    }
    out.push(format!("lookups {}", book.lookups));
    out.join("\n")
}
