// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Match expression lowering: enum/tagged dispatch, string match, tuple match.

use crate::FieldAccess;
use super::{LoweringError, MirLowerer, TypedOperand};

/// A struct pattern's field, read out of the matched value: where it was put,
/// what it is lowered as, what the checker calls it, and the pattern for it.
struct FieldRead<'p> {
    local: crate::LocalId,
    ty: MirType,
    checked: Type,
    pattern: &'p Pattern,
}
use crate::{
    operand::MirConst, BlockId, FunctionRef, MirOperand, MirRValue, MirStmt,
    MirStmtKind, MirTerminator, MirTerminatorKind, MirType,
};
use rask_ast::expr::{Expr, ExprKind, Pattern};
use rask_types::Type;
use rask_ast::ty::TypeExpr;

/// Walk a pattern to see if it contains a range pattern anywhere.
fn contains_range_pattern(pattern: &rask_ast::expr::Pattern) -> bool {
    use rask_ast::expr::PatternKind;
    match &pattern.kind {
        PatternKind::Range { .. } => true,
        PatternKind::Or(pats) => pats.iter().any(contains_range_pattern),
        _ => false,
    }
}

/// One row of an enum `match`: a single alternative of an arm's pattern, and
/// the block the switch sends its tag to.
struct EnumRow {
    arm: usize,
    pat: Pattern,
    entry: BlockId,
}

/// Does `pattern` hold an or-pattern anywhere?
pub(super) fn contains_or(pattern: &Pattern) -> bool {
    use rask_ast::expr::PatternKind;
    match &pattern.kind {
        PatternKind::Or(_) => true,
        PatternKind::Constructor { fields, .. } | PatternKind::Tuple(fields) => fields.iter().any(contains_or),
        PatternKind::Struct { fields, .. } => fields.iter().any(|(_, _, p)| contains_or(p)),
        _ => false,
    }
}

/// Every way to pick one expansion of each part.
fn product(parts: Vec<Vec<Pattern>>) -> Vec<Vec<Pattern>> {
    parts.into_iter().fold(vec![Vec::new()], |acc, options| {
        acc.iter()
            .flat_map(|prefix| {
                options.iter().map(move |o| {
                    let mut next = prefix.clone();
                    next.push(o.clone());
                    next
                })
            })
            .collect()
    })
}

/// The patterns an or-pattern stands for, with no or-pattern left in them:
/// `Inner(Blue | Red)` is `Inner(Blue)` and `Inner(Red)`, `(A | B, C | D)` is
/// four tuples. A pattern with none comes back as itself.
///
/// Each alternative then lowers like an arm of its own, with its tests and
/// bindings in place, and the alternatives of one arm share its body.
pub(super) fn expand_or(pattern: &Pattern) -> Vec<Pattern> {
    use rask_ast::expr::PatternKind;
    if !contains_or(pattern) {
        return vec![pattern.clone()];
    }
    let rebuilt = |kind: PatternKind| Pattern::new(pattern.id, kind, pattern.span);
    match &pattern.kind {
        PatternKind::Or(alts) => alts.iter().flat_map(expand_or).collect(),
        PatternKind::Constructor { name, fields, as_type, .. } => product(fields.iter().map(expand_or).collect())
            .into_iter()
            .map(|fields| rebuilt(PatternKind::Constructor { name: name.clone(), fields, as_type: as_type.clone(), name_span: rask_ast::Span::new(0, 0) }))
            .collect(),
        PatternKind::Tuple(fields) => product(fields.iter().map(expand_or).collect())
            .into_iter()
            .map(|fields| rebuilt(PatternKind::Tuple(fields)))
            .collect(),
        PatternKind::Struct { name, fields, rest, name_span } => {
            product(fields.iter().map(|(_, _, p)| expand_or(p)).collect())
                .into_iter()
                .map(|pats| {
                    let fields = fields.iter().zip(pats).map(|((n, at, _), p)| (n.clone(), *at, p)).collect();
                    rebuilt(PatternKind::Struct { name: name.clone(), fields, rest: *rest, name_span: *name_span })
                })
                .collect()
        }
        _ => vec![pattern.clone()],
    }
}

/// Switch cases with each tag kept once, for the first arm that named it.
/// Two arms naming one variant (the first guarded) both list its tag, and
/// arms are tried in order.
fn first_per_tag(cases: impl Iterator<Item = (u64, BlockId)>) -> Vec<(u64, BlockId)> {
    let mut seen = std::collections::HashSet::new();
    cases.filter(|(t, _)| seen.insert(*t)).collect()
}

/// What `bind_enum_row` reads out of a variant row: the fields a nested
/// pattern still has to test, and the assignments that bind the row's plain
/// names, held back until every test has passed.
#[derive(Default)]
struct RowParts {
    field_tests: Vec<(MirOperand, MirType, Option<rask_types::Type>, Pattern)>,
    bindings: Vec<MirStmt>,
}

/// Flatten an Or pattern into its alternatives. Non-Or patterns return themselves.
fn flatten_pattern_alternatives(pattern: &rask_ast::expr::Pattern) -> Vec<&rask_ast::expr::Pattern> {
    use rask_ast::expr::PatternKind;
    match &pattern.kind {
        PatternKind::Or(pats) => pats.iter().collect(),
        _ => vec![pattern],
    }
}

impl<'a> MirLowerer<'a> {

    /// Where a match goes when no arm took the value: a panic, as on the
    /// interpreter (R0011). The checker proves most matches cover everything,
    /// but a guarded arm can still fail with nothing after it. This used to be
    /// the merge block, which read a result no arm had written, and an owned
    /// result arriving there from one path and garbage from another left the
    /// release pass unable to say who held it (text_editor's undo leaked).
    fn no_arm_matched_block(&mut self) -> BlockId {
        let here = self.builder.current_block();
        let block = self.builder.create_block();
        self.builder.switch_to_block(block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::native("panic".to_string()),
            args: vec![MirOperand::Constant(MirConst::String("no matching arm in match".to_string()))],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
        self.builder.switch_to_block(here);
        block
    }

    /// A value that can fail *and* be absent — `T? or E` — carries an error
    /// tag around an option tag. Nothing else in MIR nests two wrappers.
    pub(super) fn is_flat_two_layer(ty: &MirType) -> bool {
        match ty {
            MirType::Result { ok, err } => {
                !matches!(**err, MirType::Void)
                    && matches!(**ok, MirType::Option(_))
            }
            _ => false,
        }
    }

    /// Which leaf of a flat `T? or E` a pattern name picks: 0 the payload,
    /// 1 `none`, 2 the error. Same numbering `emit_flat_leaf` computes.
    pub(super) fn flat_leaf_of(&self, pat: &Pattern, name: &str, ty: &MirType) -> Result<u64, LoweringError> {
        Ok(if name == "none" {
            1
        } else if self.pattern_is_err_side(pat, name, ty)? {
            2
        } else {
            0
        })
    }

    /// Flatten a `T? or E` into the leaf it holds, as `flat_leaf_of` numbers
    /// them. Also hands back the inner `T?`, which is where the payload reads
    /// from: it sits inline in the result's payload slot, so what's wanted is
    /// its address. Loading a word there would hand back the option's tag and
    /// the next read would dereference it.
    pub(super) fn emit_flat_leaf(
        &mut self,
        value: &MirOperand,
        inner_opt_ty: &MirType,
    ) -> (crate::LocalId, crate::LocalId) {
        let inner_local = self.builder.alloc_temp(inner_opt_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: inner_local,
            rvalue: self.payload_field(value.clone(), &MirType::Result { ok: Box::new(inner_opt_ty.clone()), err: Box::new(MirType::Void) }, inner_opt_ty),
        }));

        // The inner tag is only read on the success side. On the error side
        // those bytes belong to the error.
        let leaf = self.builder.alloc_temp(MirType::U8);
        let outer_tag = self.emit_option_tag(value, None);
        let err_blk = self.builder.create_block();
        let ok_blk = self.builder.create_block();
        let done_blk = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(outer_tag),
            then_block: err_blk,
            else_block: ok_blk,
        }));
        self.builder.switch_to_block(err_blk);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: leaf,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(2))),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done_blk }));
        self.builder.switch_to_block(ok_blk);
        let inner_tag = self.emit_option_tag(&MirOperand::Local(inner_local), None);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: leaf,
            rvalue: MirRValue::Use(MirOperand::Local(inner_tag)),
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: done_blk }));
        self.builder.switch_to_block(done_blk);
        (inner_local, leaf)
    }

    /// `match` on a `T or E` whose arms reach past the plain ok/err split:
    /// an ordered chain, one `is` test per arm.
    ///
    /// Two shapes need it. A flat `T? or E`'s leaves (`T`, `none`, `E`) sit
    /// behind two tags. And an arm naming a union member or a variant, of
    /// either side's enum or of one member of a union error side, is two or
    /// three tags deep. `value is <pattern>` already reads each of those and
    /// knows where its payload binds from, so going through that same test
    /// means `match` and `is` can't disagree. A switch on one flattened
    /// discriminant gave every error arm the same case, so
    /// `MyErr.Bad(m) => …, MyErr.Worse => …` both landed in the first, and
    /// `m` was never bound.
    fn lower_result_chain_match(
        &mut self,
        scrutinee: &Expr,
        scrutinee_op: MirOperand,
        scrutinee_ty: MirType,
        arms: &[rask_ast::expr::MatchArm],
        is_stmt: bool,
    ) -> Result<TypedOperand, LoweringError> {
        use rask_ast::expr::PatternKind;

        // A flat value's error leaf binds the error; its payload leaf binds
        // out of the inner option, which the test hands back.
        let flat_err_ty = match &scrutinee_ty {
            MirType::Result { err, .. } if Self::is_flat_two_layer(&scrutinee_ty) => Some((**err).clone()),
            _ => None,
        };
        let no_match = self.no_arm_matched_block();
        let merge_block = self.builder.create_block();
        let mut result_ty: Option<MirType> = None;
        let result_local = self.match_result_slot(is_stmt);

        for (i, arm) in arms.iter().enumerate() {
            let next = self.builder.create_block();
            let arm_block = self.builder.create_block();
            let catch_all = match &arm.pattern.kind {
                PatternKind::Wildcard => true,
                PatternKind::Ident(_) => self.pattern_binds(&arm.pattern),
                _ => false,
            };
            let test = if catch_all {
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: arm_block }));
                None
            } else if contains_or(&arm.pattern) {
                // One test per alternative. Each alternative that passes
                // binds its own names in a block of its own, copies them into
                // the locals the body reads, and jumps to the shared body.
                let mut merged: Vec<(String, crate::LocalId, MirType)> = Vec::new();
                for alt in expand_or(&arm.pattern) {
                    let test = self.emit_is_test(scrutinee, &scrutinee_op, &scrutinee_ty, None, &alt)?;
                    let bind_block = self.builder.create_block();
                    let try_next = self.builder.create_block();
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                        cond: MirOperand::Local(test.matches),
                        then_block: bind_block,
                        else_block: try_next,
                    }));
                    self.builder.switch_to_block(bind_block);
                    let snapshot = self.snapshot_bindable(&alt);
                    self.bind_tested_pattern(
                        &test, &alt, scrutinee, scrutinee_op.clone(),
                        flat_err_ty.clone(), false, &scrutinee_ty,
                    );
                    self.merge_alt_bindings(&snapshot, &mut merged);
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: arm_block }));
                    self.builder.switch_to_block(try_next);
                }
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: next }));
                self.builder.switch_to_block(arm_block);
                self.install_merged(&merged);
                None
            } else {
                let test = self.emit_is_test(scrutinee, &scrutinee_op, &scrutinee_ty, None, &arm.pattern)?;
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(test.matches),
                    then_block: arm_block,
                    else_block: next,
                }));
                Some(test)
            };

            self.builder.switch_to_block(arm_block);
            if let Some(test) = &test {
                self.bind_tested_pattern(
                    test, &arm.pattern, scrutinee, scrutinee_op.clone(),
                    flat_err_ty.clone(), false, &scrutinee_ty,
                );
            } else if let PatternKind::Ident(name) = &arm.pattern.kind {
                self.bind_whole(&arm.pattern, arm.guard.is_some(), name, &scrutinee_op, &scrutinee_ty);
                self.pattern_bound(&arm.pattern, scrutinee, &scrutinee_ty);
            }

            if let Some(guard_expr) = &arm.guard {
                // A failed guard carries on down the chain. Its own bindings
                // reach the arm body.
                let guard_pass = self.builder.create_block();
                self.lower_cond_to(guard_expr, guard_pass, next)?;
                self.builder.switch_to_block(guard_pass);
            }

            let (body_val, arm_ty) = self.lower_arm_body(arm)?;
            if self.builder.current_block_unterminated() {
                // The first arm that reaches the merge says what the value is: one
                // that leaves (`0 => break`) has no value to give it.
                if !self.leaves(&arm.body) {
                    result_ty.get_or_insert(arm_ty);
                }
                self.assign_arm_result(result_local, body_val, arm.body.span);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: merge_block,
                }));
            }
            self.builder.switch_to_block(next);
        }
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: no_match }));

        self.builder.switch_to_block(merge_block);
        Ok(self.match_result(result_local, result_ty.unwrap_or(MirType::Void)))
    }

    /// Match expression lowering (spec L2).
    pub(super) fn lower_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[rask_ast::expr::MatchArm],
        is_stmt: bool,
    ) -> Result<TypedOperand, LoweringError> {
        use rask_ast::expr::PatternKind;

        // Tuple pattern matching. An arm `(A(v), _) | (_, A(v))` is an
        // or-pattern of tuples, and only the tuple path reads its parts.
        let has_tuple_patterns = arms
            .iter()
            .any(|a| expand_or(&a.pattern).iter().any(|alt| matches!(&alt.kind, PatternKind::Tuple(_))));
        if has_tuple_patterns {
            return self.lower_tuple_match(scrutinee, arms, is_stmt);
        }

        // Range patterns can't be a switch case — fall back to an if-chain.
        // Nor can a constant: its value is only known once it's loaded.
        let has_range = arms.iter().any(|a| {
            contains_range_pattern(&a.pattern)
                || flatten_pattern_alternatives(&a.pattern).into_iter().any(|p| self.pattern_constant(p))
        });
        if has_range {
            let (scrutinee_op, scrutinee_ty) = self.lower_expr(scrutinee)?;
            let (scrutinee_op, scrutinee_ty) = self.peel_heap_value(scrutinee_op, scrutinee_ty);
            return self.lower_scalar_chain_match(scrutinee_op, scrutinee_ty, arms, is_stmt);
        }

        let niche = self.niche_sentinel_of_expr(scrutinee);
        let is_niche = niche.is_some();
        // A `Heap<T>` matched as a `T` (HP5) — `match rest` on the tail of a
        // `Cons(i64, Heap<List>)`. Without this the scrutinee's type was the
        // block rather than the enum, so no layout was found and every payload
        // binding fell back to a word.
        let (scrutinee_op, scrutinee_ty) = self.lower_expr(scrutinee)?;
        // `match Conn(id: 3) { Conn(id) => … }`: a resource nobody named owes
        // a consume, which an arm that only takes it apart never pays
        // (#2708). An arm that moves its payload on settles it.
        self.note_unnamed_linear(scrutinee, &scrutinee_op);
        let (scrutinee_op, scrutinee_ty) = self.peel_heap_value(scrutinee_op, scrutinee_ty);

        // String match
        let is_string_match = matches!(scrutinee_ty, MirType::Buffer)
            || self.ctx.lookup_raw_type(scrutinee.id)
                .map_or(false, |ty| matches!(&*ty, rask_types::Type::String));
        if is_string_match {
            return self.lower_string_match(scrutinee_op, arms, is_stmt);
        }

        // A flat `T? or E` wears two tags, and an arm naming a union member
        // or a variant reads two or three: neither is one switch. A variant
        // of the enum a `T?` holds is the same, present and then the variant.
        let reaches_past_side = matches!(scrutinee_ty, MirType::Result { .. } | MirType::Option(_))
            && arms.iter().any(|a| {
                flatten_pattern_alternatives(&a.pattern)
                    .into_iter()
                    .any(|p| self.deep_result_path(p, &scrutinee_ty).is_some())
            });
        if Self::is_flat_two_layer(&scrutinee_ty) || reaches_past_side {
            return self.lower_result_chain_match(scrutinee, scrutinee_op, scrutinee_ty, arms, is_stmt);
        }

        // A `match` on a plain struct: the arms name fields, not variants, so
        // it's an ordered if-chain over field tests rather than a tag switch.
        // structs.md and SYNTAX.md both document it and neither backend had it —
        // the parser only accepted the qualified `Enum.Variant { … }` form, so it
        // never reached lowering at all (#307).
        if matches!(scrutinee_ty, MirType::Struct(_))
            && arms.iter().any(|a| {
                expand_or(&a.pattern).iter().any(|alt| matches!(&alt.kind, PatternKind::Struct { .. }))
            })
        {
            return self.lower_struct_match(scrutinee, scrutinee_op, scrutinee_ty, arms, is_stmt);
        }

        let is_enum = matches!(scrutinee_ty, MirType::Enum(_));

        let is_result_or_option = if !is_enum {
            self.ctx.lookup_raw_type(scrutinee.id).map_or(false, |ty| {
                matches!(&*ty, rask_types::Type::Result { .. })
            })
        } else {
            false
        };

        let patterns_imply_enum = if !is_enum && !is_result_or_option {
            arms.iter().any(|arm| match &arm.pattern.kind {
                PatternKind::Constructor { .. } | PatternKind::Struct { .. } => {
                    self.pattern_names_variant(&arm.pattern)
                }
                PatternKind::Ident(_) => {
                    matches!(self.pattern_target(&arm.pattern), Some(rask_types::PatternTarget::Variant { .. }))
                }
                _ => false,
            })
        } else {
            false
        };
        // `Ordering` used to be exempt here: it had no layout, `compare` handed
        // back the bare tag, and reading a tag out of that would have
        // dereferenced 0, 1 or 2 as an address (#496). It has a layout now and
        // `compare` allocates a real value, so it takes the ordinary enum path
        // like anything else (#729).
        let has_tag = is_enum || is_result_or_option || patterns_imply_enum || is_niche;

        // Left as Options. A match on a plain enum or an integer has no ok/err
        // payload at all, so resolving one here would ask for a type that
        // doesn't exist and report every such match as unknown. The two places
        // that need these are both on the Result/Option path, and they demand
        // the type there — where not knowing it really is a gap.
        let ok_payload_ty = self.extract_payload_type(scrutinee)
            .or_else(|| match &scrutinee_ty {
                MirType::Result { ok, .. } => Some(ok.as_ref().clone()),
                MirType::Option(inner) => Some(inner.as_ref().clone()),
                _ => None,
            });
        let err_payload_ty = self.extract_err_type(scrutinee)
            .or_else(|| match &scrutinee_ty {
                MirType::Result { err, .. } => Some(err.as_ref().clone()),
                _ => None,
            });

        let switch_val = if has_tag {
            let tag_local = self.emit_option_tag(&scrutinee_op, niche);
            MirOperand::Local(tag_local)
        } else {
            scrutinee_op.clone()
        };

        let merge_block = self.builder.create_block();
        let arm_blocks: Vec<BlockId> = arms.iter().map(|_| self.builder.create_block()).collect();
        // One row per alternative of each arm's or-pattern (`A | B(1)` is two
        // rows, `(A | B, C | D)` four). Rows share the arm's body block; an
        // arm with one row is its own entry.
        let mut rows: Vec<EnumRow> = Vec::new();
        let mut alts_of_arm: Vec<usize> = Vec::with_capacity(arms.len());
        for (i, arm) in arms.iter().enumerate() {
            let alts = expand_or(&arm.pattern);
            alts_of_arm.push(alts.len());
            let multi = alts.len() > 1;
            for alt in alts {
                let entry = if multi { self.builder.create_block() } else { arm_blocks[i] };
                rows.push(EnumRow { arm: i, pat: alt, entry });
            }
        }
        let no_match = self.no_arm_matched_block();

        let mut cases: Vec<(u64, BlockId, usize)> = Vec::new();
        // Rows that take any value, by index. A failed guard dispatches again
        // over the arms below it, and these are its default.
        let mut catch_all = vec![false; rows.len()];
        let mut default_block = no_match;
        // Arms are tried in order, so the *first* catch-all owns the switch
        // default. Letting a later one overwrite it skipped every catch-all
        // before it — which is what happens the moment a guard is involved:
        //
        //   match c {
        //       '+' => …
        //       _ if c.is_digit() => read_number()
        //       _ => error(c)
        //   }
        //
        // Both wildcards set the default, the second won, and the guarded arm
        // became unreachable. Every digit took the error arm (#675).
        // A guarded arm that fails falls through to the next arm below, so
        // ordering still works out once the first one wins.
        let mut default_claimed = false;

        for (r, row) in rows.iter().enumerate() {
            let i = row.arm;
            match &row.pat.kind {
                PatternKind::Wildcard => {
                    catch_all[r] = true;
                    if !default_claimed {
                        default_block = row.entry;
                        default_claimed = true;
                    }
                }
                PatternKind::Ident(name) => {
                    if let Some(tag) = self.pattern_variant_tag(&row.pat, &scrutinee_ty) {
                        cases.push((tag as u64, row.entry, r));
                    } else if self.pattern_binds(&row.pat) {
                        // A plain binding pattern is a catch-all.
                        catch_all[r] = true;
                        if !default_claimed {
                            default_block = row.entry;
                            default_claimed = true;
                        }
                    } else if has_tag && is_result_or_option {
                        // Result match: ok arm = tag 0, err arm = tag 1, decided
                        // by the scrutinee's real ok/err type identities.
                        let tag = self.pattern_is_err_side(&row.pat, name, &scrutinee_ty)? as u64;
                        cases.push((tag, row.entry, r));
                    } else if has_tag && self.pattern_names_variant(&row.pat) {
                        return Err(Self::no_such_variant(name, &scrutinee_ty));
                    } else {
                        // A plain binding pattern is a catch-all too.
                        catch_all[r] = true;
                        if !default_claimed {
                            default_block = row.entry;
                            default_claimed = true;
                        }
                    }
                }
                PatternKind::Constructor { name, .. } | PatternKind::Struct { name, .. } => {
                    if let Some(tag) = self.pattern_variant_tag(&row.pat, &scrutinee_ty) {
                        cases.push((tag as u64, row.entry, r));
                    } else if has_tag {
                        return Err(Self::no_such_variant(name, &scrutinee_ty));
                    } else {
                        cases.push((i as u64, row.entry, r));
                    }
                }
                PatternKind::Literal(lit_expr) => {
                    if let ExprKind::Int(v, _) = &lit_expr.kind {
                        cases.push((*v as u64, row.entry, r));
                    } else if let ExprKind::Bool(b) = &lit_expr.kind {
                        cases.push((if *b { 1 } else { 0 }, row.entry, r));
                    } else if let ExprKind::Char(c) = &lit_expr.kind {
                        // A char switches on its code point, same as an int.
                        // Without this the arm fell through to the index case
                        // below and `match c { '&' => … }` compared the code
                        // point against 0, 1, 2 — so no arm ever matched and
                        // every char took the wildcard. `c == '&'` was fine,
                        // which is why this hid for so long (#693).
                        cases.push((u32::from(*c) as u64, row.entry, r));
                    } else {
                        cases.push((i as u64, row.entry, r));
                    }
                }
                PatternKind::TypePat { ty, .. } => {
                    let ty_name = &super::type_pat_name(ty);
                    if is_result_or_option {
                        // Result/Option match: ok arm = tag 0, err arm = tag 1,
                        // decided by the real ok/err type identities.
                        let tag = self.pattern_is_err_side(&row.pat, ty_name, &scrutinee_ty)? as u64;
                        cases.push((tag, row.entry, r));
                    } else {
                        cases.push((i as u64, row.entry, r));
                    }
                }
                _ => {
                    cases.push((i as u64, row.entry, r));
                }
            }
        }

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Switch {
            value: switch_val.clone(),
            cases: first_per_tag(cases.iter().map(|(t, b, _)| (*t, *b))),
            default: default_block,
        }));
        // The rows' catch-alls are what a failed test dispatches to last.
        // `redispatch(from)` is a block that routes the value over the rows
        // from `from` down the way the first switch did: the first of them
        // whose tag it has, else the first catch-all, else no arm.
        let mut result_ty: Option<MirType> = None;
        let result_local = self.match_result_slot(is_stmt);
        // The checker's type of the scrutinee: a generic enum's payload
        // declared as a type parameter has only a placeholder in the
        // shared layout, so its type comes from here (#871).
        let scrutinee_raw = self.ctx.lookup_raw_type(scrutinee.id).map(std::borrow::Cow::into_owned);
        let mut redispatch_blocks: std::collections::HashMap<usize, BlockId> = std::collections::HashMap::new();
        let mut merged: Vec<(String, crate::LocalId, MirType)> = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            let i = row.arm;
            let arm = &arms[i];
            let multi = alts_of_arm[i] > 1;
            let first_row_of_arm = r + 1 - rows[..=r].iter().rev().take_while(|x| x.arm == i).count();
            let last_row_of_arm = rows[r..].iter().take_while(|x| x.arm == i).count() + r - 1;
            self.builder.switch_to_block(row.entry);
            if multi && r == first_row_of_arm {
                merged.clear();
            }
            let snapshot = if multi { self.snapshot_bindable(&row.pat) } else { Vec::new() };

            // A literal, range or nested variant inside the row's variant
            // pattern: the field's value, its type, and what it has to match.
            // The switch only tested the outer tag.
            let RowParts { field_tests, bindings } = if has_tag {
                self.bind_enum_row(
                    &row.pat, &scrutinee_op, &scrutinee_ty, scrutinee_raw.as_ref(), is_niche,
                    is_result_or_option, &ok_payload_ty, &err_payload_ty,
                )?
            } else {
                RowParts::default()
            };
            self.bind_enum_row_name(&row.pat, arm.guard.is_some(), &scrutinee_op, &scrutinee_ty);

            // Where the value goes when this row turns out not to take it
            // after all: a literal in its variant pattern didn't match, or the
            // guard failed. The rows below it, in order: the first of them
            // whose pattern takes it. One switch can't say that, so the
            // failure dispatches again over what's left.
            //
            //   match s {
            //       Circle(r) if r > 10 => "big circle"
            //       Circle(0) => "dot"
            //       Circle(r) => "circle"
            //       Square(w) => "square"
            //   }
            //
            // Handing it to the next arm's body ran that arm whether its
            // pattern matched or not (#875). Handing it to the next catch-all
            // skipped `Circle(r)`, and with none below, native left the match
            // with no result at all. A literal in the pattern was never tested
            // at all, so `Circle(0)` took every circle (#1532).
            //
            // An or-pattern is one row per alternative (`Inner(Blue) |
            // Inner(Red)` shares a tag between them), so a test that fails in
            // one alternative tries the next. A failed guard skips the whole
            // arm: it was judged once, on the alternative that matched.
            let mut redispatch = |this: &mut Self, from: usize| -> BlockId {
                if let Some(b) = redispatch_blocks.get(&from) {
                    return *b;
                }
                let next_catch_all = (from..rows.len())
                    .find(|&j| catch_all[j])
                    .map(|j| rows[j].entry)
                    .unwrap_or(no_match);
                let rest = first_per_tag(
                    cases.iter().filter(|(_, _, j)| *j >= from).map(|(t, b, _)| (*t, *b)),
                );
                let here = this.builder.current_block();
                let block = this.builder.create_block();
                this.builder.switch_to_block(block);
                this.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Switch {
                    value: switch_val.clone(),
                    cases: rest,
                    default: next_catch_all,
                }));
                this.builder.switch_to_block(here);
                redispatch_blocks.insert(from, block);
                block
            };
            let test_fail = if field_tests.is_empty() { no_match } else { redispatch(self, r + 1) };

            for (value, ty, checked, pattern) in &field_tests {
                self.emit_subpattern_test(value, ty, checked.as_ref(), pattern, test_fail)?;
            }
            // Every tag on the way down has passed, so the row's own names
            // and a nested variant's fields are this row's: bind them now.
            // Bound before the tests, `Ev.P(a, In.X(c))` had already taken
            // `a` out of the value when `In.X` failed, and the next row
            // took it again, leaving the first `a` owed (#2397).
            for stmt in bindings {
                self.builder.push_stmt(stmt);
            }
            for (value, ty, checked, pattern) in &field_tests {
                match &pattern.kind {
                    PatternKind::Constructor { .. } | PatternKind::Struct { .. } | PatternKind::Tuple(_) => {
                        self.bind_pattern_fields(pattern, value.clone(), None, false, ty, checked.as_ref());
                    }
                    PatternKind::TypePat { .. } => {
                        self.bind_field_type_pattern(value, ty, checked.as_ref(), pattern);
                    }
                    _ => {}
                }
            }

            if multi {
                // Each alternative bound its own locals; the body reads one
                // set. Copy this alternative's into it and share the body.
                self.merge_alt_bindings(&snapshot, &mut merged);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: arm_blocks[i],
                }));
                if r != last_row_of_arm {
                    continue;
                }
                self.builder.switch_to_block(arm_blocks[i]);
                self.install_merged(&merged);
            }
            // After the nested bindings, so their copies are retained too.
            self.pattern_bound(&arm.pattern, scrutinee, &scrutinee_ty);

            if let Some(guard_expr) = &arm.guard {
                let guard_fail_block = redispatch(self, last_row_of_arm + 1);
                let guard_pass_block = self.builder.create_block();
                self.lower_cond_to(guard_expr, guard_pass_block, guard_fail_block)?;
                self.builder.switch_to_block(guard_pass_block);
            }

            let (body_val, arm_ty) = self.lower_arm_body(arm)?;

            if self.builder.current_block_unterminated() {
                // The first arm that reaches the merge says what the value is: one
                // that leaves (`0 => break`) has no value to give it.
                if !self.leaves(&arm.body) {
                    result_ty.get_or_insert(arm_ty);
                }
                self.assign_arm_result(result_local, body_val, arm.body.span);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: merge_block,
                }));
            }
        }

        self.builder.switch_to_block(merge_block);
        Ok(self.match_result(result_local, result_ty.unwrap_or(MirType::Void)))
    }

    /// Does `pat` match the error side of the `T or E` it tests? The checker
    /// says so for a type test; a variant is on that side when its enum is
    /// the error type, or one member of an error union.
    fn pattern_on_err_side(&self, pat: &Pattern, scrutinee: Option<&rask_types::Type>) -> bool {
        use rask_types::{PatternTarget, Type};
        match self.pattern_target(pat) {
            Some(PatternTarget::Side { err, .. }) => *err,
            Some(PatternTarget::Variant { enum_id, .. }) => {
                let names = |t: &Type| matches!(t, Type::Named(id) | Type::Generic { base: id, .. } if id == enum_id);
                match scrutinee {
                    Some(Type::Result { err, .. }) => match err.as_ref() {
                        Type::Union(members) => members.iter().any(names),
                        other => names(other),
                    },
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Read the payloads one row's variant pattern names out of the matched
    /// value, binding plain names and returning the fields that still need a
    /// test (a literal, a nested variant, a type test) for the caller to run.
    #[allow(clippy::too_many_arguments)]
    fn bind_enum_row(
        &mut self,
        pat: &Pattern,
        scrutinee_op: &MirOperand,
        scrutinee_ty: &MirType,
        scrutinee_raw: Option<&rask_types::Type>,
        is_niche: bool,
        is_result_or_option: bool,
        ok_payload_ty: &Option<MirType>,
        err_payload_ty: &Option<MirType>,
    ) -> Result<RowParts, LoweringError> {
        use rask_ast::expr::PatternKind;
        let scrutinee_op = scrutinee_op.clone();
        let scrutinee_ty = scrutinee_ty.clone();
        let scrutinee_raw = scrutinee_raw.cloned();
        let mut field_tests: Vec<(MirOperand, MirType, Option<rask_types::Type>, Pattern)> = Vec::new();
        let mut bindings: Vec<MirStmt> = Vec::new();
        if let PatternKind::Constructor { name, fields, .. } = &pat.kind {
            // Qualified variant names like "Tagged.With" — strip the
            // enum prefix so the layout lookup matches the variant's
            // bare name (same as the PatternKind::Struct path below).
            let variant_name = name.rsplit('.').next().unwrap_or(name);
            let payload_base = scrutinee_op.clone();
            // (mir type, absolute byte offset within the enum, field size)
            let variant_fields =
                self.variant_field_types(&scrutinee_ty, scrutinee_raw.as_ref(), variant_name);

            for (j, field_pat) in fields.iter().enumerate() {
                let tested = self.nested_needs_test(field_pat);
                let binding = match &field_pat.kind {
                    PatternKind::Ident(b) if !tested => Some(b),
                    _ => None,
                };
                if binding.is_some() || tested {
                    // For a user enum, pass the exact payload offset + size so codegen
                    // doesn't guess the variant (mixed variants share field indices).
                    let (field_ty, field_loc) = if let Some(ref vf) = variant_fields {
                        vf.get(j)
                            .map(|(ty, off, sz)| (ty.clone(), Some((*off, *sz))))
                            .unwrap_or_else(|| (
                                crate::fallback::unknown_type(
                                    "lower/match_lower:enum_variant_field"),
                                None,
                            ))
                    } else {
                        let ty = if self.pattern_on_err_side(pat, scrutinee_raw.as_ref()) {
                            err_payload_ty.clone()
                        } else {
                            ok_payload_ty.clone()
                        }
                        .unwrap_or_else(|| crate::fallback::unknown_type(
                            "lower/match_lower:ok_err_binding"));
                        (ty, None)
                    };
                    let payload_local = match binding {
                        Some(b) => self.builder.alloc_local(b.clone(), field_ty.clone()),
                        None => self.builder.alloc_temp(field_ty.clone()),
                    };
                    let rvalue = if is_niche {
                        MirRValue::Use(scrutinee_op.clone())
                    } else {
                        MirRValue::Field {
                            base: payload_base.clone(),
                            field_index: j as u32,
                            byte_offset: field_loc.map(|(off, _)| off),
                            access: field_loc.map_or(FieldAccess::Word, |(_, sz)| {
                                FieldAccess::for_field(&field_ty, sz)
                            }),
                        }
                    };
                    let assign = MirStmt::dummy(MirStmtKind::Assign { dst: payload_local, rvalue });
                    let Some(binding) = binding else {
                        self.builder.push_stmt(assign);
                        let field_checked =
                            self.ctx.variant_payload_type(scrutinee_raw.as_ref(), variant_name, j);
                        if fields.len() == 1 {
                            self.note_sole_part(&scrutinee_op, payload_local, field_checked.as_ref());
                        }
                        field_tests.push((MirOperand::Local(payload_local), field_ty, field_checked, field_pat.clone()));
                        continue;
                    };
                    bindings.push(assign);
                    self.meta_mut(binding).checked_type =
                        self.ctx.variant_payload_type(scrutinee_raw.as_ref(), variant_name, j);
                    self.locals.insert(binding.clone(), (payload_local, field_ty));
                }
            }
        } else if let PatternKind::Struct { name, fields, .. } = &pat.kind {
            let variant_name = name.rsplit('.').next().unwrap_or(name);
            let enum_layout_id = match &scrutinee_ty {
                MirType::Enum(crate::types::EnumLayoutId { id, .. }) => Some(*id),
                _ => None,
            };
            let payload_base = scrutinee_op.clone();
            if let Some(idx) = enum_layout_id {
                if let Some(layout) = self.ctx.enum_layouts.get(idx as usize) {
                    if let Some(variant) = layout.variants.iter().find(|v| v.name == variant_name) {
                        for (field_name, _, field_pat) in fields {
                            let tested = self.nested_needs_test(field_pat);
                            let binding = match &field_pat.kind {
                                PatternKind::Ident(b) if !tested => Some(b),
                                _ => None,
                            };
                            if binding.is_some() || tested {
                                if let Some((field_idx, field_layout)) = variant.fields.iter()
                                    .enumerate()
                                    .find(|(_, f)| f.name == *field_name)
                                {
                                    let field_ty = self.ctx
                                        .variant_payload_mir(scrutinee_raw.as_ref(), variant_name, field_idx)
                                        .unwrap_or_else(|| self.ctx.type_to_mir(&field_layout.ty));
                                    let payload_local = match binding {
                                        Some(b) => self.builder.alloc_local(b.clone(), field_ty.clone()),
                                        None => self.builder.alloc_temp(field_ty.clone()),
                                    };
                                    // Exact offset/size so codegen doesn't guess the variant.
                                    let rvalue = MirRValue::Field {
                                        base: payload_base.clone(),
                                        field_index: field_idx as u32,
                                        byte_offset: Some(variant.payload_offset + field_layout.offset),
                                        access: FieldAccess::for_field(&field_ty, field_layout.size),
                                    };
                                    let assign = MirStmt::dummy(MirStmtKind::Assign { dst: payload_local, rvalue });
                                    let Some(binding) = binding else {
                                        self.builder.push_stmt(assign);
                                        let field_checked = self.ctx.variant_payload_type(
                                            scrutinee_raw.as_ref(), variant_name, field_idx,
                                        );
                                        field_tests.push((MirOperand::Local(payload_local), field_ty, field_checked, field_pat.clone()));
                                        continue;
                                    };
                                    bindings.push(assign);
                                    self.meta_mut(binding).checked_type = self.ctx.variant_payload_type(
                                        scrutinee_raw.as_ref(), variant_name, field_idx,
                                    );
                                    self.locals.insert(binding.clone(), (payload_local, field_ty));
                                }
                            }
                        }
                    }
                }
            }
        // TypePat { ty, binding } — `T as name` in a Result/Option match.
        // The switch case routing is already correct (arm index → tag).
        // Here we emit the payload extraction for the binding.
        } else if let PatternKind::TypePat { ty, binding } = &pat.kind {
            let ty_name = &super::type_pat_name(ty);
            if let Some(binding_name) = binding {
                if is_result_or_option {
                    // Bind the matching side's payload — the side is
                    // decided by type identity, same as the tag routing.
                    let payload_ty = if self.pattern_is_err_side(pat, ty_name, &scrutinee_ty)? {
                        err_payload_ty.clone()
                    } else {
                        ok_payload_ty.clone()
                    }
                    .unwrap_or_else(|| crate::fallback::unknown_type(
                        "lower/match_lower:typepat_payload"));
                    let payload_local = self.builder.alloc_local(
                        binding_name.clone(), payload_ty.clone(),
                    );
                    let rvalue = self.payload_field(
                        scrutinee_op.clone(), &scrutinee_ty, &payload_ty,
                    );
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: payload_local,
                        rvalue,
                    }));
                    self.locals.insert(binding_name.clone(), (payload_local, payload_ty));
                }
            }
        }
        Ok(RowParts { field_tests, bindings })
    }

    /// A plain name as the whole pattern is a catch-all that also *names* the
    /// value.
    fn bind_enum_row_name(&mut self, pat: &Pattern, guarded: bool, scrutinee_op: &MirOperand, scrutinee_ty: &MirType) {
        use rask_ast::expr::PatternKind;
        // A plain binding pattern is a catch-all that also *names* the
        // value — `match n { x if x < 0 => … }`. The switch above routes it
        // to the default and nothing bound `x`, so the guard referred to a
        // variable that didn't exist:
        //
        //     error: MIR lowering 'bucket': unresolved variable `x`
        //
        // The if-chain path taken by a match with range patterns has always
        // bound it; this one hadn't. Before the guard, because the guard is
        // usually what reads it (#875).
        if let PatternKind::Ident(name) = &pat.kind {
            let names_a_variant = !self.pattern_binds(pat);
            if !names_a_variant {
                self.bind_whole(pat, guarded, name, &scrutinee_op, &scrutinee_ty);
            }
        }
    }

    /// The names `pat` can bind, with the local each held before the pattern
    /// bound it, so `merge_alt_bindings` can tell the names this alternative
    /// bound from variant names and outer variables.
    fn snapshot_bindable(&self, pat: &Pattern) -> Vec<(String, Option<crate::LocalId>)> {
        let mut seen = std::collections::HashSet::new();
        pat.bound_names()
            .into_iter()
            .filter(|n| seen.insert(*n))
            .map(|n| (n.to_string(), self.locals.get(n).map(|(l, _)| *l)))
            .collect()
    }

    /// Copy the locals one alternative of an or-pattern bound into the locals
    /// the arm's body reads, creating those on the first alternative.
    fn merge_alt_bindings(
        &mut self,
        snapshot: &[(String, Option<crate::LocalId>)],
        merged: &mut Vec<(String, crate::LocalId, MirType)>,
    ) {
        for (name, before) in snapshot {
            let Some((local, ty)) = self.locals.get(name).cloned() else { continue };
            if Some(local) == *before {
                continue;
            }
            let into = match merged.iter().find(|(n, _, _)| n == name) {
                Some((_, into, _)) => *into,
                None => {
                    let into = self.builder.alloc_local(name.clone(), ty.clone());
                    merged.push((name.clone(), into, ty));
                    into
                }
            };
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: into,
                rvalue: MirRValue::Use(MirOperand::Local(local)),
            }));
        }
    }

    /// Make the merged locals the ones the arm's names resolve to.
    fn install_merged(&mut self, merged: &[(String, crate::LocalId, MirType)]) {
        for (name, local, ty) in merged {
            self.locals.insert(name.clone(), (*local, ty.clone()));
        }
    }

    /// `scrutinee is A | B(x)` as jumps: one test per alternative, and the
    /// first that passes binds its names (into one set of locals, as an
    /// or-pattern arm's alternatives do) and goes on to `on_true`.
    pub(super) fn lower_is_or_pattern_to(
        &mut self,
        scrutinee: &Expr,
        val: MirOperand,
        val_ty: MirType,
        pattern: &Pattern,
        on_true: BlockId,
        on_false: BlockId,
    ) -> Result<(), LoweringError> {
        let niche = self.option_niche(scrutinee, &val_ty);
        let is_niche = niche.is_some();
        let payload_ty = self.payload_type_of_niche(scrutinee, &val_ty, is_niche);
        let mut merged: Vec<(String, crate::LocalId, MirType)> = Vec::new();
        for alt in expand_or(pattern) {
            // A struct pattern on a plain struct tests fields, not a tag.
            if matches!(val_ty, MirType::Struct(_)) && matches!(&alt.kind, rask_ast::expr::PatternKind::Struct { .. }) {
                let bound = self.builder.create_block();
                let next = self.builder.create_block();
                let snapshot = self.snapshot_bindable(&alt);
                self.lower_struct_is_to(scrutinee, val.clone(), val_ty.clone(), &alt, bound, next)?;
                self.builder.switch_to_block(bound);
                self.merge_alt_bindings(&snapshot, &mut merged);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: on_true }));
                self.builder.switch_to_block(next);
                continue;
            }
            let test = self.emit_is_test(scrutinee, &val, &val_ty, niche, &alt)?;
            let bind_block = self.builder.create_block();
            let next = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(test.matches),
                then_block: bind_block,
                else_block: next,
            }));
            self.builder.switch_to_block(bind_block);
            let snapshot = self.snapshot_bindable(&alt);
            self.bind_tested_pattern(
                &test, &alt, scrutinee, val.clone(), payload_ty.clone(), is_niche, &val_ty,
            );
            self.merge_alt_bindings(&snapshot, &mut merged);
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: on_true }));
            self.builder.switch_to_block(next);
        }
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: on_false }));
        self.install_merged(&merged);
        Ok(())
    }

    /// Lower match on strings: emit chain of string_eq comparisons.
    pub(super) fn lower_string_match(
        &mut self,
        scrutinee_op: MirOperand,
        arms: &[rask_ast::expr::MatchArm],
        is_stmt: bool,
    ) -> Result<TypedOperand, LoweringError> {
        use rask_ast::expr::PatternKind;

        let merge_block = self.builder.create_block();
        let no_match = self.no_arm_matched_block();
        let result_local = self.match_result_slot(is_stmt);
        let mut result_ty: Option<MirType> = None;

        // Arms are tried in order, each a test and then its guard; either
        // failing moves on to the next arm. A guard used to be dropped here,
        // so `x if x.len() > 3 => "long"` took every string.
        for (i, arm) in arms.iter().enumerate() {
            let next_arm = if i + 1 < arms.len() { self.builder.create_block() } else { no_match };
            let catch_all = matches!(&arm.pattern.kind, PatternKind::Wildcard | PatternKind::Ident(_));
            if !catch_all {
                let literals: Vec<String> = flatten_pattern_alternatives(&arm.pattern)
                    .into_iter()
                    .filter_map(|p| match &p.kind {
                        PatternKind::Literal(lit) => match &lit.kind {
                            ExprKind::String(s) => Some(s.clone()),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                let body = self.builder.create_block();
                for lit in literals {
                    let eq_result = self.builder.alloc_temp(MirType::Bool);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: Some(eq_result),
                        func: FunctionRef::borrowing("rask_string_eq"),
                        args: vec![scrutinee_op.clone(), MirOperand::Constant(MirConst::String(lit))],
                    }));
                    let next_test = self.builder.create_block();
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                        cond: MirOperand::Local(eq_result),
                        then_block: body,
                        else_block: next_test,
                    }));
                    self.builder.switch_to_block(next_test);
                }
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: next_arm }));
                self.builder.switch_to_block(body);
            }

            if let PatternKind::Ident(name) = &arm.pattern.kind {
                self.bind_whole(&arm.pattern, arm.guard.is_some(), name, &scrutinee_op, &MirType::Buffer);
            }

            if let Some(guard_expr) = &arm.guard {
                let (guard_val, _) = self.lower_expr(guard_expr)?;
                let guard_pass = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: guard_val,
                    then_block: guard_pass,
                    else_block: next_arm,
                }));
                self.builder.switch_to_block(guard_pass);
            }

            let (body_val, arm_ty) = self.lower_arm_body(arm)?;
            if self.builder.current_block_unterminated() {
                // The first arm that reaches the merge says what the value is: one
                // that leaves (`0 => break`) has no value to give it.
                if !self.leaves(&arm.body) {
                    result_ty.get_or_insert(arm_ty);
                }
                self.assign_arm_result(result_local, body_val, arm.body.span);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));
            }
            if next_arm != no_match {
                self.builder.switch_to_block(next_arm);
            }
        }

        self.builder.switch_to_block(merge_block);
        Ok(self.match_result(result_local, result_ty.unwrap_or(MirType::Void)))
    }

    /// Lower match with tuple patterns.
    pub(super) fn lower_tuple_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[rask_ast::expr::MatchArm],
        is_stmt: bool,
    ) -> Result<TypedOperand, LoweringError> {
        use rask_ast::expr::{Pattern, PatternKind};

        // An arm that is a plain name binds the whole tuple, so the tuple has
        // to exist as a value; a literal scrutinee is otherwise read element by
        // element and never built.
        let binds_whole = arms.iter().any(|a| {
            flatten_pattern_alternatives(&a.pattern)
                .iter()
                .any(|p| matches!(&p.kind, PatternKind::Ident(_)) && self.pattern_binds(p))
        });
        let mut whole: Option<(MirOperand, MirType)> = None;
        let tuple_elems: Vec<(MirOperand, MirType)> = if let (ExprKind::Tuple(elems), false) = (&scrutinee.kind, binds_whole) {
            let mut result = Vec::new();
            for elem in elems {
                result.push(self.lower_expr(elem)?);
            }
            result
        } else {
            // Non-literal scrutinee — if its type is a tuple, project each
            // field; otherwise treat it as a single-element vec.
            let (op, ty) = self.lower_expr(scrutinee)?;
            whole = Some((op.clone(), ty.clone()));
            if let MirType::Tuple(field_tys) = &ty {
                let mut result = Vec::with_capacity(field_tys.len());
                for (i, field_ty) in field_tys.iter().enumerate() {
                    let field_local = self.builder.alloc_temp(field_ty.clone());
                    let rvalue = self.tuple_part(op.clone(), field_tys, i);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: field_local, rvalue }));
                    result.push((MirOperand::Local(field_local), field_ty.clone()));
                }
                result
            } else {
                vec![(op, ty)]
            }
        };

        // The checker's type of each element, for a generic enum's payload
        // (`variant_field_types`).
        let checked_elems: Vec<rask_types::Type> = match self.ctx.lookup_raw_type(scrutinee.id).as_deref() {
            Some(rask_types::Type::Tuple(elems)) => elems.clone(),
            Some(single) if tuple_elems.len() == 1 => vec![single.clone()],
            _ => Vec::new(),
        };

        let merge_block = self.builder.create_block();
        let result_local = self.match_result_slot(is_stmt);
        let mut result_ty: Option<MirType> = None;

        // One row per alternative of each arm's or-pattern, `(A | B, C)` being
        // `(A, C)` and `(B, C)`. A row whose test fails tries the next row;
        // the rows of one arm share its body.
        let mut rows: Vec<(usize, Pattern)> = Vec::new();
        for (i, arm) in arms.iter().enumerate() {
            for alt in expand_or(&arm.pattern) {
                rows.push((i, alt));
            }
        }
        let arm_test_blocks: Vec<BlockId> = rows.iter().map(|_| self.builder.create_block()).collect();
        let arm_body_blocks: Vec<BlockId> = arms.iter().map(|_| self.builder.create_block()).collect();
        let fallthrough = self.no_arm_matched_block();
        let mut merged: Vec<(String, crate::LocalId, MirType)> = Vec::new();

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: arm_test_blocks[0] }));

        for (r, (i, row_pat)) in rows.iter().enumerate() {
            let i = *i;
            let arm = &arms[i];
            let multi = rows.iter().filter(|(a, _)| *a == i).count() > 1;
            let first_row_of_arm = rows.iter().position(|(a, _)| *a == i).unwrap_or(r);
            let last_row_of_arm = rows.iter().rposition(|(a, _)| *a == i).unwrap_or(r);
            self.builder.switch_to_block(arm_test_blocks[r]);
            if multi && r == first_row_of_arm {
                merged.clear();
            }
            let snapshot = if multi { self.snapshot_bindable(row_pat) } else { Vec::new() };
            let next_arm = if r + 1 < arm_test_blocks.len() {
                arm_test_blocks[r + 1]
            } else {
                fallthrough
            };
            // A failed guard skips the whole arm: it was judged once, on the
            // first alternative that matched.
            let after_arm = if last_row_of_arm + 1 < arm_test_blocks.len() {
                arm_test_blocks[last_row_of_arm + 1]
            } else {
                fallthrough
            };

            // Each element of the tuple is matched by the same sub-pattern
            // machinery a variant's field uses: a variant name or constructor
            // tests the tag and what's inside, a literal or range compares, a
            // struct or tuple pattern reads its parts, a type pattern tests the
            // element's type, and a plain name binds it. A shape that machinery
            // has no case for is an error, never an arm that matches anyway.
            let names_whole = matches!(&row_pat.kind, PatternKind::Ident(_)) && self.pattern_binds(row_pat);
            let sub_patterns: Vec<Pattern> = match &row_pat.kind {
                PatternKind::Tuple(pats) => pats.clone(),
                PatternKind::Wildcard => vec![],
                // `t => …` takes the whole tuple.
                PatternKind::Ident(_) if names_whole && whole.is_some() => vec![],
                // A single value matched against one pattern.
                _ if tuple_elems.len() == 1 => vec![row_pat.clone()],
                _ => {
                    return Err(LoweringError::InvalidConstruct(format!(
                        "a `match` on {} values has an arm that isn't a tuple pattern: `{:?}`",
                        tuple_elems.len(),
                        row_pat.kind,
                    )));
                }
            };
            if sub_patterns.len() != tuple_elems.len()
                && !matches!(&row_pat.kind, PatternKind::Wildcard)
                && !(names_whole && whole.is_some())
            {
                return Err(LoweringError::InvalidConstruct(format!(
                    "a tuple pattern names {} parts, the matched tuple has {}",
                    sub_patterns.len(),
                    tuple_elems.len(),
                )));
            }

            for (j, pat) in sub_patterns.iter().enumerate() {
                let (elem_op, elem_ty) = tuple_elems[j].clone();
                self.emit_subpattern_test(&elem_op, &elem_ty, checked_elems.get(j), pat, next_arm)?;
            }
            // Every test has passed, so the parts are the right variants':
            // bind them.
            for (j, pat) in sub_patterns.iter().enumerate() {
                let (elem_op, elem_ty) = tuple_elems[j].clone();
                self.bind_field_value(elem_op, elem_ty, checked_elems.get(j), pat);
            }
            if let (true, Some((whole_op, whole_ty))) = (names_whole, &whole) {
                let whole_checked = self.ctx.lookup_raw_type(scrutinee.id).map(std::borrow::Cow::into_owned);
                self.bind_field_value(whole_op.clone(), whole_ty.clone(), whole_checked.as_ref(), row_pat);
            }

            // A literal scrutinee is read element by element, so each element
            // is its own source.
            match (&scrutinee.kind, &row_pat.kind) {
                (ExprKind::Tuple(elem_exprs), PatternKind::Tuple(pats)) => {
                    for ((pat, elem_expr), (_, elem_ty)) in
                        pats.iter().zip(elem_exprs.iter()).zip(tuple_elems.iter())
                    {
                        self.pattern_bound(pat, elem_expr, elem_ty);
                    }
                }
                _ => {
                    let whole = MirType::Tuple(tuple_elems.iter().map(|(_, t)| t.clone()).collect());
                    self.pattern_bound(row_pat, scrutinee, &whole);
                }
            }

            if multi {
                // Each alternative bound its own locals; the body reads one
                // set. Copy this alternative's into it and share the body.
                self.merge_alt_bindings(&snapshot, &mut merged);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: arm_body_blocks[i],
                }));
                if r != last_row_of_arm {
                    continue;
                }
                self.builder.switch_to_block(arm_body_blocks[i]);
                self.install_merged(&merged);
            }

            if let Some(guard_expr) = &arm.guard {
                let (guard_val, _) = self.lower_expr(guard_expr)?;
                let guard_pass = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: guard_val,
                    then_block: guard_pass,
                    else_block: after_arm,
                }));
                self.builder.switch_to_block(guard_pass);
            }

            let (body_val, arm_ty) = self.lower_arm_body(arm)?;

            if self.builder.current_block_unterminated() {
                // The first arm that reaches the merge says what the value is: one
                // that leaves (`0 => break`) has no value to give it.
                if !self.leaves(&arm.body) {
                    result_ty.get_or_insert(arm_ty);
                }
                self.assign_arm_result(result_local, body_val, arm.body.span);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));
            }
        }

        self.builder.switch_to_block(merge_block);
        Ok(self.match_result(result_local, result_ty.unwrap_or(MirType::Void)))
    }

    /// Chain lowering for scalar (int/char) matches that include range patterns.
    /// Each arm becomes a boolean test branching to the body or the next arm.
    /// `match p { Point(x: 0, y) => …, Point(x, y) => … }`.
    ///
    /// Arms are tried in order. An arm matches when every field pattern that
    /// tests a value agrees; field patterns that only bind always agree, and are
    /// what the body reads. Modelled on `lower_scalar_chain_match` — the shape is
    /// the same, the condition is per-field instead of on the scrutinee (#307).
    pub(super) fn lower_struct_match(
        &mut self,
        scrutinee: &Expr,
        scrutinee_op: MirOperand,
        scrutinee_ty: MirType,
        arms: &[rask_ast::expr::MatchArm],
        is_stmt: bool,
    ) -> Result<TypedOperand, LoweringError> {
        use rask_ast::expr::PatternKind;

        let merge_block = self.builder.create_block();
        let arm_body_blocks: Vec<BlockId> =
            arms.iter().map(|_| self.builder.create_block()).collect();
        let result_local = self.match_result_slot(is_stmt);
        let mut result_ty: Option<MirType> = None;

        let no_match = self.no_arm_matched_block();
        for (i, arm) in arms.iter().enumerate() {
            let next_arm = if i + 1 < arms.len() {
                self.builder.create_block()
            } else {
                no_match
            };

            if contains_or(&arm.pattern) {
                // `Point(x: 0, y: _) | Point(x: _, y: 0)`: each alternative
                // tests its own fields, falling through to the next, and the
                // first that passes binds into the locals the body reads.
                let alts = expand_or(&arm.pattern);
                let mut merged: Vec<(String, crate::LocalId, MirType)> = Vec::new();
                for (k, alt) in alts.iter().enumerate() {
                    let fail = if k + 1 < alts.len() { self.builder.create_block() } else { next_arm };
                    let reads = self.struct_field_reads(&scrutinee_op, &scrutinee_ty, alt);
                    self.emit_field_tests(&reads, fail)?;
                    let snapshot = self.snapshot_bindable(alt);
                    self.bind_field_reads(&reads);
                    self.pattern_bound(alt, scrutinee, &scrutinee_ty);
                    self.merge_alt_bindings(&snapshot, &mut merged);
                    self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                        target: arm_body_blocks[i],
                    }));
                    if fail != next_arm {
                        self.builder.switch_to_block(fail);
                    }
                }
                self.builder.switch_to_block(arm_body_blocks[i]);
                self.install_merged(&merged);
            } else {
                // Every field the pattern names is read once, whether it's
                // tested or bound — a test needs the value and so does the body.
                let reads = self.struct_field_reads(&scrutinee_op, &scrutinee_ty, &arm.pattern);

                // A pattern that only binds is a catch-all: nothing to test.
                self.emit_field_tests(&reads, next_arm)?;
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: arm_body_blocks[i],
                }));

                self.builder.switch_to_block(arm_body_blocks[i]);

                // The bindings the body reads.
                self.bind_field_reads(&reads);
                // A whole-value catch-all (`p => …`) binds the struct itself.
                if let PatternKind::Ident(name) = &arm.pattern.kind {
                    self.bind_whole(&arm.pattern, arm.guard.is_some(), name, &scrutinee_op, &scrutinee_ty);
                }

                self.pattern_bound(&arm.pattern, scrutinee, &scrutinee_ty);
            }

            if let Some(guard_expr) = &arm.guard {
                let (guard_val, _) = self.lower_expr(guard_expr)?;
                let guard_pass = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: guard_val,
                    then_block: guard_pass,
                    else_block: next_arm,
                }));
                self.builder.switch_to_block(guard_pass);
            }

            let (body_val, arm_ty) = self.lower_arm_body(arm)?;

            if self.builder.current_block_unterminated() {
                // The first arm that reaches the merge says what the value is: one
                // that leaves (`0 => break`) has no value to give it.
                if !self.leaves(&arm.body) {
                    result_ty.get_or_insert(arm_ty);
                }
                self.assign_arm_result(result_local, body_val, arm.body.span);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: merge_block,
                }));
            }

            if next_arm != no_match {
                self.builder.switch_to_block(next_arm);
            }
        }

        self.builder.switch_to_block(merge_block);
        Ok(self.match_result(result_local, result_ty.unwrap_or(MirType::Void)))
    }

    /// Read each field a struct pattern names into a local of its own: a
    /// test needs the value and so does a binding. Nothing for any other
    /// pattern.
    fn struct_field_reads<'p>(&mut self, val: &MirOperand, val_ty: &MirType, pattern: &'p Pattern) -> Vec<FieldRead<'p>> {
        use rask_ast::expr::PatternKind;
        let mut reads: Vec<FieldRead> = Vec::new();
        let PatternKind::Struct { fields, .. } = &pattern.kind else { return reads };
        for (field_name, _, field_pat) in fields {
            let Some((field_idx, field_layout)) = self.struct_field(val_ty, field_name) else {
                continue;
            };
            let field_ty = self.ctx.type_to_mir(&field_layout.ty);
            // Named for the binding when there is one, so debug info and the
            // local's name agree.
            let local_name = match &field_pat.kind {
                PatternKind::Ident(binding) if self.pattern_binds(field_pat) => binding.clone(),
                _ => format!("__field_{}", field_name),
            };
            let local = self.builder.alloc_local(local_name, field_ty.clone());
            let fl = field_layout.clone();
            self.read_layout_field(local, val.clone(), field_idx as u32, &fl, &field_ty, fl.offset);
            reads.push(FieldRead { local, ty: field_ty, checked: fl.ty.clone(), pattern: field_pat });
        }
        reads
    }

    /// Test each field of a struct pattern that can fail, in order, branching
    /// to `fail` at the first that does. Carries on in the block where they
    /// all passed. A field that only binds, or is `_`, has nothing to test.
    fn emit_field_tests(&mut self, reads: &[FieldRead], fail: BlockId) -> Result<(), LoweringError> {
        for read in reads {
            let value = MirOperand::Local(read.local);
            self.emit_subpattern_test(&value, &read.ty, Some(&read.checked), read.pattern, fail)?;
        }
        Ok(())
    }

    /// The names a struct pattern's fields bind, which the arm body reads.
    fn bind_field_reads(&mut self, reads: &[FieldRead]) {
        use rask_ast::expr::PatternKind;
        for read in reads {
            match &read.pattern.kind {
                PatternKind::Ident(binding) if self.pattern_binds(read.pattern) => {
                    self.meta_mut(binding.as_str()).checked_type = Some(read.checked.clone());
                    self.locals.insert(binding.clone(), (read.local, read.ty.clone()));
                }
                PatternKind::TypePat { .. } => {
                    self.bind_field_type_pattern(
                        &MirOperand::Local(read.local), &read.ty, Some(&read.checked), read.pattern,
                    );
                }
                PatternKind::Constructor { .. } | PatternKind::Struct { .. } | PatternKind::Tuple(_) => {
                    self.bind_pattern_fields(
                        read.pattern, MirOperand::Local(read.local), None, false, &read.ty, Some(&read.checked),
                    );
                }
                _ => {}
            }
        }
    }

    /// `p is Point(x: 0, y)` on a plain struct, as jumps: read each field
    /// the pattern names, test the ones that can fail (a failure goes to
    /// `on_false`), bind the rest and go on to `on_true`.
    pub(super) fn lower_struct_is_to(
        &mut self,
        scrutinee: &Expr,
        val: MirOperand,
        val_ty: MirType,
        pattern: &rask_ast::expr::Pattern,
        on_true: BlockId,
        on_false: BlockId,
    ) -> Result<(), LoweringError> {
        use rask_ast::expr::PatternKind;
        if !matches!(&pattern.kind, PatternKind::Struct { .. }) {
            unreachable!("lower_struct_is_to takes a struct pattern");
        }
        let reads = self.struct_field_reads(&val, &val_ty, pattern);
        self.emit_field_tests(&reads, on_false)?;
        self.bind_field_reads(&reads);
        self.pattern_bound(pattern, scrutinee, &val_ty);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: on_true }));
        Ok(())
    }

    /// A struct field's index and layout by name.
    pub(super) fn struct_field(
        &self,
        ty: &MirType,
        field_name: &str,
    ) -> Option<(usize, rask_layout::FieldLayout)> {
        let MirType::Struct(crate::types::StructLayoutId { id, .. }) = ty else {
            return None;
        };
        let layout = self.ctx.struct_layouts.get(*id as usize)?;
        layout
            .fields
            .iter()
            .enumerate()
            .find(|(_, f)| f.name == field_name)
            .map(|(i, f)| (i, f.clone()))
    }

    pub(super) fn lower_scalar_chain_match(
        &mut self,
        scrutinee_op: MirOperand,
        scrutinee_ty: MirType,
        arms: &[rask_ast::expr::MatchArm],
        is_stmt: bool,
    ) -> Result<TypedOperand, LoweringError> {
        use rask_ast::expr::PatternKind;

        let merge_block = self.builder.create_block();
        let arm_body_blocks: Vec<BlockId> = arms.iter().map(|_| self.builder.create_block()).collect();
        let result_local = self.match_result_slot(is_stmt);
        let mut result_ty: Option<MirType> = None;

        let no_match = self.no_arm_matched_block();
        for (i, arm) in arms.iter().enumerate() {
            let next_arm = if i + 1 < arms.len() {
                self.builder.create_block()
            } else {
                no_match
            };

            // Catch-all patterns jump straight to the body. A constant
            // tests one value, so it isn't one.
            let is_catch_all = match &arm.pattern.kind {
                PatternKind::Wildcard => true,
                PatternKind::Ident(_) => !self.pattern_constant(&arm.pattern),
                _ => false,
            };

            if !is_catch_all {
                // Build the condition by OR-ing the condition of each alternative.
                let alts = flatten_pattern_alternatives(&arm.pattern);
                let pass = arm_body_blocks[i];

                let n = alts.len();
                for (j, alt) in alts.into_iter().enumerate() {
                    let last = j + 1 == n;
                    let on_fail = if last { next_arm } else { self.builder.create_block() };
                    self.emit_pattern_test(&scrutinee_op, alt, pass, on_fail)?;
                    if !last {
                        self.builder.switch_to_block(on_fail);
                    }
                }
            } else {
                // Unconditional pass.
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: arm_body_blocks[i],
                }));
            }

            // Body of this arm.
            self.builder.switch_to_block(arm_body_blocks[i]);

            // Bind the scrutinee to a catch-all identifier if present.
            if let (PatternKind::Ident(name), true) = (&arm.pattern.kind, is_catch_all) {
                // Scalar matches don't involve enums — just bind the value.
                self.bind_whole(&arm.pattern, arm.guard.is_some(), name, &scrutinee_op, &scrutinee_ty);
            }

            if let Some(guard_expr) = &arm.guard {
                let (guard_val, _) = self.lower_expr(guard_expr)?;
                let guard_pass = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: guard_val,
                    then_block: guard_pass,
                    else_block: next_arm,
                }));
                self.builder.switch_to_block(guard_pass);
            }

            let (body_val, arm_ty) = self.lower_arm_body(arm)?;

            if self.builder.current_block_unterminated() {
                // The first arm that reaches the merge says what the value is: one
                // that leaves (`0 => break`) has no value to give it.
                if !self.leaves(&arm.body) {
                    result_ty.get_or_insert(arm_ty);
                }
                self.assign_arm_result(result_local, body_val, arm.body.span);
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: merge_block,
                }));
            }

            if next_arm != no_match {
                self.builder.switch_to_block(next_arm);
            }
        }

        self.builder.switch_to_block(merge_block);
        Ok(self.match_result(result_local, result_ty.unwrap_or(MirType::Void)))
    }

    /// Emit a boolean test for a non-Or pattern and branch accordingly.
    pub(super) fn emit_pattern_test(
        &mut self,
        scrutinee_op: &MirOperand,
        pattern: &rask_ast::expr::Pattern,
        pass_block: BlockId,
        fail_block: BlockId,
    ) -> Result<(), LoweringError> {
        use rask_ast::expr::PatternKind;

        let cond_local = self.builder.alloc_temp(MirType::Bool);
        match &pattern.kind {
            PatternKind::Literal(lit_expr) => {
                let is_equal = self.emit_literal_eq(scrutinee_op, lit_expr)?;
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: cond_local,
                    rvalue: MirRValue::Use(MirOperand::Local(is_equal)),
                }));
            }
            PatternKind::Range { start, end } => {
                let (start_op, _) = self.lower_expr(start)?;
                let (end_op, _) = self.lower_expr(end)?;

                // scrutinee >= start
                let lo_local = self.builder.alloc_temp(MirType::Bool);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: lo_local,
                    rvalue: MirRValue::BinaryOp {
                        op: crate::BinOp::Ge,
                        left: scrutinee_op.clone(),
                        right: start_op,
                    },
                }));

                // Short-circuit: if lo is false, skip the hi check.
                let hi_block = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(lo_local),
                    then_block: hi_block,
                    else_block: fail_block,
                }));
                self.builder.switch_to_block(hi_block);

                // scrutinee <= end
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: cond_local,
                    rvalue: MirRValue::BinaryOp {
                        op: crate::BinOp::Le,
                        left: scrutinee_op.clone(),
                        right: end_op,
                    },
                }));
            }
            PatternKind::Ident(name) if self.pattern_constant(pattern) => {
                let is_equal = self.emit_constant_eq(scrutinee_op, pattern.id, name)?;
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: cond_local,
                    rvalue: MirRValue::Use(MirOperand::Local(is_equal)),
                }));
            }
            PatternKind::Wildcard | PatternKind::Ident(_) => {
                // Unconditional pass — caller should have handled this.
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: pass_block,
                }));
                return Ok(());
            }
            _ => {
                // Unsupported scalar sub-pattern: always fail to stay safe.
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: fail_block,
                }));
                return Ok(());
            }
        }

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(cond_local),
            then_block: pass_block,
            else_block: fail_block,
        }));
        Ok(())
    }

    /// `value == literal` as a bool local, for a literal in a pattern. A string
    /// literal compares by content: `==` on two buffers compares their
    /// addresses, so `Has("ab")` never matched `Has("ab")` held in a variant.
    pub(super) fn emit_literal_eq(
        &mut self,
        value: &MirOperand,
        lit: &Expr,
    ) -> Result<crate::LocalId, LoweringError> {
        let (lit_op, _) = self.lower_expr(lit)?;
        let out = self.builder.alloc_temp(MirType::Bool);
        if matches!(&lit.kind, ExprKind::String(_)) {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(out),
                func: FunctionRef::borrowing("rask_string_eq"),
                args: vec![value.clone(), lit_op],
            }));
        } else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: out,
                rvalue: MirRValue::BinaryOp { op: crate::BinOp::Eq, left: value.clone(), right: lit_op },
            }));
        }
        Ok(out)
    }

    /// `value == C` as a bool local, for a constant `C` in a pattern
    /// (type.enums/PM9). The checker only lets through types a literal could
    /// have, so this is the literal comparison with the constant's value in
    /// the literal's place: by content for a string, by value otherwise.
    pub(super) fn emit_constant_eq(
        &mut self,
        value: &MirOperand,
        node: rask_ast::NodeId,
        name: &str,
    ) -> Result<crate::LocalId, LoweringError> {
        // A dependency's const (`LIMIT` in its own code, `libpkg.LIMIT`
        // anywhere) by what the name resolved to; `u8.MAX` is a numeric
        // type's constant; anything else a module's.
        let constant = match (self.ctx.const_key_at(node), name.split_once('.')) {
            (Some(key), _) => self.materialize_module_const(key)?.map(|(local, ty)| (MirOperand::Local(local), ty)),
            (None, Some((ty, field))) => super::expr::primitive_type_constant(ty, field, self.ctx.target()),
            (None, None) => self.materialize_module_const(name)?.map(|(local, ty)| (MirOperand::Local(local), ty)),
        };
        let Some((constant, ty)) = constant else {
            return Err(LoweringError::InvalidConstruct(format!(
                "pattern `{name}` was checked as a constant, but no constant has that name here"
            )));
        };
        let out = self.builder.alloc_temp(MirType::Bool);
        // A buffer is a string here: the checker turns `bytes` away.
        if ty == MirType::Buffer {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(out),
                func: FunctionRef::borrowing("rask_string_eq"),
                args: vec![value.clone(), constant],
            }));
        } else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: out,
                rvalue: MirRValue::BinaryOp { op: crate::BinOp::Eq, left: value.clone(), right: constant },
            }));
        }
        Ok(out)
    }

    /// A variant pattern the checker resolved that the scrutinee's layout
    /// doesn't have: a lowering bug, said as one rather than switched on a
    /// made-up tag.
    fn no_such_variant(name: &str, scrutinee_ty: &MirType) -> LoweringError {
        LoweringError::InvalidConstruct(format!(
            "pattern `{name}` names no variant of the matched value's type `{scrutinee_ty:?}`"
        ))
    }

    /// An arm whose pattern takes the whole scrutinee (`other => eat(other)`)
    /// is where an ensure on the scrutinee stands down: here, past the guard,
    /// before the body runs and can leave by `return` or `try`.
    ///
    /// A guarded arm whose pattern names the whole value binds it here,
    /// once the guard has passed (`bind_whole` gave the guard a view).
    ///
    /// So does a guarded arm's name for a resource inside the value. The
    /// guard read it under an unnamed local, which takes nothing: bound for
    /// real before the guard, `Three.One(c) if c.id > 5` had taken `c` out
    /// of the value when the guard failed, and the next arm's `Three.One(c)`
    /// took it again, leaving the first `c` owed (#2711).
    fn lower_arm_body(&mut self, arm: &rask_ast::expr::MatchArm) -> Result<TypedOperand, LoweringError> {
        self.mark_consumed_at(arm.pattern.id);
        if let (Some(_), rask_ast::expr::PatternKind::Ident(name)) = (&arm.guard, &arm.pattern.kind) {
            if let Some((view, ty)) = self.guard_views.remove(&arm.pattern.id) {
                let scrutinee_op = MirOperand::Local(view);
                self.bind_whole(&arm.pattern, false, name, &scrutinee_op, &ty);
            }
        }
        if arm.guard.is_some() {
            let mut seen = std::collections::HashSet::new();
            for name in arm.pattern.bound_names() {
                if !seen.insert(name) {
                    continue;
                }
                let Some((read, ty)) = self.locals.get(name).cloned() else { continue };
                if !self.builder.is_linear(read) {
                    continue;
                }
                let bound = self.builder.alloc_local(name.to_string(), ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: bound,
                    rvalue: MirRValue::Use(MirOperand::Local(read)),
                }));
                self.builder.hand_binding_on(read, bound);
                if let Some(shown) = self.linear_bindings.remove(&read) {
                    self.linear_bindings.insert(bound, shown);
                }
                self.locals.insert(name.to_string(), (bound, ty));
            }
        }
        let lowered = self.lower_expr(&arm.body);
        if let Some(outer) = self.arm_names.clone() {
            self.restore_names(outer);
        }
        lowered
    }

    /// Bind `name` to the whole scrutinee, for an arm whose pattern is that
    /// one name (`other => …`).
    ///
    /// An arm that takes the scrutinee variable (`TypedProgram::moving_reads`
    /// holds the pattern) takes it out of a slot that isn't the frame's own,
    /// leaving the slot empty; the other arms leave it alone.
    /// `match t { Tok.Num(n) => …, other => out.push(other) }` gives `t`
    /// away only when `other` is the arm that runs.
    ///
    /// A guarded arm's guard gets an unnamed view, and `lower_arm_body`
    /// binds the name for real once the guard has passed. Binding it before
    /// the guard handed the value to `other` even when the guard failed and
    /// a later arm ran: `match s { other if ok(other) => keep(other), _ => {} }`
    /// left `s` given away on the `_` arm.
    fn bind_whole(&mut self, pat: &Pattern, guarded: bool, name: &str, scrutinee_op: &MirOperand, ty: &MirType) {
        if guarded {
            let view = self.builder.alloc_temp(ty.clone());
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: view,
                rvalue: MirRValue::Use(scrutinee_op.clone()),
            }));
            self.carry_view(view, name, scrutinee_op, pat.span);
            self.locals.insert(name.to_string(), (view, ty.clone()));
            self.guard_views.insert(pat.id, (view, ty.clone()));
            return;
        }
        let taken = if self.ctx.moving_reads.contains(&pat.id) { self.take_matched_var() } else { None };
        let bind_local = self.builder.alloc_local(name.to_string(), ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: bind_local,
            rvalue: MirRValue::Use(taken.unwrap_or_else(|| scrutinee_op.clone())),
        }));
        self.carry_view(bind_local, name, scrutinee_op, pat.span);
        self.locals.insert(name.to_string(), (bind_local, ty.clone()));
    }

    fn take_matched_var(&mut self) -> Option<MirOperand> {
        let (read, name, id, ty) = self.matched_var.clone()?;
        let ty = self.meta(&name).and_then(|m| m.scalar_through_ptr.clone()).unwrap_or(ty);
        self.take_given_away(read, id, &name, &ty).map(|(op, _)| op)
    }

    /// Called once a pattern's names are bound out of `scrutinee`.
    ///
    /// A box a pattern reads out of an aggregate still belongs to it:
    /// `match *l { Cons(_, rest) => … }` borrows `rest` (mem.heap/HP3). A
    /// wrapper is not an aggregate, so a box matched out of `T?` or `T or E`
    /// moves, and a name bound to the whole value is the whole value.
    ///
    /// A Copy value bound out of borrowed storage gets references of its
    /// own. `match v[0] { Slot.Full(l) => … }` copies `l` out of the slot,
    /// the same as `let l = …` does, so it is retained the same way
    /// (`retain_bound_copy`): otherwise `v[0] = Slot.Empty` in the arm freed
    /// the strings `l` was reading.
    pub(super) fn pattern_bound(
        &mut self,
        pattern: &rask_ast::expr::Pattern,
        scrutinee: &Expr,
        scrutinee_ty: &MirType,
    ) {
        let checked = self.ctx.lookup_raw_type(scrutinee.id).map(std::borrow::Cow::into_owned);
        self.note_parts(pattern, scrutinee, scrutinee_ty, checked.as_ref());
        if let Some(ty) = checked.as_ref().filter(|_| self.owns_scrutinee(scrutinee)) {
            let mut bound = Vec::new();
            self.pattern_binding_types(pattern, scrutinee_ty, ty, &mut bound);
            bound.retain(|(_, t)| self.part_owes(t));
            self.note_linear_bindings(&bound);
            let mut dropped = Vec::new();
            self.unnamed_linear(pattern, scrutinee_ty, ty, &mut dropped);
            for part in dropped {
                self.builder.note_dropped_part(part);
            }
        }
        self.view_bindings(pattern, scrutinee, scrutinee_ty, checked.as_ref());
        if let Some(ty) = checked.as_ref().filter(|t| !matches!(t, Type::Result { .. })) {
            if !matches!(pattern.kind, rask_ast::expr::PatternKind::Ident(_)) {
                let mut bound = Vec::new();
                self.pattern_binding_types(pattern, scrutinee_ty, ty, &mut bound);
                for (name, ty) in bound {
                    let Some((local, local_ty)) = self.locals.get(&name).cloned() else { continue };
                    let boxed = match &local_ty {
                        MirType::Heap(_) => true,
                        MirType::Option(t) => matches!(**t, MirType::Heap(_)),
                        _ => false,
                    };
                    if boxed {
                        self.note_box_binding(local, &name, scrutinee, Some(&ty));
                    }
                }
            }
        }
        // `match s.next { Heap<Step> as n => … }` reads the box where `s`
        // keeps it, the same as `s.next? as n` (#1791).
        if let (rask_ast::expr::PatternKind::TypePat { binding: Some(name), .. }, Some(ty)) = (&pattern.kind, checked.as_ref()) {
            if let Some((local, MirType::Heap(_))) = self.locals.get(name).cloned() {
                if self.holds_in_place(scrutinee) {
                    let mut bound = Vec::new();
                    self.pattern_binding_types(pattern, scrutinee_ty, ty, &mut bound);
                    let payload = bound.into_iter().next().map(|(_, t)| t).or_else(|| ty.as_option().cloned());
                    self.note_box_binding(local, name, scrutinee, payload.as_ref());
                }
            }
        }
        if !self.reads_borrowed_storage(scrutinee) {
            return;
        }
        let Some(ty) = self.ctx.lookup_raw_type(scrutinee.id).map(std::borrow::Cow::into_owned) else { return };
        let mut bound = Vec::new();
        self.pattern_binding_types(pattern, scrutinee_ty, &ty, &mut bound);
        for (name, ty) in bound {
            if let Some((local, _)) = self.locals.get(&name).cloned() {
                self.retain_bound_copy(local, &ty);
            }
        }
    }

    /// Names a pattern binds out of storage something else keeps view that
    /// storage, as `let (a, b) = …` does there: handing one on would leave
    /// the keeper holding it too. `rows.find(…)? as m`, `State.Running(job)`
    /// over `self.state`, `Pq(a, b)` over `v[0]`, over `let e = o.inner` or
    /// over a `mutate` parameter. A struct or tuple part views the field it
    /// reads (`v[0].a`); a payload views what the scrutinee views, under
    /// its bound name.
    fn view_bindings(&mut self, pattern: &Pattern, scrutinee: &Expr, scrutinee_ty: &MirType, checked: Option<&Type>) {
        if matches!(pattern.kind, rask_ast::expr::PatternKind::Ident(_)) {
            return;
        }
        let Some(ty) = checked.map(Type::peel_heap) else { return };
        let carried = self
            .viewing_local(scrutinee)
            .and_then(|t| self.builder.view(t))
            .filter(|v| !matches!(v.kind, crate::ViewKind::Box { .. }))
            .cloned();
        // A payload is judged here out of a view or a `mutate` parameter;
        // out of a borrowed one the move check reports it (E0899).
        let mut payloads = carried.is_some();
        let held = carried.or_else(|| {
            let ExprKind::Ident(root) = &scrutinee.kind else { return None };
            let &(l, _) = self.locals.get(root)?;
            payloads = self.builder.mutate_param(l);
            self.builder.lent(l).then(|| crate::View {
                path: root.clone(),
                root: root.clone(),
                ty: String::new(),
                at: scrutinee.span,
                bound: None,
                mutable: false,
                kind: crate::ViewKind::Field,
                bound_out_of: None,
                by_instance: false,
            })
        });
        let Some(held) = held else { return };
        let mut bound = Vec::new();
        self.pattern_binding_types(pattern, scrutinee_ty, ty, &mut bound);
        let mut fields = Vec::new();
        self.bound_field_paths(pattern, ty, &held.path, &mut fields);
        for (name, t) in bound {
            if self.ctx.is_copy(&t) || self.ctx.type_defs.is_linear_value(&t) || self.ctx.is_link_type(&t) {
                continue;
            }
            let Some(&(local, _)) = self.locals.get(&name) else { continue };
            if self.builder.is_own_copy(local) {
                continue;
            }
            // A payload has no place of its own to write: the name is how
            // the program reaches it.
            let field = fields.iter().find(|(n, _)| *n == name).map(|(_, p)| p.clone());
            if field.is_none() && !payloads {
                continue;
            }
            let bound_out_of = field.is_none().then(|| held.path.clone());
            let path = field.unwrap_or_else(|| name.clone());
            let ty = self.ctx.type_defs.display_type_names(&t).to_string();
            self.builder.note_view(local, crate::View { path, ty, bound: Some((name, pattern.span)), bound_out_of, ..held.clone() });
        }
    }

    /// Whether matching `scrutinee` hands its value to the pattern: a
    /// temporary (`open(2)? as c`), or a linear variable, whose variant
    /// test settles it. Storage read in place (`p.a`, `v[0]`, a view)
    /// still belongs to its owner.
    pub(super) fn owns_scrutinee(&self, scrutinee: &Expr) -> bool {
        match &scrutinee.kind {
            ExprKind::Ident(name) => self.locals.get(name).is_some_and(|&(l, _)| self.builder.is_linear(l)),
            // A part the variable owes on its own, `s.c` of a `take s:
            // Spot`: the pattern takes it out.
            ExprKind::Field { .. } => {
                let mut names = Vec::new();
                let mut cur = scrutinee;
                while let ExprKind::Field { object, field, .. } = &cur.kind {
                    names.push(field.as_str());
                    cur = object;
                }
                let ExprKind::Ident(root) = &cur.kind else { return false };
                names.reverse();
                let shown = format!("{root}.{}", names.join("."));
                self.locals.get(root).is_some_and(|&(l, _)| self.builder.owes_part(l, &shown))
            }
            ExprKind::Index { .. } => false,
            _ => !self.expr_views.contains_key(&scrutinee.id),
        }
    }

    /// What a linear variable `name` of type `ty` owes.
    pub(super) fn owed(&self, ty: &Type, name: &str) -> crate::Owed {
        crate::Owed {
            consume: self.ctx.type_defs.consume_calls(ty, name),
            opaque: self.ctx.type_defs.opaque_linear_shape(ty),
            discarded: None,
            variants: self.variant_debts(ty),
        }
    }

    /// Each variant's tag and whether its payload holds something owed;
    /// empty for a type with no variants.
    /// `part` was read out of `whole` as the only payload of the variant
    /// `whole` was tested to hold. When `whole` is a variable that must be
    /// consumed, or such a part itself, record what `part`'s own variants
    /// owe, so a test of `part`'s tag can prove the variable empty.
    pub(super) fn note_sole_part(&mut self, whole: &MirOperand, part: crate::LocalId, checked: Option<&Type>) {
        let MirOperand::Local(w) = whole else { return };
        let Some(checked) = checked else { return };
        if !self.builder.is_linear(*w) && !self.builder.has_part_variants(*w) {
            return;
        }
        let variants = self.variant_debts(checked);
        if !variants.is_empty() {
            self.builder.note_part_variants(part, variants);
        }
    }

    pub(super) fn variant_debts(&self, ty: &Type) -> Vec<(u64, bool)> {
        use rask_stdlib::wrappers::{ABSENT_TAG, PRESENT_TAG};
        let linear = |t: &Type| self.ctx.type_defs.is_linear_value(t);
        match ty {
            // `T?` is a `Result` whose error is `none`, which owes nothing.
            Type::Result { ok, err } => vec![
                (PRESENT_TAG as u64, linear(ok)),
                (ABSENT_TAG as u64, linear(err)),
            ],
            _ => self
                .ctx
                .enum_of(ty)
                .map(|(_, layout)| {
                    layout.variants.iter().map(|v| (v.tag, v.fields.iter().any(|f| linear(&f.ty)))).collect()
                })
                .unwrap_or_default(),
        }
    }

    /// The linear bindings of a pattern over an owned scrutinee are owed
    /// themselves (mem.linear/L5).
    pub(super) fn note_linear_bindings(&mut self, bound: &[(String, Type)]) {
        for (name, ty) in bound {
            if !self.ctx.type_defs.is_linear_value(ty) {
                continue;
            }
            if let Some(&(local, _)) = self.locals.get(name) {
                self.builder.note_linear(local, self.owed(ty, name));
                self.linear_bindings.insert(local, self.ctx.type_defs.display_type_names(ty).to_string());
                let debts = self.field_debts(ty, 0);
                self.note_field_debts(local, name, debts);
            }
        }
    }

    /// The field paths inside `ty` that owe a consume each, as MIR field
    /// indices and as names; empty when `ty` owes as a whole. A plain struct
    /// holding two resources owes each one separately, so closing `p.a`
    /// leaves `p.b` owed; a tuple's elements likewise. A `@resource` is the
    /// obligation itself, and an optional or enum keeps the whole-value
    /// obligation.
    pub(super) fn field_debts(&self, ty: &Type, depth: u32) -> Vec<(Vec<u32>, Vec<String>, Type)> {
        if let Type::Tuple(elems) = ty {
            if depth > 8 {
                return Vec::new();
            }
            let mut out = Vec::new();
            for (index, ety) in elems.iter().enumerate().filter(|(_, t)| self.ctx.type_defs.is_linear_value(t)) {
                let inner = self.field_debts(ety, depth + 1);
                if inner.is_empty() {
                    out.push((vec![index as u32], vec![index.to_string()], ety.clone()));
                }
                for (mut at, mut names, t) in inner {
                    at.insert(0, index as u32);
                    names.insert(0, index.to_string());
                    out.push((at, names, t));
                }
            }
            return out;
        }
        let id = match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => *id,
            _ => return Vec::new(),
        };
        if depth > 8 || self.ctx.type_defs.is_resource_type_by_id(id) {
            return Vec::new();
        }
        let (Some(fields), Some(layout)) = (self.struct_fields_of(ty), self.struct_layout_of(ty)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (name, fty) in &fields {
            if !self.ctx.type_defs.is_linear_value(fty) {
                continue;
            }
            let Some(index) = layout.fields.iter().position(|f| f.name == *name) else { return Vec::new() };
            let inner = self.field_debts(fty, depth + 1);
            if inner.is_empty() {
                out.push((vec![index as u32], vec![name.clone()], fty.clone()));
            }
            for (mut at, mut names, t) in inner {
                at.insert(0, index as u32);
                names.insert(0, name.clone());
                out.push((at, names, t));
            }
        }
        out
    }

    pub(super) fn note_field_debts(&mut self, owner: crate::LocalId, name: &str, debts: Vec<(Vec<u32>, Vec<String>, Type)>) {
        for (path, names, t) in debts {
            let shown = format!("{name}.{}", names.join("."));
            let ty = self.ctx.type_defs.display_type_names(&t).to_string();
            let empty_tags = self.empty_tags(&t);
            let payloads = self.owing_payloads(&t);
            let one = |payload| crate::FieldDebt {
                owner,
                path: path.clone(),
                shown: shown.clone(),
                ty: ty.clone(),
                empty_tags: empty_tags.clone(),
                payload,
            };
            if payloads.is_empty() {
                self.builder.note_field_debt(one(None));
            }
            for p in payloads {
                self.builder.note_field_debt(one(Some(p)));
            }
        }
    }

    /// The payloads of a `ty` that hold what it owes, each under its tag:
    /// an optional's `some`, a result's ok and err, an enum variant's
    /// resource fields.
    fn owing_payloads(&self, ty: &Type) -> Vec<crate::OwedPayload> {
        let payload = |tag, at, ty, empty_tags| crate::OwedPayload { tag, at, ty, empty_tags };
        match self.ctx.type_to_mir(ty) {
            MirType::Option(inner) => {
                let empty = ty.as_option().map(|t| self.empty_tags(t)).unwrap_or_default();
                vec![payload(0, 0, *inner, empty)]
            }
            MirType::Result { ok, err } => {
                let (ok_empty, err_empty) = match ty {
                    Type::Result { ok, err } => (self.empty_tags(ok), self.empty_tags(err)),
                    _ => (Vec::new(), Vec::new()),
                };
                vec![payload(0, 0, *ok, ok_empty), payload(1, 0, *err, err_empty)]
            }
            MirType::Enum(_) => {
                let Some((_, layout)) = self.ctx.enum_of(ty) else { return Vec::new() };
                let mut out = Vec::new();
                for v in &layout.variants {
                    for (at, f) in v.fields.iter().enumerate() {
                        if self.ctx.type_defs.is_linear_value(&f.ty) {
                            out.push(payload(v.tag, at as u32, self.ctx.type_to_mir(&f.ty), self.empty_tags(&f.ty)));
                        }
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// Whether a part of this type, read out of an aggregate by a pattern,
    /// is owed by the reader. A `Heap<T>` (or `Heap<T>?`) slot isn't: storing
    /// it consumed it, and the aggregate's release frees the block, which is
    /// what makes `Cons(i64, Heap<List>)` free its whole chain. A `@resource`
    /// is: nothing but an explicit consume ever closes one.
    pub(super) fn part_owes(&self, ty: &Type) -> bool {
        let heap_slot = ty.heap_payload().is_some() || ty.as_option().is_some_and(|t| t.heap_payload().is_some());
        !heap_slot && self.ctx.type_defs.is_linear_value(ty)
    }

    /// Where `pattern` matches a linear value and names nothing for it: a
    /// `_`, a bare variant name, a field a `..` leaves out, a type test
    /// with no binding. Over an owned scrutinee each one drops it.
    fn unnamed_linear(&self, pattern: &Pattern, mir_ty: &MirType, ty: &Type, out: &mut Vec<crate::DroppedPart>) {
        use rask_ast::expr::PatternKind;
        use crate::{DropPosition, DroppedPart};
        let linear = |t: &Type| self.part_owes(t);
        let shown = |t: &Type| self.ctx.type_defs.display_type_names(t).to_string();
        let push = |out: &mut Vec<DroppedPart>, position, t: &Type, at| out.push(DroppedPart { position, ty: shown(t), at });
        match &pattern.kind {
            PatternKind::Wildcard if linear(ty) => push(out, DropPosition::Whole, ty, pattern.span),
            PatternKind::Ident(name) => match self.pattern_target(pattern) {
                Some(rask_types::PatternTarget::Variant { variant, .. }) => {
                    let payload = self.enum_variant_payload(ty, variant).map(|(_, p)| p).unwrap_or_default();
                    for (index, t) in payload.iter().enumerate().filter(|(_, t)| linear(t)) {
                        let position = DropPosition::Unnamed { variant: name.clone(), index, arity: payload.len() };
                        push(out, position, t, pattern.span);
                    }
                }
                Some(rask_types::PatternTarget::Side { err, .. }) => {
                    if let Type::Result { ok, err: e } = ty {
                        let side = if *err { e } else { ok };
                        if linear(side) {
                            // The written name is resolved away (`File#190`); the type reads the same.
                            push(out, DropPosition::TypeTest { name: shown(side) }, side, pattern.span);
                        }
                    }
                }
                _ => {}
            },
            PatternKind::TypePat { ty: written, binding: None } => {
                let name = super::type_pat_name(written);
                if let (Type::Result { ok, err }, Ok(err_side)) = (ty, self.pattern_is_err_side(pattern, &name, mir_ty)) {
                    let side = if err_side { err } else { ok };
                    if linear(side) {
                        push(out, DropPosition::TypeTest { name: shown(side) }, side, pattern.span);
                    }
                }
            }
            PatternKind::Constructor { name, fields, .. } => {
                let Some((_, payload)) = self.enum_variant_payload(ty, name) else { return };
                for (index, (pat, t)) in fields.iter().zip(payload.iter()).enumerate() {
                    if matches!(pat.kind, PatternKind::Wildcard) {
                        if linear(t) {
                            let position = DropPosition::Field { constructor: name.clone(), field: None, index: Some(index) };
                            push(out, position, t, pat.span);
                        }
                    } else {
                        self.unnamed_linear(pat, &self.ctx.type_to_mir(t), t, out);
                    }
                }
            }
            PatternKind::Struct { name, fields, rest, .. } => {
                let named: Vec<(String, Type)> = match self.enum_variant_payload(ty, name) {
                    Some((Some(names), payload)) => names.into_iter().zip(payload).collect(),
                    Some((None, _)) => return,
                    None => match self.struct_fields_of(ty) {
                        Some(fields) => fields,
                        None => return,
                    },
                };
                let field_position =
                    |f: &str| DropPosition::Field { constructor: name.clone(), field: Some(f.to_string()), index: None };
                for (field_name, _, pat) in fields {
                    let Some((_, t)) = named.iter().find(|(n, _)| n == field_name) else { continue };
                    if matches!(pat.kind, PatternKind::Wildcard) {
                        if linear(t) {
                            push(out, field_position(field_name), t, pat.span);
                        }
                    } else {
                        self.unnamed_linear(pat, &self.ctx.type_to_mir(t), t, out);
                    }
                }
                if *rest {
                    for (field_name, t) in &named {
                        if linear(t) && !fields.iter().any(|(n, _, _)| n == field_name) {
                            push(out, field_position(field_name), t, pattern.span);
                        }
                    }
                }
            }
            PatternKind::Tuple(pats) => {
                let Type::Tuple(elems) = ty else { return };
                for (pat, t) in pats.iter().zip(elems) {
                    self.unnamed_linear(pat, &self.ctx.type_to_mir(t), t, out);
                }
            }
            PatternKind::Or(alts) => {
                for alt in alts {
                    self.unnamed_linear(alt, mir_ty, ty, out);
                }
            }
            _ => {}
        }
    }

    /// Record what `pattern` binds out of a variable's storage (`s`,
    /// `s.val`, `rows[0]`), so the ownership check can tell whose it is.
    /// A `T or E` counts like any other storage, in a field, an element or
    /// a variable: `match s.c { Conn as c => … }` binds `s`'s `Conn`, and
    /// `r is Vec<string> as v` in `for r in results` reads `v` out of a lent
    /// item, where taking `v` would free it twice (#2152).
    fn note_parts(
        &mut self,
        pattern: &rask_ast::expr::Pattern,
        scrutinee: &Expr,
        scrutinee_ty: &MirType,
        checked: Option<&Type>,
    ) {
        let Some(ty) = checked else { return };
        let mut bound = Vec::new();
        self.pattern_binding_types(pattern, scrutinee_ty, ty, &mut bound);
        let names: Vec<String> = bound.into_iter().map(|(n, _)| n).collect();
        // `match p { Pq(a, b) => … }`: `a` is `p.a`, a field that can be
        // refilled on its own. A payload or an optional's value has no
        // such place, so its name stays the name.
        let mut fields = Vec::new();
        if let Some(place) = Self::place_written(scrutinee) {
            self.bound_field_paths(pattern, ty, &place, &mut fields);
        }
        let whole = matches!(pattern.kind, rask_ast::expr::PatternKind::Ident(_))
            && matches!(scrutinee.kind, rask_ast::expr::ExprKind::Ident(_));
        self.note_parts_shown(scrutinee, &names, pattern.span, &fields, whole);
    }

    /// Record `names`, just bound out of `scrutinee`, as parts of the
    /// variable whose storage `scrutinee` reads.
    pub(super) fn note_parts_named(&mut self, scrutinee: &Expr, names: &[String], at: rask_ast::Span) {
        self.note_parts_shown(scrutinee, names, at, &[], false);
    }

    fn note_parts_shown(&mut self, scrutinee: &Expr, names: &[String], at: rask_ast::Span, fields: &[(String, String)], whole: bool) {
        let Some((var, root, from)) = self.part_root(scrutinee) else { return };
        for bound_name in names {
            let Some(&(local, _)) = self.locals.get(bound_name) else { continue };
            if local != var {
                let shown = fields.iter().find(|(n, _)| n == bound_name).map(|(_, path)| path.clone());
                self.builder.note_part(crate::Part { local, root, from: from.clone(), at, shown, whole });
            }
        }
    }

    /// `p`, `p.inner`: a place written as a variable and its fields.
    pub(super) fn place_written(expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Ident(name) => Some(name.clone()),
            ExprKind::Field { object, field, .. } => Some(format!("{}.{field}", Self::place_written(object)?)),
            _ => None,
        }
    }

    /// The field path each name `pattern` binds reads, through struct and
    /// tuple patterns only: `Pq(a, b)` against `p` gives `a` → `p.a`.
    fn bound_field_paths(&self, pattern: &rask_ast::expr::Pattern, ty: &rask_types::Type, place: &str, out: &mut Vec<(String, String)>) {
        use rask_ast::expr::PatternKind;
        // A `Heap<T>` is matched as the `T` it holds (HP5): its parts are
        // the block's fields, still the box's (#2263).
        let ty = ty.peel_heap();
        match &pattern.kind {
            PatternKind::Ident(name) if !self.pattern_names_variant(pattern) => out.push((name.clone(), place.to_string())),
            PatternKind::Constructor { name, fields, .. } if self.enum_variant_payload(ty, name).is_none() => {
                let Some(named) = self.struct_fields_of(ty) else { return };
                for (pat, (field, field_ty)) in fields.iter().zip(named.iter()) {
                    self.bound_field_paths(pat, field_ty, &format!("{place}.{field}"), out);
                }
            }
            PatternKind::Struct { name, fields, .. } if self.enum_variant_payload(ty, name).is_none() => {
                let Some(named) = self.struct_fields_of(ty) else { return };
                for (field, _, pat) in fields {
                    if let Some((_, field_ty)) = named.iter().find(|(n, _)| n == field) {
                        self.bound_field_paths(pat, field_ty, &format!("{place}.{field}"), out);
                    }
                }
            }
            PatternKind::Tuple(pats) => {
                let rask_types::Type::Tuple(elems) = ty else { return };
                for (i, (pat, elem)) in pats.iter().zip(elems.iter()).enumerate() {
                    self.bound_field_paths(pat, elem, &format!("{place}.{i}"), out);
                }
            }
            _ => {}
        }
    }

    /// `local` holds `forced!`'s payload, read where `forced` keeps it. For
    /// a loop item or a borrowed parameter that is a part of something only
    /// lent, so handing it to a `take` makes two owners: `parts.push(r!)` in
    /// `for r in results` freed the vector twice (#2152). An owned `forced`
    /// gives the payload away, which lowering already does. `shown` is how
    /// a diagnostic names the read (`r!`, `o ?? …`).
    pub(super) fn note_forced_part(
        &mut self,
        forced: &Expr,
        local: crate::LocalId,
        payload: Option<&Type>,
        at: rask_ast::Span,
        shown: String,
    ) {
        let Some((_, root, from)) = self.part_root(forced) else { return };
        if let Some(ty) = payload.filter(|t| !self.ctx.is_copy(t)) {
            let cause = self.ctx.move_cause_of(ty);
            self.builder.note_moving(local, cause);
        }
        self.builder.note_part(crate::Part { local, root, from, at, shown: Some(shown), whole: false });
    }

    /// The variable whose storage `scrutinee` reads (`s` for `s.val[0]`),
    /// the variable it is a part of in turn, and that one as written.
    fn part_root(&self, scrutinee: &Expr) -> Option<(crate::LocalId, crate::LocalId, String)> {
        let mut base = scrutinee;
        loop {
            match &base.kind {
                ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => base = object,
                // `o!!`, `o!.bag`, `(o ?? x).bag`: the payload is still `o`'s
                // (#2561). A `??` may yield its owned fallback instead, but
                // not knowing which, the read is `o`'s.
                ExprKind::Unwrap { expr, .. } | ExprKind::NullCoalesce { value: expr, .. } => base = expr,
                // `*h` on a `Heap` borrows the block (HP3): what a pattern
                // binds out of it is still `h`'s, as with `match h`.
                ExprKind::Unary { op: rask_ast::expr::UnaryOp::Deref, operand }
                    if self.ctx.lookup_raw_type(operand.id).is_some_and(|t| t.heap_payload().is_some()) =>
                {
                    base = operand
                }
                _ => break,
            }
        }
        let ExprKind::Ident(name) = &base.kind else { return None };
        let &(var, _) = self.locals.get(name)?;
        Some(match self.builder.part(var) {
            Some(p) => (var, p.root, p.from.clone()),
            None => (var, var, name.clone()),
        })
    }

    /// The checker's type for each name `pattern` binds against a value of
    /// type `ty` (`mir_ty` as lowered). A binding the walk can't place is
    /// left out, which costs a retain and never adds one.
    fn pattern_binding_types(
        &self,
        pattern: &rask_ast::expr::Pattern,
        mir_ty: &MirType,
        ty: &rask_types::Type,
        out: &mut Vec<(String, rask_types::Type)>,
    ) {
        use rask_ast::expr::PatternKind;
        // A `Heap<T>` is matched as the `T` it holds (HP5), so what a
        // variant pattern binds out of a borrowed box is as lent as what it
        // binds out of a borrowed `T`. A name bound to the whole value is
        // still the box.
        let peeled = ty.peel_heap();
        let peeled_mir;
        let (mir_ty, ty) = if !matches!(pattern.kind, PatternKind::Ident(_)) && !std::ptr::eq(peeled, ty) {
            peeled_mir = self.ctx.type_to_mir(peeled);
            (&peeled_mir, peeled)
        } else {
            (mir_ty, ty)
        };
        match &pattern.kind {
            PatternKind::Ident(name) => {
                if !self.pattern_names_variant(pattern) {
                    out.push((name.clone(), ty.clone()));
                }
            }
            PatternKind::Constructor { name, fields, .. } => {
                let Some((_, payload)) = self.enum_variant_payload(ty, name) else { return };
                for (pat, field_ty) in fields.iter().zip(payload.iter()) {
                    let field_mir = self.ctx.type_to_mir(field_ty);
                    self.pattern_binding_types(pat, &field_mir, field_ty, out);
                }
            }
            PatternKind::Struct { name, fields, .. } => {
                let named: Vec<(String, rask_types::Type)> = match self.enum_variant_payload(ty, name) {
                    Some((Some(names), payload)) => names.into_iter().zip(payload).collect(),
                    Some((None, _)) => return,
                    None => match self.struct_fields_of(ty) {
                        Some(fields) => fields,
                        None => return,
                    },
                };
                for (field_name, _, pat) in fields {
                    if let Some((_, field_ty)) = named.iter().find(|(n, _)| n == field_name) {
                        let field_mir = self.ctx.type_to_mir(field_ty);
                        self.pattern_binding_types(pat, &field_mir, field_ty, out);
                    }
                }
            }
            PatternKind::Tuple(pats) => {
                let rask_types::Type::Tuple(elems) = ty else { return };
                let mir_elems = match mir_ty {
                    MirType::Tuple(m) => m.clone(),
                    _ => elems.iter().map(|e| self.ctx.type_to_mir(e)).collect(),
                };
                for ((pat, elem), elem_mir) in pats.iter().zip(elems.iter()).zip(mir_elems.iter()) {
                    self.pattern_binding_types(pat, elem_mir, elem, out);
                }
            }
            PatternKind::TypePat { ty: written, binding: Some(name) } => {
                let ty_name = super::type_pat_name(written);
                // An error variant's or a union member's own payload is bound,
                // not the side it sits in.
                if self.deep_result_path(pattern, mir_ty).is_some() {
                    return;
                }
                let rask_types::Type::Result { ok, err } = ty else { return };
                let Ok(err_side) = self.pattern_is_err_side(pattern, &ty_name, mir_ty) else { return };
                let side = if err_side { err } else { ok };
                // On a flat `T? or E`, `T as v` binds the `T` inside the
                // success side's option. Only a written `T?` takes the option.
                let side = match side.as_option() {
                    Some(inner) if !matches!(written, TypeExpr::Optional(_)) => inner,
                    _ => side.as_ref(),
                };
                out.push((name.clone(), side.clone()));
            }
            PatternKind::Or(alts) => {
                if let Some(first) = alts.first() {
                    self.pattern_binding_types(first, mir_ty, ty, out);
                }
            }
            _ => {}
        }
    }

    /// The payload types of variant `variant` of the enum `ty`, instantiated,
    /// with the field names when the variant is struct-shaped.
    fn enum_variant_payload(
        &self,
        ty: &rask_types::Type,
        variant: &str,
    ) -> Option<(Option<Vec<String>>, Vec<rask_types::Type>)> {
        let (id, args) = match ty {
            rask_types::Type::Named(id) => (*id, &[][..]),
            rask_types::Type::Generic { base, args } => (*base, args.as_slice()),
            _ => return None,
        };
        let table = self.ctx.type_defs;
        let rask_types::TypeDef::Enum { type_params, variants, .. } = table.get(id)? else {
            return None;
        };
        let bare = variant.rsplit('.').next().unwrap_or(variant);
        let (_, data) = variants.iter().find(|(v, _)| v == bare)?;
        let subst = rask_check::TypeTable::generic_field_subst(type_params, args);
        let payload = data
            .iter()
            .map(|t| rask_check::TypeTable::substitute_generic_field(t, &subst))
            .collect();
        let names = table
            .struct_variant_fields(id, bare)
            .map(|fields| fields.into_iter().map(|(n, _)| n).collect());
        Some((names, payload))
    }

    /// A struct type's fields, instantiated.
    pub(super) fn struct_fields_of(&self, ty: &rask_types::Type) -> Option<Vec<(String, rask_types::Type)>> {
        let (id, args) = match ty {
            rask_types::Type::Named(id) => (*id, &[][..]),
            rask_types::Type::Generic { base, args } => (*base, args.as_slice()),
            _ => return None,
        };
        let rask_types::TypeDef::Struct { type_params, fields, .. } = self.ctx.type_defs.get(id)? else {
            return None;
        };
        let subst = rask_check::TypeTable::generic_field_subst(type_params, args);
        Some(
            fields
                .iter()
                .map(|(n, t)| (n.clone(), rask_check::TypeTable::substitute_generic_field(t, &subst)))
                .collect(),
        )
    }

    /// Where a `match`'s arms leave their value. A `match` the checker typed
    /// as unit throws its value away, so its arms needn't agree and nothing
    /// gathers them: one slot typed by the first arm got a `string` from one
    /// arm and a struct from the next.
    pub(super) fn match_result_slot(&mut self, is_stmt: bool) -> Option<crate::LocalId> {
        (!is_stmt).then(|| self.builder.alloc_temp(MirType::I64))
    }

    pub(super) fn assign_arm_result(&mut self, slot: Option<crate::LocalId>, value: MirOperand, at: rask_ast::Span) {
        if let Some(dst) = slot {
            self.builder.push_stmt(MirStmt::new(MirStmtKind::Assign {
                dst,
                rvalue: MirRValue::Use(value),
            }, at));
        }
    }

    // The slot was allocated before any arm was lowered, so its type started
    // as a placeholder word. Now that the arms have reported one, give it the
    // real one: assigning an f64 into an `i64` local converts rather than
    // reinterprets, so `match n { 1 => 2.5, _ => 0.0 }` was 2 (#973).
    pub(super) fn match_result(&mut self, slot: Option<crate::LocalId>, ty: MirType) -> TypedOperand {
        match slot {
            Some(local) => {
                self.builder.set_local_type(local, ty.clone());
                (MirOperand::Local(local), ty)
            }
            None => (MirOperand::Constant(MirConst::Int(0)), MirType::Void),
        }
    }
}

/// The type-or-variant name a pattern matches on, if it names one.
pub(crate) fn pattern_name(pattern: &rask_ast::expr::Pattern) -> Option<String> {
    use rask_ast::expr::PatternKind;
    match &pattern.kind {
        PatternKind::Ident(name)
        | PatternKind::Constructor { name, .. }
        | PatternKind::Struct { name, .. } => Some(name.clone()),
        PatternKind::TypePat { ty, .. } => Some(super::type_pat_name(ty)),
        _ => None,
    }
}
