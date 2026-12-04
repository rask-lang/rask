// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

/// Nodes live in an arena of slots and edges are slot numbers. Deleting empties
/// the slot and strips its number from every edge list; slots are never reused,
/// so a number can never end up naming a different node.
struct Node {
    name: String,
    out: Vec<usize>,
}

struct Graph {
    slots: Vec<Option<Node>>,
    index: HashMap<String, usize>,
}

impl Graph {
    fn new() -> Graph {
        Graph { slots: Vec::new(), index: HashMap::new() }
    }

    fn id(&self, name: &str) -> Result<usize, String> {
        self.index.get(name).copied().ok_or_else(|| format!("unknown {name}"))
    }

    fn node(&self, id: usize) -> &Node {
        self.slots[id].as_ref().expect("edges only name live nodes")
    }

    fn live(&self) -> impl Iterator<Item = &Node> {
        self.slots.iter().flatten()
    }

    fn add_node(&mut self, name: &str) -> Result<(), String> {
        if self.index.contains_key(name) {
            return Err(format!("duplicate {name}"));
        }
        self.index.insert(name.to_string(), self.slots.len());
        self.slots.push(Some(Node { name: name.to_string(), out: Vec::new() }));
        Ok(())
    }

    fn add_edge(&mut self, from: &str, to: &str) -> Result<(), String> {
        let (a, b) = (self.id(from)?, self.id(to)?);
        let out = &mut self.slots[a].as_mut().unwrap().out;
        if !out.contains(&b) {
            out.push(b);
        }
        Ok(())
    }

    fn delete(&mut self, name: &str) -> Result<(), String> {
        let id = self.id(name)?;
        self.index.remove(name);
        self.slots[id] = None;
        for node in self.slots.iter_mut().flatten() {
            node.out.retain(|&t| t != id);
        }
        Ok(())
    }

    fn edge_count(&self) -> usize {
        self.live().map(|n| n.out.len()).sum()
    }

    fn names(&self, ids: &[usize]) -> Vec<&str> {
        ids.iter().map(|&t| self.node(t).name.as_str()).collect()
    }

    /// Fewest hops, trying edges in the order they were added.
    fn path(&self, from: usize, to: usize) -> Option<Vec<&str>> {
        let mut prev: HashMap<usize, usize> = HashMap::new();
        let mut queue = vec![from];
        let mut head = 0;
        while head < queue.len() {
            let at = queue[head];
            head += 1;
            if at == to {
                let mut route = vec![at];
                while let Some(&p) = prev.get(route.last().unwrap()) {
                    route.push(p);
                }
                route.reverse();
                return Some(self.names(&route));
            }
            for &next in &self.node(at).out {
                if next != from && !prev.contains_key(&next) {
                    prev.insert(next, at);
                    queue.push(next);
                }
            }
        }
        None
    }
}

fn solve(input: &str) -> String {
    let mut g = Graph::new();
    let mut out: Vec<String> = Vec::new();
    for line in input.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        let Some(&cmd) = w.first() else {
            continue;
        };
        let mut result: Result<(), String> = Ok(());
        match cmd {
            "node" => result = g.add_node(w[1]),
            "edge" => result = g.add_edge(w[1], w[2]),
            "delete" => result = g.delete(w[1]),
            "out" => match g.id(w[1]) {
                Ok(i) => {
                    let names = g.names(&g.node(i).out);
                    out.push(if names.is_empty() { "(none)".to_string() } else { names.join(" ") });
                }
                Err(e) => result = Err(e),
            },
            "in" => match g.id(w[1]) {
                Ok(i) => {
                    let mut from: Vec<&str> =
                        g.live().filter(|n| n.out.contains(&i)).map(|n| n.name.as_str()).collect();
                    from.sort();
                    out.push(if from.is_empty() { "(none)".to_string() } else { from.join(" ") });
                }
                Err(e) => result = Err(e),
            },
            "count" => out.push(format!("{} nodes {} edges", g.index.len(), g.edge_count())),
            "path" => match (g.id(w[1]), g.id(w[2])) {
                (Err(e), _) | (_, Err(e)) => result = Err(e),
                (Ok(a), Ok(b)) => match g.path(a, b) {
                    Some(names) => out.push(names.join(" > ")),
                    None => out.push("no path".to_string()),
                },
            },
            _ => {}
        }
        if let Err(e) = result {
            out.push(format!("error: {e}"));
        }
    }
    out.join("\n")
}
