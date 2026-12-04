// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The ownership check on MIR (v0.8 part B, #2123).
//!
//! Runs on each function as lowering made it, before any pass: the locals
//! are still the program's variables and every statement still has the span
//! of the code it came from.
//!
//! So far it answers one question: is a variable read after its value was
//! handed on? A value is handed on where it goes somewhere that keeps it: a
//! `take` parameter, another variable, a field of an aggregate, the
//! function's result. A value that is Copy never is; lowering lists the
//! variables that aren't (`MirFunction::moving_locals`).

use std::collections::{BTreeMap, HashMap};

use rask_ast::ty::ParamMode;
use rask_ast::Span;

use crate::analysis::{cfg, uses};
use crate::operand::BinOp;
use crate::{BlockId, LocalId, MirFunction, MirOperand, MirRValue, MirStmtKind, MirTerminatorKind, MirType};

/// A variable read after its value was handed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseAfterMove {
    pub name: String,
    /// Where it was read.
    pub used: Span,
    /// Where the value was handed on.
    pub moved: Span,
    /// Handed on along some paths into the read, not all.
    pub maybe: bool,
}

/// Each function's declared parameter modes, by name: what a call hands on.
pub type Modes = HashMap<String, Vec<ParamMode>>;

pub fn modes_of(fns: &[MirFunction]) -> Modes {
    fns.iter().map(|f| (f.name.clone(), f.param_modes.clone())).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gone {
    /// Handed on along every path here.
    Moved(Span),
    /// Handed on along some paths here.
    Maybe(Span),
}

impl Gone {
    fn at(self) -> Span {
        match self {
            Gone::Moved(s) | Gone::Maybe(s) => s,
        }
    }
}

/// Which variables are empty at a point. A variable not listed holds its value.
type State = BTreeMap<LocalId, Gone>;

fn join(into: &mut State, from: &State) -> bool {
    let mut changed = false;
    for (l, g) in into.iter_mut() {
        if !from.contains_key(l) && matches!(g, Gone::Moved(_)) {
            *g = Gone::Maybe(g.at());
            changed = true;
        }
    }
    for (l, g) in from {
        match into.get(l).copied() {
            None => {
                into.insert(*l, Gone::Maybe(g.at()));
                changed = true;
            }
            Some(Gone::Moved(at)) if matches!(g, Gone::Maybe(_)) => {
                into.insert(*l, Gone::Maybe(at));
                changed = true;
            }
            _ => {}
        }
    }
    changed
}

struct Frame<'a> {
    func: &'a MirFunction,
    modes: &'a Modes,
    /// A temporary lowering made to hold a variable's value or address,
    /// mapped to that variable.
    root: HashMap<LocalId, LocalId>,
    /// Temporaries assigned more than once: an `if` or `match` result.
    joins: std::collections::HashSet<LocalId>,
}

impl Frame<'_> {
    fn variable(&self, l: LocalId) -> Option<LocalId> {
        let r = self.root.get(&l).copied().unwrap_or(l);
        self.func.moving_locals.contains(&r).then_some(r)
    }

    fn op_variable(&self, op: &MirOperand) -> Option<LocalId> {
        uses::operand_local(op).and_then(|l| self.variable(l))
    }

    /// Whether assigning a variable to `l` hands it on: `l` is a program
    /// variable or an `if`/`match` result.
    fn keeps(&self, l: LocalId) -> bool {
        self.joins.contains(&l)
            || self.func.locals.iter().any(|x| x.id == l && x.name.is_some())
    }

    /// Whether the call keeps argument `i`.
    fn gives(&self, func: &crate::FunctionRef, i: usize) -> bool {
        if func.shape.is_some() {
            if i == 0 && func.consumes_receiver() {
                return true;
            }
            if i == 0 && func.borrows_receiver() {
                return false;
            }
            return func.gives(i);
        }
        self.modes.get(&func.name).is_some_and(|m| m.get(i) == Some(&ParamMode::Take))
    }

    /// The variables one statement hands on.
    fn moves(&self, kind: &MirStmtKind) -> Vec<LocalId> {
        match kind {
            MirStmtKind::Call { func, args, .. } => args
                .iter()
                .enumerate()
                .filter(|(i, _)| self.gives(func, *i))
                .filter_map(|(_, a)| self.op_variable(a))
                .collect(),
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(op) } if self.keeps(*dst) => {
                self.op_variable(op).filter(|v| v != dst).into_iter().collect()
            }
            MirStmtKind::InterfaceCall { interface_object, takes_receiver: true, .. } => {
                self.variable(*interface_object).into_iter().collect()
            }
            MirStmtKind::Assign { rvalue: MirRValue::WrapSome(op), .. } => self.op_variable(op).into_iter().collect(),
            MirStmtKind::Store { value, .. } => self.op_variable(value).into_iter().collect(),
            // A closure that keeps its own copy of a capture (`own`, `spawn`,
            // one that escapes) takes it; the free pass reads the same flags.
            MirStmtKind::ClosureCreate { captures, .. } => captures
                .iter()
                .filter(|c| !c.by_ref && c.owns.is_some() && !c.lent)
                .filter_map(|c| self.variable(c.local_id))
                .collect(),
            _ => Vec::new(),
        }
    }
}

impl Frame<'_> {
    /// `p = v + offset` on an aggregate variable: the address of a slot in
    /// it. Lowering takes one to keep a link's edge records in step with a
    /// store into the slot, `t = Tree(at: a, …)` after `t` was given away
    /// among them; taking an address reads nothing of the value.
    fn takes_address(&self, kind: &MirStmtKind) -> bool {
        let MirStmtKind::Assign {
            rvalue: MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(v), .. },
            ..
        } = kind
        else {
            return false;
        };
        self.func.locals.iter().any(|x| {
            x.id == *v
                && matches!(
                    x.ty,
                    MirType::Struct(_) | MirType::Tuple(_) | MirType::Array { .. } | MirType::Enum(_)
                        | MirType::Option(_) | MirType::Result { .. }
                )
        })
    }

    fn reach(&self, index: &HashMap<BlockId, usize>, from: BlockId) -> std::collections::HashSet<BlockId> {
        let mut seen = std::collections::HashSet::from([from]);
        let mut stack = vec![from];
        while let Some(b) = stack.pop() {
            let Some(&bi) = index.get(&b) else { continue };
            for s in cfg::successors(&self.func.blocks[bi].terminator) {
                if seen.insert(s) {
                    stack.push(s);
                }
            }
        }
        seen
    }

    /// Whether any variable the `blocks` hand on is already gone.
    fn consumes_gone(&self, index: &HashMap<BlockId, usize>, blocks: &std::collections::HashSet<BlockId>, state: &State) -> bool {
        blocks.iter().filter_map(|b| index.get(b)).any(|&bi| {
            self.func.blocks[bi].statements.iter().flat_map(|s| self.moves(&s.kind)).any(|v| state.contains_key(&v))
        })
    }

    /// Whether the edge into an `ensure` body is never taken: what the body
    /// consumes was already given away, which cancels it
    /// (`ctrl.ensure/C6`). Consumed on only some paths is `C4`'s error, not
    /// a read after a move, so that edge isn't followed either.
    ///
    /// A body is entered two ways. An early exit's `cleanup_return` jumps to
    /// it, and the body ends in `unreachable`. The end of the scope runs a
    /// copy of it in line, behind `if rask_resource_is_consumed(flag)` when
    /// lowering gave the ensure a flag: the body is what the `else` side
    /// reaches and the `then` side doesn't.
    fn cancelled(&self, index: &HashMap<BlockId, usize>, bi: usize, to: BlockId, state: &State) -> bool {
        let block = &self.func.blocks[bi];
        match &block.terminator.kind {
            MirTerminatorKind::CleanupReturn { .. } => self.consumes_gone(index, &self.reach(index, to), state),
            MirTerminatorKind::Branch { cond: MirOperand::Local(c), then_block, else_block } if to == *else_block => {
                let asks_flag = block.statements.iter().any(|s| {
                    matches!(&s.kind, MirStmtKind::Call { dst: Some(d), func, .. }
                        if d == c && func.name == crate::RESOURCE_IS_CONSUMED)
                });
                if !asks_flag {
                    return false;
                }
                let skip = self.reach(index, *then_block);
                let body = self.reach(index, to).into_iter().filter(|b| !skip.contains(b)).collect();
                self.consumes_gone(index, &body, state)
            }
            _ => false,
        }
    }
}

/// Variables read after their value was handed on, in one function.
pub fn use_after_move(func: &MirFunction, modes: &Modes) -> Vec<UseAfterMove> {
    if func.moving_locals.is_empty() || func.blocks.is_empty() {
        return Vec::new();
    }
    // How often each local is assigned. A temporary assigned once holds
    // the value it was given; one assigned on each branch of an `if` or
    // `match` is where the branches leave the expression's value, so what
    // goes into it is handed on.
    let mut defs: HashMap<LocalId, usize> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
        if let Some(d) = uses::stmt_def(stmt) {
            *defs.entry(d).or_default() += 1;
        }
    }
    let joins: std::collections::HashSet<LocalId> =
        defs.iter().filter(|(_, n)| **n > 1).map(|(l, _)| *l).collect();
    let mut root = HashMap::new();
    let named = |l: LocalId| func.locals.iter().any(|x| x.id == l && x.name.is_some()) || joins.contains(&l);
    loop {
        let mut grew = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            let MirStmtKind::Assign { dst, rvalue } = &stmt.kind else { continue };
            if named(*dst) || root.contains_key(dst) {
                continue;
            }
            let src = match rvalue {
                MirRValue::Use(MirOperand::Local(s)) | MirRValue::Ref(s) => *s,
                _ => continue,
            };
            let r = root.get(&src).copied().unwrap_or(src);
            if func.moving_locals.contains(&r) {
                root.insert(*dst, r);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let frame = Frame { func, modes, root, joins };

    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut entry: Vec<Option<State>> = vec![None; func.blocks.len()];
    entry[index[&func.entry_block]] = Some(State::new());
    let mut work = vec![func.entry_block];
    while let Some(b) = work.pop() {
        let bi = index[&b];
        let mut state = entry[bi].clone().unwrap_or_default();
        run_block(&frame, bi, &mut state, &mut |_| {});
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            if frame.cancelled(&index, bi, s, &state) {
                continue;
            }
            let changed = match &mut entry[si] {
                Some(e) => join(e, &state),
                slot @ None => {
                    *slot = Some(state.clone());
                    true
                }
            };
            if changed && !work.contains(&s) {
                work.push(s);
            }
        }
    }

    let mut found: Vec<UseAfterMove> = Vec::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut state = e.clone();
        run_block(&frame, bi, &mut state, &mut |u| {
            if !found.iter().any(|f| f.name == u.name && f.moved == u.moved) {
                found.push(u);
            }
        });
    }
    found.sort_by_key(|f| (f.used.start, f.moved.start));
    found
}

fn run_block(frame: &Frame, bi: usize, state: &mut State, report: &mut impl FnMut(UseAfterMove)) {
    let block = &frame.func.blocks[bi];
    let name_of = |l: LocalId| {
        frame.func.locals.iter().find(|x| x.id == l).and_then(|x| x.name.clone()).unwrap_or_default()
    };
    let mut read = |l: LocalId, at: Span, state: &State| {
        if let Some(v) = frame.variable(l) {
            if let Some(g) = state.get(&v) {
                report(UseAfterMove {
                    name: name_of(v),
                    used: at,
                    moved: g.at(),
                    maybe: matches!(g, Gone::Maybe(_)),
                });
            }
        }
    };
    for stmt in &block.statements {
        // Clearing a variable's storage starts writing a whole new value
        // into it (`a = b` on an aggregate): a fresh definition, not a read.
        if let MirStmtKind::ZeroAggregate { local } = &stmt.kind {
            if let Some(v) = frame.variable(*local) {
                state.remove(&v);
                continue;
            }
        }
        // Dropping the panic hook only forgets the addresses it held.
        if frame.takes_address(&stmt.kind) || matches!(stmt.kind, MirStmtKind::EnsureHookPop { .. }) {
            continue;
        }
        // Arguments go left to right, so `both(v, v)` reads `v` after the
        // first position took it.
        if let MirStmtKind::Call { func, args, .. } = &stmt.kind {
            for (i, a) in args.iter().enumerate() {
                if let Some(l) = uses::operand_local(a) {
                    read(l, stmt.span, state);
                }
                if let Some(v) = frame.op_variable(a).filter(|_| frame.gives(func, i)) {
                    state.insert(v, Gone::Moved(stmt.span));
                }
            }
        } else {
            for l in uses::stmt_uses(stmt) {
                read(l, stmt.span, state);
            }
        }
        if let MirStmtKind::Assign { rvalue: MirRValue::Ref(l), .. } = &stmt.kind {
            read(*l, stmt.span, state);
        }
        for v in frame.moves(&stmt.kind) {
            state.insert(v, Gone::Moved(stmt.span));
        }
        if let Some(d) = uses::stmt_def(stmt) {
            if frame.func.moving_locals.contains(&d) {
                state.remove(&d);
            }
        }
    }
    for l in uses::terminator_uses(&block.terminator) {
        read(l, block.terminator.span, state);
    }
    if let MirTerminatorKind::Return { value: Some(op) } | MirTerminatorKind::CleanupReturn { value: Some(op), .. } =
        &block.terminator.kind
    {
        if let Some(v) = frame.op_variable(op) {
            state.insert(v, Gone::Moved(block.terminator.span));
        }
    }
}
