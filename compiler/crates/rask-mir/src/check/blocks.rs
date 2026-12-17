// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Heap blocks as places of their own.
//!
//! `h.b.c` with `b: Heap<Holder>` lives in the block `h.b` points at, not in
//! `h`. Reading it loads the pointer out of `h` and reads at an offset from
//! that; writing it does the same with a different temporary. Walking either
//! back to `h` and adding the offsets up names bytes past the end of `h`,
//! so a part moved out of `h.b.c` and the write that refills it never met.
//!
//! Each pointer word a block is reached through gets an id here, minted
//! above every real local, so both sides name the same block: the block
//! behind the word at byte 8 of `h` is one id however many times the word is
//! loaded.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::operand::BinOp;
use crate::{LocalId, MirConst, MirFunction, MirOperand, MirRValue, MirStmtKind, MirType};

/// Ids start here; no function has this many locals.
const FIRST: u32 = 1 << 30;

pub(super) struct Blocks<'a> {
    func: &'a MirFunction,
    def: &'a dyn Fn(LocalId) -> Option<&'a MirStmtKind>,
    /// A temporary copy of a value is that value.
    copied_from: &'a dyn Fn(LocalId) -> Option<LocalId>,
    /// The block behind the pointer word at `(holder, offset)`.
    ids: RefCell<HashMap<(LocalId, u32), LocalId>>,
}

impl<'a> Blocks<'a> {
    pub(super) fn new(
        func: &'a MirFunction,
        def: &'a dyn Fn(LocalId) -> Option<&'a MirStmtKind>,
        copied_from: &'a dyn Fn(LocalId) -> Option<LocalId>,
    ) -> Self {
        Blocks { func, def, copied_from, ids: RefCell::new(HashMap::new()) }
    }

    fn block(&self, word: (LocalId, u32)) -> LocalId {
        let mut ids = self.ids.borrow_mut();
        let next = LocalId(FIRST + ids.len() as u32);
        *ids.entry(word).or_insert(next)
    }

    /// The block `p` points at, when `p` is a pointer loaded out of a place:
    /// `p = *a`, or `p = v.b` for a `Heap` field `b`.
    pub(super) fn behind(&self, p: LocalId) -> Option<LocalId> {
        let word = match (self.def)(p)? {
            MirStmtKind::Assign { rvalue: MirRValue::Deref(MirOperand::Local(a)), .. } => self.address(*a, 0),
            MirStmtKind::Assign {
                rvalue: MirRValue::Field { base: MirOperand::Local(b), byte_offset: Some(o), .. }, ..
            } if matches!(self.func.local_ty(p), Some(MirType::Ptr | MirType::Heap(_))) => self.value(*b, *o),
            _ => return None,
        };
        Some(self.block(word))
    }

    /// Where an address points: the variable or block, and the offset in it.
    /// Through `t = a + 8` steps and temporary copies.
    pub(super) fn address(&self, addr: LocalId, offset: u32) -> (LocalId, u32) {
        let (mut cur, mut start) = (addr, offset);
        for _ in 0..64 {
            match (self.def)(cur) {
                Some(MirStmtKind::Assign {
                    rvalue:
                        MirRValue::BinaryOp {
                            op: BinOp::Add,
                            left: MirOperand::Local(b),
                            right: MirOperand::Constant(MirConst::Int(n)),
                        },
                    ..
                }) => {
                    start += *n as u32;
                    cur = *b;
                }
                _ => match (self.copied_from)(cur) {
                    Some(b) => cur = b,
                    None => break,
                },
            }
        }
        (self.behind(cur).unwrap_or(cur), start)
    }

    /// Where the bytes of a value read out at `offset` of `v` live: down a
    /// chain of field reads, into a block where one of them is a pointer.
    fn value(&self, v: LocalId, offset: u32) -> (LocalId, u32) {
        let (mut cur, mut start) = (v, offset);
        for _ in 0..64 {
            if let Some(b) = self.behind(cur) {
                return (b, start);
            }
            match (self.def)(cur) {
                Some(MirStmtKind::Assign {
                    rvalue: MirRValue::Field { base: MirOperand::Local(b), byte_offset: Some(o), .. }, ..
                }) => {
                    start += *o;
                    cur = *b;
                }
                _ => match (self.copied_from)(cur) {
                    Some(b) => cur = b,
                    None => break,
                },
            }
        }
        (cur, start)
    }

    /// Blocks reached through a pointer word in `lo..hi` of `v`, and the
    /// blocks behind those: overwriting the word puts a new block there.
    pub(super) fn under(&self, v: LocalId, lo: u32, hi: u32) -> Vec<LocalId> {
        let ids = self.ids.borrow();
        let mut out: Vec<LocalId> =
            ids.iter().filter(|((h, at), _)| *h == v && lo <= *at && *at < hi).map(|(_, b)| *b).collect();
        let mut i = 0;
        while i < out.len() {
            let parent = out[i];
            out.extend(ids.iter().filter(|((h, _), _)| *h == parent).map(|(_, b)| *b));
            i += 1;
        }
        out
    }
}
