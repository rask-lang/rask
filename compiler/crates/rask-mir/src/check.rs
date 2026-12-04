// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The ownership check on MIR (v0.8 part B, #2123).
//!
//! Runs on each function as lowering made it, before any pass: the locals
//! are still the program's variables and every statement still has the span
//! of the code it came from.
//!
//! The questions it answers so far:
//! - Is a variable read after its value was handed on? A value is handed on
//!   where it goes somewhere that keeps it: a `take` parameter, another
//!   variable, a field of an aggregate, the function's result. A value that
//!   is Copy never is; lowering lists the variables that aren't
//!   (`MirFunction::moving_locals`).
//! - Is a parameter the caller only lent handed on?
//! - Is a `mutate` parameter handed on and still empty when the function
//!   returns?

use std::collections::{BTreeMap, HashMap};

use rask_ast::ty::ParamMode;
use rask_ast::Span;

use crate::analysis::{cfg, uses};
use crate::operand::BinOp;
use crate::{BlockId, LocalId, MirFunction, MirOperand, MirRValue, MirStmtKind, MirTerminatorKind, MirType};

/// A variable read after its value was handed on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UseAfterMove {
    pub name: String,
    /// Where it was read.
    pub used: Span,
    /// Where the value was handed on.
    pub moved: Span,
    /// Handed on along some paths into the read, not all.
    pub maybe: bool,
}

/// One thing the check found wrong.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Finding {
    UseAfterMove(UseAfterMove),
    /// A parameter without `take` handed on: the caller still owns it.
    GaveAwayBorrowed { name: String, at: Span, declared_at: Span, is_mutate: bool, of_closure: bool },
    /// A parameter without `take` returned: the caller and the caller's
    /// caller would both hold it.
    ReturnedBorrowed { name: String, at: Span, declared_at: Span, is_mutate: bool, of_closure: bool },
    /// A `mutate` parameter handed on and not given a new value before a
    /// return, so the caller gets its variable back empty.
    MutateLeftEmpty { name: String, consumed_at: Span, declared_at: Span, maybe: bool },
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
    /// `a = p + 0` on a parameter reached by pointer: `a` is its slot.
    slot_of: HashMap<LocalId, LocalId>,
}

impl Frame<'_> {
    /// `l` as a parameter the program wrote, with its mode.
    fn declared(&self, l: LocalId) -> Option<(crate::DeclaredParam, ParamMode)> {
        let d = *self.func.declared_params.iter().find(|d| d.local == l)?;
        let i = self.func.params.iter().position(|p| p.id == l)?;
        Some((d, self.func.param_modes.get(i).copied().unwrap_or(ParamMode::Borrow)))
    }

    /// A `mutate` parameter that is passed as a pointer to the caller's
    /// slot (one that isn't an aggregate): reading it loads through the
    /// pointer, and giving it a new value stores through it.
    fn by_pointer(&self, l: LocalId) -> bool {
        matches!(self.declared(l), Some((_, ParamMode::Mutate)))
            && self.func.params.iter().any(|p| p.id == l && p.ty == MirType::Ptr)
    }

    /// The parameter whose slot `l` addresses, when it is one.
    fn slot(&self, l: LocalId) -> Option<LocalId> {
        if self.by_pointer(l) {
            return Some(l);
        }
        self.slot_of.get(&l).copied()
    }

    /// A by-pointer parameter the statement takes the value out of: the
    /// slot handed to `rask_field_take`, which leaves it empty.
    fn takes_slot(&self, kind: &MirStmtKind) -> Option<LocalId> {
        match kind {
            MirStmtKind::Call { func, args, .. } if func.name == crate::runtime_ops::FIELD_TAKE => {
                args.first().and_then(uses::operand_local).and_then(|a| self.slot(a)).and_then(|p| self.variable(p))
            }
            _ => None,
        }
    }

    /// A by-pointer parameter the statement writes a whole new value into,
    /// or releases what its slot holds just before that write.
    fn writes_slot(&self, kind: &MirStmtKind) -> Option<LocalId> {
        match kind {
            MirStmtKind::Store { addr, offset: 0, .. } | MirStmtKind::ReleaseSlot { addr, offset: 0, .. } => {
                self.slot(*addr)
            }
            _ => None,
        }
    }

    fn name_of(&self, l: LocalId) -> String {
        self.func.locals.iter().find(|x| x.id == l).and_then(|x| x.name.clone()).unwrap_or_default()
    }

    /// Hand `v` on at `at`. A parameter the caller only lent can't be; that
    /// is reported, and the value is taken as still there so its later reads
    /// aren't reported too.
    fn give(&self, v: LocalId, at: Span, state: &mut State, report: &mut impl FnMut(Finding)) {
        if let Some((d, ParamMode::Borrow)) = self.declared(v) {
            report(Finding::GaveAwayBorrowed {
                name: self.name_of(v),
                at,
                declared_at: d.at,
                is_mutate: false,
                of_closure: d.of_closure,
            });
            return;
        }
        state.insert(v, Gone::Moved(at));
    }

    /// Return `v`. A parameter the caller still owns can't be returned.
    fn give_back(&self, v: LocalId, at: Span, state: &mut State, report: &mut impl FnMut(Finding)) {
        if let Some((d, mode @ (ParamMode::Borrow | ParamMode::Mutate))) = self.declared(v) {
            report(Finding::ReturnedBorrowed {
                name: self.name_of(v),
                at,
                declared_at: d.at,
                is_mutate: mode == ParamMode::Mutate,
                of_closure: d.of_closure,
            });
            return;
        }
        state.insert(v, Gone::Moved(at));
    }

    /// At a return: each `mutate` parameter that is still empty.
    fn left_empty(&self, state: &State, report: &mut impl FnMut(Finding)) {
        for d in &self.func.declared_params {
            if !matches!(self.declared(d.local), Some((_, ParamMode::Mutate))) {
                continue;
            }
            if let Some(g) = state.get(&d.local) {
                report(Finding::MutateLeftEmpty {
                    name: self.name_of(d.local),
                    consumed_at: g.at(),
                    declared_at: d.at,
                    maybe: matches!(g, Gone::Maybe(_)),
                });
            }
        }
    }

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
            MirStmtKind::Call { .. } if self.takes_slot(kind).is_some() => self.takes_slot(kind).into_iter().collect(),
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

/// What the check finds wrong in one function.
pub fn check(func: &MirFunction, modes: &Modes) -> Vec<Finding> {
    if std::env::var("DBGCHK").is_ok_and(|n| n == func.name) { eprintln!("{}\nmoving {:?} declared {:?} modes {:?}", func, func.moving_locals, func.declared_params, func.param_modes); }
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
    let mut frame = Frame { func, modes, root, joins, slot_of: HashMap::new() };
    // A load through a by-pointer parameter (`t = p.0`) is that parameter's
    // value, and `a = p + 0` is its slot.
    for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
        let MirStmtKind::Assign { dst, rvalue } = &stmt.kind else { continue };
        match rvalue {
            MirRValue::Field { base: MirOperand::Local(p), byte_offset: Some(0), .. } if frame.by_pointer(*p) => {
                frame.root.insert(*dst, *p);
            }
            MirRValue::BinaryOp {
                op: BinOp::Add,
                left: MirOperand::Local(p),
                right: MirOperand::Constant(crate::MirConst::Int(0)),
            } if frame.by_pointer(*p) => {
                frame.slot_of.insert(*dst, *p);
            }
            _ => {}
        }
    }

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

    let mut found: Vec<Finding> = Vec::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut state = e.clone();
        run_block(&frame, bi, &mut state, &mut |f| {
            let dup = found.iter().any(|g| match (g, &f) {
                (Finding::UseAfterMove(a), Finding::UseAfterMove(b)) => a.name == b.name && a.moved == b.moved,
                (Finding::MutateLeftEmpty { consumed_at: a, .. }, Finding::MutateLeftEmpty { consumed_at: b, .. }) => a == b,
                _ => *g == f,
            });
            if !dup {
                found.push(f);
            }
        });
    }
    found.sort_by_key(|f| match f {
        Finding::UseAfterMove(u) => (u.used.start, u.moved.start),
        Finding::GaveAwayBorrowed { at, .. } | Finding::ReturnedBorrowed { at, .. } => (at.start, 0),
        Finding::MutateLeftEmpty { consumed_at, .. } => (consumed_at.start, 0),
    });
    found
}

fn run_block(frame: &Frame, bi: usize, state: &mut State, report: &mut impl FnMut(Finding)) {
    let block = &frame.func.blocks[bi];
    let read = |l: LocalId, at: Span, state: &State, report: &mut dyn FnMut(Finding)| {
        if let Some(v) = frame.variable(l) {
            if let Some(g) = state.get(&v) {
                report(Finding::UseAfterMove(UseAfterMove {
                    name: frame.name_of(v),
                    used: at,
                    moved: g.at(),
                    maybe: matches!(g, Gone::Maybe(_)),
                }));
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
        // Writing a new value into a by-pointer parameter's slot fills it.
        if let Some(p) = frame.writes_slot(&stmt.kind) {
            if let MirStmtKind::Store { value, .. } = &stmt.kind {
                if let Some(l) = uses::operand_local(value) {
                    read(l, stmt.span, state, report);
                }
                if let Some(v) = frame.op_variable(value) {
                    frame.give(v, stmt.span, state, report);
                }
            }
            if frame.variable(p).is_some() && matches!(stmt.kind, MirStmtKind::Store { .. }) {
                state.remove(&p);
            }
            continue;
        }
        if let Some(p) = frame.takes_slot(&stmt.kind) {
            read(p, stmt.span, state, report);
            frame.give(p, stmt.span, state, report);
            if let Some(d) = uses::stmt_def(stmt) {
                state.remove(&d);
            }
            continue;
        }
        // Arguments go left to right, so `both(v, v)` reads `v` after the
        // first position took it.
        if let MirStmtKind::Call { func, args, .. } = &stmt.kind {
            for (i, a) in args.iter().enumerate() {
                if let Some(l) = uses::operand_local(a) {
                    read(l, stmt.span, state, report);
                }
                if let Some(v) = frame.op_variable(a).filter(|_| frame.gives(func, i)) {
                    frame.give(v, stmt.span, state, report);
                }
            }
        } else {
            for l in uses::stmt_uses(stmt) {
                read(l, stmt.span, state, report);
            }
        }
        if let MirStmtKind::Assign { rvalue: MirRValue::Ref(l), .. } = &stmt.kind {
            read(*l, stmt.span, state, report);
        }
        for v in frame.moves(&stmt.kind) {
            frame.give(v, stmt.span, state, report);
        }
        if let Some(d) = uses::stmt_def(stmt) {
            if frame.func.moving_locals.contains(&d) {
                state.remove(&d);
            }
        }
    }
    for l in uses::terminator_uses(&block.terminator) {
        read(l, block.terminator.span, state, report);
    }
    if let MirTerminatorKind::Return { value } | MirTerminatorKind::CleanupReturn { value, .. } = &block.terminator.kind {
        if let Some(v) = value.as_ref().and_then(|op| frame.op_variable(op)) {
            frame.give_back(v, block.terminator.span, state, report);
        }
        frame.left_empty(state, report);
    }
}
