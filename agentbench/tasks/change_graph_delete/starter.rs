// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::HashMap;

/// A vertex; an edge is the position of its target in `Graph::nodes`.
struct Node {
    name: String,
    out: Vec<usize>,
}

/// Nodes sit in the order they were added.
struct Graph {
    nodes: Vec<Node>,
    index: HashMap<String, usize>,
}

impl Graph {
    fn new() -> Graph {
        Graph { nodes: Vec::new(), index: HashMap::new() }
    }

    fn id(&self, name: &str) -> Result<usize, String> {
        self.index.get(name).copied().ok_or_else(|| format!("unknown {name}"))
    }

    fn add_node(&mut self, name: &str) -> Result<(), String> {
        if self.index.contains_key(name) {
            return Err(format!("duplicate {name}"));
        }
        self.index.insert(name.to_string(), self.nodes.len());
        self.nodes.push(Node { name: name.to_string(), out: Vec::new() });
        Ok(())
    }

    fn add_edge(&mut self, from: &str, to: &str) -> Result<(), String> {
        let (a, b) = (self.id(from)?, self.id(to)?);
        if !self.nodes[a].out.contains(&b) {
            self.nodes[a].out.push(b);
        }
        Ok(())
    }

    fn edge_count(&self) -> usize {
        self.nodes.iter().map(|n| n.out.len()).sum()
    }

    /// Fewest hops, trying edges in the order they were added.
    fn path(&self, from: usize, to: usize) -> Option<Vec<&str>> {
        let mut prev: Vec<Option<usize>> = vec![None; self.nodes.len()];
        let mut seen = vec![false; self.nodes.len()];
        let mut queue = vec![from];
        seen[from] = true;
        let mut head = 0;
        while head < queue.len() {
            let at = queue[head];
            head += 1;
            if at == to {
                let mut names = Vec::new();
                let mut step = Some(at);
                while let Some(s) = step {
                    names.push(self.nodes[s].name.as_str());
                    step = prev[s];
                }
                names.reverse();
                return Some(names);
            }
            for &next in &self.nodes[at].out {
                if !seen[next] {
                    seen[next] = true;
                    prev[next] = Some(at);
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
            "out" => match g.id(w[1]) {
                Ok(i) => {
                    let names: Vec<&str> = g.nodes[i].out.iter().map(|&t| g.nodes[t].name.as_str()).collect();
                    out.push(if names.is_empty() { "(none)".to_string() } else { names.join(" ") });
                }
                Err(e) => result = Err(e),
            },
            "count" => out.push(format!("{} nodes {} edges", g.nodes.len(), g.edge_count())),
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
