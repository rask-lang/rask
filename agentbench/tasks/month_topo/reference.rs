// SPDX-License-Identifier: (MIT OR Apache-2.0)
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};

fn solve(input: &str) -> String {
    let mut nodes: BTreeSet<&str> = BTreeSet::new();
    let mut after: HashMap<&str, HashSet<&str>> = HashMap::new(); // tasks that must follow a key
    let mut waiting: HashMap<&str, usize> = HashMap::new(); // distinct tasks each one still waits on

    for line in input.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        match f[..] {
            [] => {}
            [task] => {
                nodes.insert(task);
            }
            [a, _, b, ..] => {
                // "a -> b"
                nodes.insert(a);
                nodes.insert(b);
                if after.entry(a).or_default().insert(b) {
                    *waiting.entry(b).or_insert(0) += 1;
                }
            }
            _ => unreachable!(),
        }
    }

    let mut ready: BinaryHeap<Reverse<&str>> = nodes
        .iter()
        .filter(|n| !waiting.contains_key(*n))
        .map(|&n| Reverse(n))
        .collect();
    let mut order: Vec<&str> = Vec::new();
    while let Some(Reverse(u)) = ready.pop() {
        order.push(u);
        for &v in after.get(u).into_iter().flatten() {
            let count = waiting.get_mut(v).unwrap();
            *count -= 1;
            if *count == 0 {
                ready.push(Reverse(v));
            }
        }
    }

    if order.len() < nodes.len() {
        let placed: HashSet<&str> = order.iter().copied().collect();
        let stuck: Vec<&str> = nodes.iter().copied().filter(|n| !placed.contains(n)).collect();
        return format!("cycle: {}", stuck.join(" "));
    }
    order.join("\n")
}
