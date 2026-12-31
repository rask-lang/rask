// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Natural loop detection using dominator tree back-edge analysis.
//!
//! A back-edge B → H exists when H dominates B. The natural loop for
//! that back-edge is all blocks reachable backwards from B without
//! passing through H, plus H itself.

use std::collections::HashSet;

use crate::analysis::cfg;
use crate::analysis::dominators::DominatorTree;
use crate::{BlockId, MirFunction};

/// A natural loop in the CFG.
#[derive(Debug)]
pub struct NaturalLoop {
    /// Loop header — the target of the back-edge, dominates all loop blocks.
    pub header: BlockId,
    /// All blocks in the loop body (includes header).
    pub blocks: HashSet<BlockId>,
    /// Back-edges that form this loop: (tail → header).
    pub back_edges: Vec<(BlockId, BlockId)>,
}

/// Detect all natural loops in a function.
///
/// Finds back-edges (B → H where H dominates B), then computes the
/// natural loop body for each header by walking predecessors backwards.
pub fn detect_loops(func: &MirFunction, dom_tree: &DominatorTree) -> Vec<NaturalLoop> {
    let preds = cfg::predecessors(func);

    // Find back-edges: for each edge B → H, if H dominates B, it's a back-edge.
    let mut back_edges_by_header: std::collections::HashMap<BlockId, Vec<BlockId>> =
        std::collections::HashMap::new();

    for block in &func.blocks {
        for succ in cfg::successors(&block.terminator) {
            if dom_tree.dominates(succ, block.id) {
                back_edges_by_header
                    .entry(succ)
                    .or_default()
                    .push(block.id);
            }
        }
    }

    // Build natural loop for each header
    let mut loops = Vec::new();
    for (header, tails) in back_edges_by_header {
        let mut body = HashSet::new();
        body.insert(header);

        // Walk backwards from each tail, collecting loop body blocks
        let mut worklist: Vec<BlockId> = tails
            .iter()
            .filter(|&&t| t != header)
            .copied()
            .collect();

        while let Some(block) = worklist.pop() {
            if body.insert(block) {
                // Add predecessors to worklist
                if let Some(block_preds) = preds.get(&block) {
                    for &pred in block_preds {
                        if !body.contains(&pred) {
                            worklist.push(pred);
                        }
                    }
                }
            }
        }

        let back_edges = tails.iter().map(|&tail| (tail, header)).collect();
        loops.push(NaturalLoop {
            header,
            blocks: body,
            back_edges,
        });
    }

    loops
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::function::MirBlock;
    use crate::{MirTerminator, MirTerminatorKind, MirType, MirOperand, MirConst};

    fn block(n: u32) -> BlockId {
        BlockId(n)
    }

    fn make_fn(blocks: Vec<MirBlock>) -> MirFunction {
        MirFunction {
            id: crate::fid("test"),
            name: "test".to_string(),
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
            blocks,
            entry_block: block(0),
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

    fn term_goto(target: u32) -> MirTerminator {
        MirTerminator::dummy(MirTerminatorKind::Goto { target: block(target) })
    }

    fn term_branch(then_b: u32, else_b: u32) -> MirTerminator {
        MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Constant(MirConst::Bool(true)),
            then_block: block(then_b),
            else_block: block(else_b),
        })
    }

    fn term_ret() -> MirTerminator {
        MirTerminator::dummy(MirTerminatorKind::Return { value: None })
    }

    // Simple loop: 0 → 1 → {1, 2}
    #[test]
    fn simple_while_loop() {
        let func = make_fn(vec![
            MirBlock { id: block(0), statements: vec![], terminator: term_goto(1) },
            MirBlock { id: block(1), statements: vec![], terminator: term_branch(1, 2) },
            MirBlock { id: block(2), statements: vec![], terminator: term_ret() },
        ]);
        let dom = DominatorTree::build(&func);
        let loops = detect_loops(&func, &dom);
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].header, block(1));
        assert!(loops[0].blocks.contains(&block(1)));
        assert!(!loops[0].blocks.contains(&block(0)));
        assert!(!loops[0].blocks.contains(&block(2)));
    }

    // Loop with body: 0 → 1 → 2 → {1, 3}
    #[test]
    fn loop_with_body() {
        let func = make_fn(vec![
            MirBlock { id: block(0), statements: vec![], terminator: term_goto(1) },
            MirBlock { id: block(1), statements: vec![], terminator: term_goto(2) },
            MirBlock { id: block(2), statements: vec![], terminator: term_branch(1, 3) },
            MirBlock { id: block(3), statements: vec![], terminator: term_ret() },
        ]);
        let dom = DominatorTree::build(&func);
        let loops = detect_loops(&func, &dom);
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].header, block(1));
        assert!(loops[0].blocks.contains(&block(1)));
        assert!(loops[0].blocks.contains(&block(2)));
        assert!(!loops[0].blocks.contains(&block(0)));
        assert!(!loops[0].blocks.contains(&block(3)));
    }

    // No loops
    #[test]
    fn no_loops() {
        let func = make_fn(vec![
            MirBlock { id: block(0), statements: vec![], terminator: term_goto(1) },
            MirBlock { id: block(1), statements: vec![], terminator: term_ret() },
        ]);
        let dom = DominatorTree::build(&func);
        let loops = detect_loops(&func, &dom);
        assert!(loops.is_empty());
    }

    // Irreducible: entry branches straight into both sides of a 1<->2 cycle,
    // so neither block dominates the other and there's no single back edge
    // (H dominates B) to find. Dominator-based natural loops miss this cycle
    // entirely — see dataflow::widening_points for the RPO-based check that
    // catches it anyway, which the interval solver's convergence relies on.
    #[test]
    fn irreducible_cycle_has_no_natural_loop() {
        let func = make_fn(vec![
            MirBlock { id: block(0), statements: vec![], terminator: term_branch(1, 2) },
            MirBlock { id: block(1), statements: vec![], terminator: term_goto(2) },
            MirBlock { id: block(2), statements: vec![], terminator: term_goto(1) },
        ]);
        let dom = DominatorTree::build(&func);
        let loops = detect_loops(&func, &dom);
        assert!(loops.is_empty(), "dominance-based detection can't see an irreducible cycle");
    }

    // Nested loops: 0 → 1 → 2 → {2, 1, 3}
    #[test]
    fn nested_loops() {
        let func = make_fn(vec![
            MirBlock { id: block(0), statements: vec![], terminator: term_goto(1) },
            MirBlock { id: block(1), statements: vec![], terminator: term_goto(2) },
            MirBlock {
                id: block(2),
                statements: vec![],
                terminator: MirTerminator::dummy(MirTerminatorKind::Switch {
                    value: MirOperand::Constant(MirConst::Int(0)),
                    cases: vec![(0, block(2)), (1, block(1))],
                    default: block(3),
                }),
            },
            MirBlock { id: block(3), statements: vec![], terminator: term_ret() },
        ]);
        let dom = DominatorTree::build(&func);
        let loops = detect_loops(&func, &dom);
        // Two loops: inner (header=2, body={2}) and outer (header=1, body={1,2})
        assert_eq!(loops.len(), 2);
        let headers: HashSet<BlockId> = loops.iter().map(|l| l.header).collect();
        assert!(headers.contains(&block(1)));
        assert!(headers.contains(&block(2)));
    }
}
