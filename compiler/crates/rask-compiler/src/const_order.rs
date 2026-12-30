// SPDX-License-Identifier: (MIT OR Apache-2.0)
//
// The order module consts are initialized in: each const after every const
// its initializer reads, directly or through the functions it calls. Ties go
// to declaration order.
//
// Running them in declaration order alone gave `const A = B + 1` with `B`
// declared later a read of `B`'s still-empty slot: 0, with no error (#2980).
// Two consts that need each other have no order that works, and get E1037.

use std::collections::{HashMap, HashSet};

use rask_mir::lower::{MirContext, CONST_SLOT_PREFIX};
use rask_mir::{FuncId, MirFunction, MirStmtKind};

use crate::emit::{referred_to, BackEnd};

/// Consts whose initializers read each other, as the chain of reads: the
/// first key is read, through the rest, by the last's initializer, which is
/// the first again.
#[derive(Debug, Clone)]
pub struct ConstCycle {
    pub keys: Vec<String>,
}

impl ConstCycle {
    pub fn message(&self) -> String {
        format!(
            "module consts read each other while they are initialized: {}",
            self.keys.iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(" reads "),
        )
    }
}

/// Add `CONST_INIT_ALL_FN` to `functions`, calling the init thunks among them
/// in an order that works. `declared` is every module const's key in
/// declaration order. Returns the thunks in that order, and the first cycle
/// found, if any; with a cycle the order breaks it where it was found.
pub fn add_const_init_all(
    functions: &mut Vec<MirFunction>,
    ctx: &MirContext,
    declared: &[String],
    input: &BackEnd,
) -> (Vec<FuncId>, Option<ConstCycle>) {
    let thunk_ids = ctx.const_init_fns();
    let present: HashSet<FuncId> = functions.iter().map(|f| f.id).collect();
    let key_of: HashMap<FuncId, &str> = thunk_ids
        .iter()
        .filter(|(_, id)| present.contains(id))
        .map(|(key, id)| (*id, key.as_str()))
        .collect();

    // What each function reads and calls, once.
    let index: HashMap<FuncId, usize> = functions.iter().enumerate().map(|(i, f)| (f.id, i)).collect();
    let calls: Vec<Vec<usize>> = functions
        .iter()
        .map(|f| referred_to(f, input).into_iter().filter_map(|id| index.get(&id).copied()).collect())
        .collect();
    let reads: Vec<Vec<&str>> = functions.iter().map(|f| slots_read(f, &key_of)).collect();

    // The consts each thunk's run reads. A thunk's own slot in its own body
    // is the store that fills it.
    let mut needs: HashMap<&str, Vec<&str>> = HashMap::new();
    for (&id, &key) in &key_of {
        let start = index[&id];
        let mut seen = vec![false; functions.len()];
        let mut stack = vec![start];
        seen[start] = true;
        let mut found: Vec<&str> = Vec::new();
        while let Some(i) = stack.pop() {
            for &read in &reads[i] {
                if (i != start || read != key) && !found.contains(&read) {
                    found.push(read);
                }
            }
            for &next in &calls[i] {
                if !seen[next] {
                    seen[next] = true;
                    stack.push(next);
                }
            }
        }
        let rank = |k: &str| declared.iter().position(|d| d == k).unwrap_or(usize::MAX);
        found.sort_by_key(|k| (rank(k), k.to_string()));
        needs.insert(key, found);
    }

    let mut roots: Vec<&str> = key_of.values().copied().collect();
    let rank = |k: &str| declared.iter().position(|d| d == k).unwrap_or(usize::MAX);
    roots.sort_by_key(|k| (rank(k), k.to_string()));

    let mut order: Vec<&str> = Vec::new();
    let mut done: HashSet<&str> = HashSet::new();
    let mut path: Vec<&str> = Vec::new();
    let mut cycle = None;
    for root in roots {
        visit(root, &needs, &mut done, &mut path, &mut order, &mut cycle);
    }

    let thunks: Vec<FuncId> = order.iter().map(|k| thunk_ids[*k]).collect();
    functions.push(rask_mir::build_const_init_all(ctx.const_init_all_fn(), &thunks));
    (thunks, cycle)
}

/// Depth-first, so a const lands after everything it reads.
fn visit<'k>(
    key: &'k str,
    needs: &HashMap<&'k str, Vec<&'k str>>,
    done: &mut HashSet<&'k str>,
    path: &mut Vec<&'k str>,
    order: &mut Vec<&'k str>,
    cycle: &mut Option<ConstCycle>,
) {
    if done.contains(key) {
        return;
    }
    if let Some(at) = path.iter().position(|k| *k == key) {
        if cycle.is_none() {
            let mut keys: Vec<String> = path[at..].iter().map(|k| k.to_string()).collect();
            keys.push(key.to_string());
            *cycle = Some(ConstCycle { keys });
        }
        return;
    }
    path.push(key);
    for &dep in needs.get(key).map(Vec::as_slice).unwrap_or(&[]) {
        visit(dep, needs, done, path, order, cycle);
    }
    path.pop();
    done.insert(key);
    order.push(key);
}

/// The consts with a thunk whose slot `f` reads.
fn slots_read<'k>(f: &MirFunction, key_of: &HashMap<FuncId, &'k str>) -> Vec<&'k str> {
    let mut out: Vec<&'k str> = Vec::new();
    for stmt in f.blocks.iter().flat_map(|b| &b.statements) {
        if let MirStmtKind::GlobalRef { name, .. } = &stmt.kind {
            if let Some(key) = name.strip_prefix(CONST_SLOT_PREFIX) {
                if let Some(k) = key_of.values().find(|k| **k == key) {
                    if !out.contains(k) {
                        out.push(k);
                    }
                }
            }
        }
    }
    out
}
