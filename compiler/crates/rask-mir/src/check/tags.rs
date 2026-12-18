// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! What a branch proves about a tag. `if s.c == none { here }` and the
//! `none` arm of `match s.c` both reach `here` only when `tag(s.c)` is the
//! `none` tag; the checks that care whether a place holds anything read it
//! off the edge.

use crate::operand::{BinOp, UnaryOp};
use crate::{BlockId, LocalId, MirConst, MirFunction, MirOperand, MirRValue, MirStmtKind, MirTerminatorKind, MirType};

/// `(t, k)` when the edge from `term` to `succ` is taken only while
/// `t = tag(x)` holds `k`. `def_of` gives the one statement defining a
/// local, when there is just one.
pub(super) fn edge_tag<'f>(
    func: &MirFunction,
    def_of: &dyn Fn(LocalId) -> Option<&'f MirStmtKind>,
    term: &MirTerminatorKind,
    succ: BlockId,
) -> Option<(LocalId, u64)> {
    match term {
        MirTerminatorKind::Branch { cond: MirOperand::Local(c), then_block, else_block } => {
            // Back to `tag(x) == k` through copies, flipping on `!`:
            // `o != none` is `!(tag(o) == 1)`.
            let (mut cond, mut flipped) = (*c, false);
            let (op, t, k) = loop {
                match def_of(cond)? {
                    MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(x)), .. } => cond = *x,
                    MirStmtKind::Assign { rvalue: MirRValue::UnaryOp { op: UnaryOp::Not, operand: MirOperand::Local(x) }, .. } => {
                        cond = *x;
                        flipped = !flipped;
                    }
                    // `tag(x) == k`, or `k == tag(x)` for `none == s.c`.
                    MirStmtKind::Assign {
                        rvalue:
                            MirRValue::BinaryOp { op, left: MirOperand::Local(t), right: MirOperand::Constant(MirConst::Int(k)) }
                            | MirRValue::BinaryOp { op, left: MirOperand::Constant(MirConst::Int(k)), right: MirOperand::Local(t) },
                        ..
                    } => break (*op, *t, *k as u64),
                    _ => return None,
                }
            };
            let (yes, no) = if flipped { (else_block, then_block) } else { (then_block, else_block) };
            if yes == no {
                return None;
            }
            let equal = match op {
                BinOp::Eq => succ == *yes,
                BinOp::Ne => succ == *no,
                _ => return None,
            };
            // An optional has two tags, so not `some` is `none`:
            // `if s.c? { } else { here }`.
            let optional = matches!(
                def_of(t),
                Some(MirStmtKind::Assign { rvalue: MirRValue::EnumTag { value: MirOperand::Local(x) }, .. })
                    if matches!(func.local_ty(*x), Some(MirType::Option(_)))
            );
            match (equal, optional) {
                (true, _) => Some((t, k)),
                (false, true) if k <= 1 => Some((t, 1 - k)),
                (false, _) => None,
            }
        }
        MirTerminatorKind::Switch { value: MirOperand::Local(t), cases, default } => {
            if succ == *default {
                return None;
            }
            let mut ks = cases.iter().filter(|(_, b)| *b == succ).map(|(k, _)| *k);
            let k = ks.next()?;
            if ks.next().is_some() {
                return None;
            }
            Some((*t, k))
        }
        _ => None,
    }
}

/// The value `t = tag(x)` read the tag of.
pub(super) fn tagged<'f>(def_of: &dyn Fn(LocalId) -> Option<&'f MirStmtKind>, t: LocalId) -> Option<LocalId> {
    match def_of(t)? {
        MirStmtKind::Assign { rvalue: MirRValue::EnumTag { value: MirOperand::Local(x) }, .. } => Some(*x),
        _ => None,
    }
}
