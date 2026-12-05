// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

/// A disjoint-set forest over named items.
#[derive(Default)]
struct Groups<'a> {
    ids: HashMap<&'a str, usize>,
    parent: Vec<usize>,
    size: Vec<usize>,
    count: usize,
}

impl<'a> Groups<'a> {
    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]]; // path halving
            x = self.parent[x];
        }
        x
    }

    /// Makes sure the item exists and returns its id.
    fn add(&mut self, name: &'a str) -> usize {
        if let Some(&id) = self.ids.get(name) {
            return id;
        }
        let id = self.parent.len();
        self.ids.insert(name, id);
        self.parent.push(id);
        self.size.push(1);
        self.count += 1;
        id
    }

    fn union(&mut self, a: usize, b: usize) {
        let (mut ra, mut rb) = (self.find(a), self.find(b));
        if ra == rb {
            return;
        }
        if self.size[ra] > self.size[rb] {
            std::mem::swap(&mut ra, &mut rb);
        }
        self.parent[ra] = rb;
        self.size[rb] += self.size[ra];
        self.count -= 1;
    }
}

fn solve(input: &str) -> String {
    let mut g = Groups::default();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = p.first() else {
            continue;
        };
        match cmd {
            "union" => {
                let (a, b) = (g.add(p[1]), g.add(p[2]));
                g.union(a, b);
            }
            "same" => {
                let same = p[1] == p[2]
                    || match (g.ids.get(p[1]).copied(), g.ids.get(p[2]).copied()) {
                        (Some(a), Some(b)) => g.find(a) == g.find(b),
                        _ => false,
                    };
                out.push(if same { "yes" } else { "no" }.to_string());
            }
            "size" => match g.ids.get(p[1]).copied() {
                Some(id) => {
                    let root = g.find(id);
                    out.push(g.size[root].to_string());
                }
                None => out.push("1".to_string()),
            },
            "groups" => out.push(g.count.to_string()),
            _ => {}
        }
    }
    out.join("\n")
}
