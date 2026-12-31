// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Call graph construction — maps caller→callee relationships across MIR functions.
//!
//! Used by the inlining pass to determine call counts and detect recursion.

use std::collections::{HashMap, HashSet};

use crate::{FuncId, MirFunction, MirStmtKind};

/// Call graph over the MIR program.
///
/// Maps each function to its callees and tracks call counts.
#[derive(Debug)]
pub struct CallGraph {
    /// function → the program functions it calls
    pub callees: HashMap<FuncId, HashSet<FuncId>>,
    /// callee → number of call sites across all functions
    pub call_count: HashMap<FuncId, u32>,
    /// function → MIR statement count (for size heuristic)
    pub stmt_count: HashMap<FuncId, usize>,
    /// Set of functions that are (mutually) recursive
    pub recursive: HashSet<FuncId>,
}

impl CallGraph {
    /// Build a call graph from the full set of MIR functions.
    pub fn build(fns: &[MirFunction]) -> Self {
        let fn_ids: HashSet<FuncId> = fns.iter().map(|f| f.id).collect();

        let mut callees: HashMap<FuncId, HashSet<FuncId>> = HashMap::new();
        let mut call_count: HashMap<FuncId, u32> = HashMap::new();
        let mut stmt_count: HashMap<FuncId, usize> = HashMap::new();

        for func in fns {
            let mut func_callees = HashSet::new();
            let mut total_stmts = 0usize;

            for block in &func.blocks {
                total_stmts += block.statements.len();
                for stmt in &block.statements {
                    if let MirStmtKind::Call { func: callee, .. } = &stmt.kind {
                        // Only track calls to functions with a body here
                        if let Some(id) = callee.func_id().filter(|id| fn_ids.contains(id)) {
                            func_callees.insert(id);
                            *call_count.entry(id).or_insert(0) += 1;
                        }
                    }
                }
            }

            stmt_count.insert(func.id, total_stmts);
            callees.insert(func.id, func_callees);
        }

        let recursive = find_recursive(&callees);

        CallGraph {
            callees,
            call_count,
            stmt_count,
            recursive,
        }
    }

    /// True if the function is called exactly once across the entire program.
    pub fn called_once(&self, f: FuncId) -> bool {
        self.call_count.get(&f) == Some(&1)
    }

    /// True if the function is (mutually) recursive.
    pub fn is_recursive(&self, f: FuncId) -> bool {
        self.recursive.contains(&f)
    }

    /// MIR statement count for a function.
    pub fn statement_count(&self, f: FuncId) -> usize {
        self.stmt_count.get(&f).copied().unwrap_or(0)
    }
}

/// Functions that sit on a call cycle: a strongly connected component with
/// more than one member, or a function that calls itself.
///
/// This used to be a DFS that, on finding a back edge, marked only the two
/// functions at its ends. In `a → b → c → a` it marked `a` and `c` and left
/// `b` out, and which two it marked depended on where the walk started, which
/// was `HashMap` order. So the inliner saw a different set of recursive
/// functions from run to run, and the same program compiled to different MIR
/// (#2168). Tarjan's algorithm gives every member of every cycle, whatever
/// the visiting order. Iterative, so a deep call chain can't overflow the stack.
fn find_recursive(callees: &HashMap<FuncId, HashSet<FuncId>>) -> HashSet<FuncId> {
    let mut names: Vec<FuncId> = callees.keys().copied().collect();
    names.sort_unstable();
    let id_of: HashMap<FuncId, usize> = names.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    let edges: Vec<Vec<usize>> = names
        .iter()
        .map(|n| {
            let mut out: Vec<usize> =
                callees[n].iter().filter_map(|c| id_of.get(c).copied()).collect();
            out.sort_unstable();
            out
        })
        .collect();

    const UNSEEN: usize = usize::MAX;
    let n = names.len();
    let mut index = vec![UNSEEN; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut next_index = 0usize;
    let mut recursive = HashSet::new();

    for root in 0..n {
        if index[root] != UNSEEN {
            continue;
        }
        // Each frame: the node and how many of its edges have been followed.
        let mut work: Vec<(usize, usize)> = vec![(root, 0)];
        index[root] = next_index;
        low[root] = next_index;
        next_index += 1;
        stack.push(root);
        on_stack[root] = true;

        while let Some(&mut (v, ref mut edge)) = work.last_mut() {
            if *edge < edges[v].len() {
                let w = edges[v][*edge];
                *edge += 1;
                if index[w] == UNSEEN {
                    index[w] = next_index;
                    low[w] = next_index;
                    next_index += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    work.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            work.pop();
            if let Some(&(parent, _)) = work.last() {
                low[parent] = low[parent].min(low[v]);
            }
            if low[v] == index[v] {
                let mut component = Vec::new();
                loop {
                    let w = stack.pop().expect("Tarjan stack holds the component");
                    on_stack[w] = false;
                    component.push(w);
                    if w == v {
                        break;
                    }
                }
                let cyclic = component.len() > 1 || edges[v].contains(&v);
                if cyclic {
                    recursive.extend(component.into_iter().map(|i| names[i]));
                }
            }
        }
    }

    recursive
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BlockId, FunctionRef, LocalId, MirBlock, MirLocal, MirOperand, MirStmt, MirStmtKind,
        MirTerminator, MirTerminatorKind, MirType,
    };

    fn make_func(name: &str, calls: &[&str]) -> MirFunction {
        let mut stmts = Vec::new();
        for callee in calls {
            stmts.push(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: FunctionRef::func(crate::fid(callee)),
                args: vec![],
            }));
        }
        MirFunction {
            id: crate::fid(name),
            name: name.to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![],
            ret_ty: MirType::Void,
            locals: vec![].into(),
            blocks: vec![MirBlock {
                id: BlockId(0),
                statements: stmts,
                terminator: MirTerminator::dummy(MirTerminatorKind::Return { value: None }),
            }],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        }
    }

    #[test]
    fn call_count_tracks_sites() {
        let fns = vec![
            make_func("main", &["helper", "helper", "utils"]),
            make_func("helper", &[]),
            make_func("utils", &[]),
        ];
        let cg = CallGraph::build(&fns);
        assert_eq!(cg.call_count.get(&crate::fid("helper")), Some(&2));
        assert_eq!(cg.call_count.get(&crate::fid("utils")), Some(&1));
        assert!(cg.called_once(crate::fid("utils")));
        assert!(!cg.called_once(crate::fid("helper")));
    }

    #[test]
    fn detects_direct_recursion() {
        let fns = vec![make_func("factorial", &["factorial"])];
        let cg = CallGraph::build(&fns);
        assert!(cg.is_recursive(crate::fid("factorial")));
    }

    #[test]
    fn detects_mutual_recursion() {
        let fns = vec![
            make_func("is_even", &["is_odd"]),
            make_func("is_odd", &["is_even"]),
        ];
        let cg = CallGraph::build(&fns);
        assert!(cg.is_recursive(crate::fid("is_even")));
        assert!(cg.is_recursive(crate::fid("is_odd")));
    }

    /// Every member of a longer cycle is recursive, wherever the walk starts,
    /// and a function the cycle calls out to isn't (#2168).
    #[test]
    fn every_member_of_a_three_cycle_is_recursive() {
        for order in [["a", "b", "c"], ["b", "c", "a"], ["c", "a", "b"]] {
            let calls = |n: &str| match n {
                "a" => vec!["b"],
                "b" => vec!["c", "leaf"],
                _ => vec!["a"],
            };
            let mut fns: Vec<MirFunction> = order.iter().map(|n| make_func(n, &calls(n))).collect();
            fns.push(make_func("leaf", &[]));
            let cg = CallGraph::build(&fns);
            for n in ["a", "b", "c"] {
                assert!(cg.is_recursive(crate::fid(n)), "{n} is on the cycle");
            }
            assert!(!cg.is_recursive(crate::fid("leaf")));
        }
    }

    #[test]
    fn non_recursive_not_flagged() {
        let fns = vec![
            make_func("main", &["helper"]),
            make_func("helper", &[]),
        ];
        let cg = CallGraph::build(&fns);
        assert!(!cg.is_recursive(crate::fid("main")));
        assert!(!cg.is_recursive(crate::fid("helper")));
    }

    #[test]
    fn statement_count() {
        let fns = vec![
            make_func("main", &["a", "b"]),
            make_func("a", &[]),
            make_func("b", &["a"]),
        ];
        let cg = CallGraph::build(&fns);
        assert_eq!(cg.statement_count(crate::fid("main")), 2);
        assert_eq!(cg.statement_count(crate::fid("a")), 0);
        assert_eq!(cg.statement_count(crate::fid("b")), 1);
    }

    #[test]
    fn extern_calls_ignored() {
        let mut fns = vec![make_func("main", &[])];
        // Manually add an extern call
        fns[0].blocks[0].statements.push(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::extern_c("puts".to_string()),
            args: vec![],
        }));
        let cg = CallGraph::build(&fns);
        assert_eq!(cg.call_count.get(&crate::fid("puts")), None);
    }
}
