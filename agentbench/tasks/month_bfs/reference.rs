// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

fn solve(input: &str) -> String {
    let lines: Vec<&str> = input.split('\n').collect();
    let sep = lines.iter().position(|l| *l == "---").unwrap_or(0);

    // BTreeSet keeps neighbours in byte order, which fixes which shortest path BFS finds.
    let mut graph: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for line in &lines[..sep] {
        if let [a, b] = line.split_whitespace().collect::<Vec<_>>()[..] {
            graph.entry(a).or_default().insert(b);
            graph.entry(b).or_default().insert(a);
        }
    }

    let mut out = Vec::new();
    for line in &lines[sep + 1..] {
        let [from, to] = line.split_whitespace().collect::<Vec<_>>()[..] else {
            continue;
        };
        if from == to {
            out.push(format!("0 {from}"));
            continue;
        }
        let mut prev: HashMap<&str, &str> = HashMap::new();
        let mut queue = VecDeque::from([from]);
        let mut found = false;
        while let Some(u) = queue.pop_front() {
            if u == to {
                found = true;
                break;
            }
            for &v in graph.get(u).into_iter().flatten() {
                if v != from && !prev.contains_key(v) {
                    prev.insert(v, u);
                    queue.push_back(v);
                }
            }
        }
        if !found {
            out.push("no path".to_string());
            continue;
        }
        let mut path = vec![to];
        while let Some(&p) = prev.get(path[path.len() - 1]) {
            path.push(p);
        }
        path.reverse();
        out.push(format!("{} {}", path.len() - 1, path.join(" ")));
    }
    out.join("\n")
}
