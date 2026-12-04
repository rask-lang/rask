// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

type Graph<'a> = HashMap<&'a str, Vec<(&'a str, i64)>>;

fn shortest<'a>(graph: &Graph<'a>, from: &'a str, to: &str) -> Option<i64> {
    let mut dist: HashMap<&str, i64> = HashMap::from([(from, 0)]);
    let mut heap = BinaryHeap::from([Reverse((0i64, from))]);
    while let Some(Reverse((d, u))) = heap.pop() {
        if d > dist[u] {
            continue; // a cheaper route to this node was already settled
        }
        for &(v, w) in graph.get(u).into_iter().flatten() {
            let nd = d + w;
            if dist.get(v).map_or(true, |&old| nd < old) {
                dist.insert(v, nd);
                heap.push(Reverse((nd, v)));
            }
        }
    }
    dist.get(to).copied()
}

fn solve(input: &str) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    let sep = lines.iter().position(|l| *l == "---").unwrap_or(0);

    let mut graph: Graph = HashMap::new();
    for line in &lines[..sep] {
        if let [from, to, weight] = line.split_whitespace().collect::<Vec<_>>()[..] {
            graph.entry(from).or_default().push((to, weight.parse().unwrap()));
        }
    }

    let mut out = Vec::new();
    for line in &lines[sep + 1..] {
        let [from, to] = line.split_whitespace().collect::<Vec<_>>()[..] else {
            continue;
        };
        out.push(match shortest(&graph, from, to) {
            Some(d) => d.to_string(),
            None => "unreachable".to_string(),
        });
    }
    out.join("\n")
}
