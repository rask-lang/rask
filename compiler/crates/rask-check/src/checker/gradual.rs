// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! A copy of a function per set of argument types (type.gradual GC1, GC18).
//!
//! A non-public function with a parameter whose type isn't written takes the
//! type of whatever each call passes. The function as written is never checked
//! on its own: each call gets an instance of its signature with fresh
//! variables, the call's arguments settle them (GC22), and the call is pointed
//! at a copy of the declaration whose body is then checked with those types.
//! Calls whose argument types come out the same share one copy.
//!
//! Copies are keyed while checking by the argument types as far as they are
//! known at the call, so two calls with open literals get a copy each. Once
//! literals have their defaults, copies whose types came out equal are merged
//! and every call to the duplicate is pointed at the one kept (GC20).
//!
//! A function nothing calls is checked as written, the way it was before
//! copies existed (GC17).

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::ty::TypeExpr;
use rask_ast::rewrite::{self, FreshIds};
use rask_ast::{NodeId, Span};
use rask_resolve::{SymbolId, SymbolKind};
use rask_diagnostics::ToDiagnostic;
use rask_types::Type;
use std::collections::{HashMap, HashSet};

use super::{Callee, TypeChecker, TypeError};

/// More nested copies than this on one chain, with the function itself on
/// it, is a recursion that doesn't close even though no type visibly grows:
/// each step changes type some other way. Reported as GC16.
const COPY_DEPTH_LIMIT: usize = 64;

#[derive(Default)]
pub(super) struct Gradual {
    /// Each function checked per call, by symbol.
    fns: HashMap<SymbolId, Decl>,
    /// The program's order, for checking uncalled functions deterministically.
    order: Vec<SymbolId>,
    /// A call's callee identifier, between reading the name and the end of
    /// the call.
    callees: HashMap<NodeId, Type>,
    /// References waiting for a copy: their instance only settles once the
    /// arguments' constraints are solved.
    waiting: Vec<Waiting>,
    copies: Vec<Copy>,
    /// The copy whose body is being checked.
    current: Option<usize>,
    /// Functions checked as written because no call reached them (GC17).
    kept: HashSet<SymbolId>,
    /// GC4: for each function whose copies reported errors, the errors its
    /// body makes whatever its untyped parameters are (`written_type_errors`).
    written_errors: HashMap<SymbolId, HashSet<ErrorKey>>,
    /// Errors found in copies' bodies, by copy, held until every copy is
    /// checked: whether one is the function's own (GC4) or the call's
    /// (GC15) depends on all of them (`report_copy_errors`).
    copy_errors: Vec<(usize, TypeError)>,
    /// A probe copy is being checked: the references it makes don't make
    /// copies.
    probing: bool,
}

/// What tells two reports of an error apart: code, message, and every
/// label with its text. The labels carry what the message leaves out:
/// "mismatched types" alone doesn't say which types, and two different
/// mismatches can sit on the same expression.
type ErrorKey = (String, String, Vec<(Span, Option<String>)>);

fn error_key(e: &TypeError) -> ErrorKey {
    let d = e.to_diagnostic();
    let labels = d.labels.into_iter().map(|l| (l.span, l.message)).collect();
    (format!("{:?}", d.code), d.message, labels)
}

struct Waiting {
    of: SymbolId,
    instance: Type,
    ident: NodeId,
    call: Option<NodeId>,
    span: Span,
    /// The copy whose body holds the reference.
    within: Option<usize>,
    /// The bounds the referring function puts on its type parameters, for
    /// a copy made at one of them (GC23).
    bounds: HashMap<String, Vec<TypeExpr>>,
    /// The referring function's `comptime` lengths.
    lengths: Vec<String>,
}

/// GC23: one of the caller's type parameters that a copy's types name. The
/// copy is generic over it, with the caller's bounds.
#[derive(Clone, PartialEq)]
struct CopyParam {
    name: String,
    bounds: Vec<TypeExpr>,
    /// A `comptime` length, like the `N` of `[i64; N]`, rather than a type.
    length: bool,
}

struct Copy {
    of: SymbolId,
    sym: SymbolId,
    decl: Decl,
    /// The instance's parameter types, in declaration order.
    params: Vec<Type>,
    ret: Type,
    /// The copy whose body made this one, for the recursion rule and for
    /// naming the outermost call in an error.
    parent: Option<usize>,
    call: Span,
    checked: bool,
    /// References to this copy: the identifier, and the call when it is one.
    uses: Vec<(NodeId, Option<NodeId>)>,
    /// Merged into another copy whose types came out the same.
    merged_into: Option<usize>,
    /// GC23: the caller's type parameters the copy's types name. The body
    /// may use what their bounds give and nothing else.
    generics: Vec<CopyParam>,
}

/// What `TypedProgram` carries out: the copies to compile, and the functions
/// they replace.
#[derive(Debug, Clone, Default)]
pub struct GradualCopies {
    pub copies: Vec<Decl>,
    pub replaced: HashSet<NodeId>,
    /// Each copy's `Decl` id against the function it was made from, in the
    /// order the copies were made. What a reader is shown for an untyped
    /// function is its copies' signatures (type.gradual/IS3).
    pub copy_of: Vec<(NodeId, NodeId)>,
}

impl TypeChecker {
    /// Record which of the program's functions are checked per call.
    pub(super) fn collect_gradual_fns(&mut self, decls: &[Decl]) {
        for decl in decls {
            let DeclKind::Fn(f) = &decl.kind else { continue };
            let untyped = f.params.iter().any(|p| p.name != "self" && p.ty.is_none());
            let has_self = f.params.iter().any(|p| p.name == "self");
            let generic = !f.type_params.is_empty()
                || !rask_ast::type_params::signature_type_param_names(f).is_empty();
            if !untyped || has_self || generic || f.is_pub || f.is_comptime || f.abi.is_some() {
                continue;
            }
            if f.body_lives_elsewhere() {
                continue;
            }
            let Some(&sym) = self.resolved.decl_symbols.get(&decl.id) else { continue };
            if !matches!(self.symbol_types.get(&sym), Some(Type::Fn { .. })) {
                continue;
            }
            self.gradual.fns.insert(sym, decl.clone());
            self.gradual.order.push(sym);
        }
    }

    pub(super) fn is_gradual_original(&self, decl: &Decl) -> bool {
        self.resolved
            .decl_symbols
            .get(&decl.id)
            .is_some_and(|sym| self.gradual.fns.contains_key(sym))
    }

    pub(super) fn is_gradual(&self, sym: SymbolId) -> bool {
        self.gradual.fns.contains_key(&sym)
    }

    /// A reference to a function checked per call. It gets a fresh instance
    /// of the function's signature; which copy it means is decided once
    /// what reaches the instance has been solved (`check_gradual_copies`).
    pub(super) fn gradual_reference(&mut self, ident: NodeId, sym: SymbolId, callee: bool, span: Span) -> Type {
        let instance = self.gradual_instance(sym);
        if callee {
            self.gradual.callees.insert(ident, instance.clone());
        } else {
            self.gradual_wait(sym, instance.clone(), ident, None, span);
        }
        instance
    }

    /// The end of a call to a function checked per call.
    pub(super) fn finish_gradual_call(&mut self, call: NodeId, func: NodeId, span: Span) {
        let Some(instance) = self.gradual.callees.remove(&func) else { return };
        let Some(&sym) = self.resolved.resolutions.get(&func) else { return };
        self.gradual_wait(sym, instance, func, Some(call), span);
    }

    fn gradual_wait(&mut self, of: SymbolId, instance: Type, ident: NodeId, call: Option<NodeId>, span: Span) {
        if self.gradual.probing {
            return;
        }
        let within = self.gradual.current;
        let bounds = self.current_type_param_bounds.clone();
        let lengths = self.current_comptime_params.clone();
        self.gradual.waiting.push(Waiting { of, instance, ident, call, span, within, bounds, lengths });
    }

    fn gradual_instance(&mut self, sym: SymbolId) -> Type {
        let sig = self.symbol_types.get(&sym).cloned().unwrap_or(Type::Error);
        let mut subst = HashMap::new();
        self.collect_type_vars(&sig, &mut subst);
        self.apply_type_var_substitution(&sig, &subst)
    }

    fn gradual_use(&mut self, k: usize, ident: NodeId, call: Option<NodeId>) {
        let copy = &mut self.gradual.copies[k];
        copy.uses.push((ident, call));
        let sym = copy.sym;
        // A copy generic over the caller's `T` (GC23) takes that same `T`.
        let passed: Vec<(String, Type)> =
            copy.generics.iter().map(|g| (g.name.clone(), Type::UnresolvedNamed(g.name.clone()))).collect();
        self.resolved.resolutions.insert(ident, sym);
        if let Some(call) = call {
            self.call_targets.insert(call, Callee::Free(sym));
        }
        // A call's type arguments are recorded at the call, a function
        // value's at its name; lowering and mono read them there.
        if !passed.is_empty() {
            self.pending_call_type_args.push((call.unwrap_or(ident), passed));
        }
    }

    /// The copy of `of` for this instance: an existing one with the same
    /// argument types, a recursive call landing on a copy above it, or a new
    /// one.
    fn gradual_copy(
        &mut self,
        of: SymbolId,
        instance: &Type,
        span: Span,
        within: Option<usize>,
        caller_bounds: &HashMap<String, Vec<TypeExpr>>,
        caller_lengths: &[String],
    ) -> usize {
        let Type::Fn { params, ret } = instance else {
            unreachable!("collect_gradual_fns takes functions only")
        };
        let params: Vec<Type> = params.iter().map(|p| p.ty.clone()).collect();
        let key: Vec<Type> = params.iter().map(|t| self.ctx.apply(t)).collect();
        // GC23: a `T` means what its function's bounds say, so two generic
        // callers' `Vec<T>` are one copy only when their bounds agree.
        let mut named = Vec::new();
        for t in &key {
            type_param_names(t, &mut named);
        }
        named.sort();
        named.dedup();
        let generics: Vec<CopyParam> = named
            .into_iter()
            .map(|name| CopyParam {
                bounds: caller_bounds.get(&name).cloned().unwrap_or_default(),
                length: caller_lengths.contains(&name),
                name,
            })
            .collect();

        // GC18: the same argument types share a copy.
        let same = (0..self.gradual.copies.len()).find(|&i| {
            let c = &self.gradual.copies[i];
            c.of == of && c.merged_into.is_none() && c.generics == generics && self.applied(&c.params) == key
        });
        if let Some(i) = same {
            self.join_copy(i, &params, ret, span);
            return i;
        }

        // GC16: a recursive call. Growing types never close; a call whose
        // types only differ where one side could still become the other is
        // the same copy.
        let mut depth = 0;
        let mut nearest_self = None;
        let mut up = within;
        while let Some(i) = up {
            depth += 1;
            let c = &self.gradual.copies[i];
            let (c_of, parent) = (c.of, c.parent);
            if c_of == of {
                nearest_self.get_or_insert(i);
                let above = self.applied(&self.gradual.copies[i].params);
                if let Some(pos) = (0..key.len()).find(|&p| key[p] != above[p] && type_contains(&key[p], &above[p])) {
                    self.report_growing(of, pos, &above[pos], &key[pos], span);
                    return i;
                }
                if (0..key.len()).all(|p| self.could_share(&key[p], &above[p])) {
                    self.join_copy(i, &params, ret, span);
                    return i;
                }
            }
            up = parent;
        }
        // A long chain only means recursion when the function is on it.
        if let Some(i) = nearest_self.filter(|_| depth >= COPY_DEPTH_LIMIT) {
            let above = self.applied(&self.gradual.copies[i].params);
            let pos = (0..key.len()).find(|&p| key[p] != above[p]).unwrap_or(0);
            self.report_growing(of, pos, &above[pos], &key[pos], span);
            return i;
        }

        self.new_copy(of, params, (**ret).clone(), span, within, generics)
    }

    /// Whether a recursive call's argument type and the type of the same
    /// parameter in a copy above can be the same copy: equal, or one side is
    /// still open and could become the other. An unsuffixed literal could
    /// only become a number (or a type built from that literal), never a
    /// `string`: `swap(y, x)` inside `swap(1, "a")` is a second copy.
    fn could_share(&self, a: &Type, b: &Type) -> bool {
        if a == b {
            return true;
        }
        let literal_fits = |lit: &Type, other: &Type| {
            if self.is_literal_var(other) {
                // Two open literals: the same kind can be the same type.
                let kind = |t: &Type| match self.ctx.apply(t) {
                    Type::Var(id) => self.ctx.literal_vars.get(&id).copied(),
                    _ => None,
                };
                return kind(lit) == kind(other);
            }
            if Self::contains_type_var(other) {
                return true;
            }
            self.literal_could_be(lit, other) || self.literal_builds(lit, other)
        };
        if self.is_literal_var(a) {
            return literal_fits(a, b);
        }
        if self.is_literal_var(b) {
            return literal_fits(b, a);
        }
        Self::contains_type_var(a) || Self::contains_type_var(b)
    }

    fn applied(&self, types: &[Type]) -> Vec<Type> {
        types.iter().map(|t| self.ctx.apply(t)).collect()
    }

    /// A call reusing a copy: its instance is the copy's signature.
    fn join_copy(&mut self, i: usize, params: &[Type], ret: &Type, span: Span) {
        let (theirs, their_ret) = (self.gradual.copies[i].params.clone(), self.gradual.copies[i].ret.clone());
        for (a, b) in params.iter().zip(&theirs) {
            if let Err(e) = self.unify(a, b, span) {
                self.errors.push(e);
            }
        }
        if let Err(e) = self.unify(ret, &their_ret, span) {
            self.errors.push(e);
        }
    }

    fn report_growing(&mut self, of: SymbolId, pos: usize, from: &Type, to: &Type, span: Span) {
        let decl = &self.gradual.fns[&of];
        let DeclKind::Fn(f) = &decl.kind else { unreachable!("functions only") };
        let param = f.params.iter().filter(|p| p.name != "self").nth(pos).map(|p| p.name.clone()).unwrap_or_default();
        self.errors.push(TypeError::GrowingRecursion {
            function: f.name.clone(),
            param,
            from: from.clone(),
            to: to.clone(),
            span,
        });
    }

    fn new_copy(
        &mut self,
        of: SymbolId,
        params: Vec<Type>,
        ret: Type,
        span: Span,
        within: Option<usize>,
        generics: Vec<CopyParam>,
    ) -> usize {
        let mut decl = self.gradual.fns[&of].clone();
        let original_id = decl.id;
        let mut copied_from = Vec::new();
        {
            let mut fresh = FreshIds { next: &mut self.next_derived_id, copied_from: &mut copied_from };
            rewrite::rewrite_decl(&mut decl, &mut fresh);
            decl.id = fresh.fresh(decl.id);
        }
        // What the resolver and desugaring knew about the original's nodes
        // holds for the copy's.
        for &(old, new) in &copied_from {
            if let Some(&s) = self.resolved.resolutions.get(&old) {
                self.resolved.resolutions.insert(new, s);
            }
            if let Some(r) = self.resolved.body_locals.get(&old).cloned() {
                self.resolved.body_locals.insert(new, r);
            }
            if let Some(&s) = self.resolved.statement_symbols.get(&old) {
                self.resolved.statement_symbols.insert(new, s);
            }
            if self.resolved.patterns_hiding_constants.contains(&old) {
                self.resolved.patterns_hiding_constants.insert(new);
            }
            if self.operator_calls.contains(&old) {
                self.operator_calls.insert(new);
            }
        }
        if let Some(link) = self.resolved.link_symbols.get(&original_id).cloned() {
            self.resolved.link_symbols.insert(decl.id, link);
        }

        // GC23: a copy made at a caller's `T` is generic over that `T`, with
        // the caller's bounds. Its body is checked like the generic's own,
        // and each instance of the caller gets its own instance of the copy:
        // `Vec<i64>` and `Vec<f64>` don't share one body.
        if let DeclKind::Fn(f) = &mut decl.kind {
            let at = f.span;
            f.type_params = generics
                .iter()
                .map(|g| rask_ast::decl::TypeParam {
                    name: g.name.clone(),
                    is_comptime: g.length,
                    comptime_type: g.length.then(|| TypeExpr::named("usize")),
                    bounds: g.bounds.iter().map(|ty| rask_ast::decl::Bound { ty: ty.clone(), span: at }).collect(),
                    default: None,
                })
                .collect();
        }
        let DeclKind::Fn(f) = &decl.kind else { unreachable!("functions only") };
        let original = self.resolved.symbols.get(of).cloned().expect("a function's own symbol");
        let mut kind = original.kind.clone();
        if let SymbolKind::Function { decl: runs, .. } = &mut kind {
            *runs = f.id;
        }
        let sym = self.resolved.symbols.insert(original.name.clone(), kind, original.ty.clone(), original.span, false);
        self.resolved.decl_symbols.insert(decl.id, sym);
        let instance = Type::Fn {
            params: match self.symbol_types.get(&of) {
                Some(Type::Fn { params: written, .. }) => written
                    .iter()
                    .zip(&params)
                    .map(|(w, t)| rask_types::FnParam { mode: w.mode, ty: t.clone() })
                    .collect(),
                _ => Vec::new(),
            },
            ret: Box::new(ret.clone()),
        };
        self.symbol_types.insert(sym, instance);
        if let Some(d) = self.fn_defaults.get(&of).cloned() {
            self.fn_defaults.insert(sym, d);
        }
        let names = f.params.iter().filter(|p| p.name != "self").map(|p| p.name.clone());
        self.inferred_fn_types.insert(f.id, (names.zip(params.iter().cloned()).collect(), ret.clone()));

        self.gradual.copies.push(Copy {
            of,
            sym,
            decl,
            params,
            ret,
            parent: within,
            call: span,
            checked: false,
            uses: Vec::new(),
            merged_into: None,
            generics,
        });
        self.gradual.copies.len() - 1
    }

    /// Check every copy the program's calls made, and the copies those make,
    /// then each function no call reached, as written (GC17).
    ///
    /// An argument reaches its parameter through a constraint, so a call's
    /// copy is picked after a round of solving, and a copy's body is checked
    /// once its parameter types are as settled as the calls make them.
    pub(super) fn check_gradual_copies(&mut self) {
        if self.gradual.fns.is_empty() {
            return;
        }
        loop {
            self.propagate_constraints();
            if !self.gradual.waiting.is_empty() {
                for w in std::mem::take(&mut self.gradual.waiting) {
                    let k = self.gradual_copy(w.of, &w.instance, w.span, w.within, &w.bounds, &w.lengths);
                    self.gradual_use(k, w.ident, w.call);
                }
                continue;
            }
            if let Some(i) = self.gradual.copies.iter().position(|c| !c.checked) {
                self.gradual.copies[i].checked = true;
                let decl = self.gradual.copies[i].decl.clone();
                let outer = self.gradual.current.replace(i);
                let before = self.errors.len();
                self.in_code_at(decl.span, |this| this.check_decl(&decl));
                // What the body's own constraints say about it is part of
                // checking it at these types.
                self.propagate_constraints();
                self.gradual.current = outer;
                let found: Vec<TypeError> = self.errors.drain(before..).collect();
                if !found.is_empty() {
                    let of = self.gradual.copies[i].of;
                    self.written_type_errors(of);
                }
                self.gradual.copy_errors.extend(found.into_iter().map(|e| (i, e)));
                continue;
            }
            let called: HashSet<SymbolId> = self.gradual.copies.iter().map(|c| c.of).collect();
            let uncalled = self
                .gradual
                .order
                .iter()
                .copied()
                .find(|s| !called.contains(s) && !self.gradual.kept.contains(s));
            let Some(sym) = uncalled else { break };
            self.gradual.kept.insert(sym);
            let decl = self.gradual.fns[&sym].clone();
            self.in_code_at(decl.span, |this| this.check_decl(&decl));
        }
        self.report_copy_errors();
    }

    /// GC4: a body that contradicts a written type is wrong at the function,
    /// whatever the call passed: reported as it is, once
    /// (`drop_repeated_copy_errors`), not per copy. An error is that kind
    /// when the probe reports it and so does every copy of the function. One
    /// that some call escapes depends on what the calls pass (GC15), and is
    /// reported at each call that hits it, even when the probe reports it
    /// too: an error type can still take part, as in `x ?? 5`, which is an
    /// `i64` whatever `x` is.
    fn report_copy_errors(&mut self) {
        let found = std::mem::take(&mut self.gradual.copy_errors);
        let mut by_copy: HashMap<usize, HashSet<ErrorKey>> = HashMap::new();
        for (i, e) in &found {
            by_copy.entry(*i).or_default().insert(error_key(e));
        }
        for (i, e) in found {
            let of = self.gradual.copies[i].of;
            let key = error_key(&e);
            let written = self.gradual.written_errors.get(&of).is_some_and(|w| w.contains(&key))
                && self
                    .gradual
                    .copies
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.of == of)
                    .all(|(k, _)| by_copy.get(&k).is_some_and(|keys| keys.contains(&key)));
            let e = if written { e } else { self.in_copy(i, e) };
            self.errors.push(e);
        }
    }

    /// GC4: the errors `of`'s body makes whatever its untyped parameters are.
    /// A probe copy has an error type for each of them, and the error type
    /// takes part in nothing: what it touches reports no error. So what the
    /// probe still reports comes from what was written. The probe is checked
    /// on the side and thrown away, with its errors; it makes no copies of
    /// its own, and nothing lowers it.
    fn written_type_errors(&mut self, of: SymbolId) {
        if self.gradual.written_errors.contains_key(&of) {
            return;
        }
        let DeclKind::Fn(f) = &self.gradual.fns[&of].kind else { unreachable!("functions only") };
        let untyped: Vec<bool> = f.params.iter().filter(|p| p.name != "self").map(|p| p.ty.is_none()).collect();
        let ret_written = f.ret_ty.is_some();
        let (params, ret) = match self.symbol_types.get(&of) {
            Some(Type::Fn { params, ret }) => (
                params
                    .iter()
                    .zip(&untyped)
                    .map(|(p, &open)| if open { Type::Error } else { p.ty.clone() })
                    .collect(),
                if ret_written { (**ret).clone() } else { Type::Error },
            ),
            _ => return,
        };
        let span = self.gradual.fns[&of].span;
        // Made at no caller's `T`: generic over nothing (GC23).
        let probe = self.new_copy(of, params, ret, span, None, Vec::new());
        self.gradual.copies[probe].checked = true;
        let decl = self.gradual.copies[probe].decl.clone();
        let outer = self.gradual.current.replace(probe);
        let was_probing = std::mem::replace(&mut self.gradual.probing, true);
        let before = self.errors.len();
        self.in_code_at(decl.span, |this| this.check_decl(&decl));
        self.propagate_constraints();
        let keys = self.errors.drain(before..).map(|e| error_key(&e)).collect();
        self.gradual.probing = was_probing;
        self.gradual.current = outer;
        // It made no copies, so it is still the last.
        debug_assert_eq!(probe, self.gradual.copies.len() - 1);
        self.gradual.copies.pop();
        self.gradual.written_errors.insert(of, keys);
    }

    /// GC15: an error inside a copy is reported at the outermost call that
    /// led to it, naming the types the copy was made with.
    fn in_copy(&self, mut i: usize, e: TypeError) -> TypeError {
        if matches!(e, TypeError::GrowingRecursion { .. } | TypeError::InCopy { .. }) {
            return e;
        }
        let made = &self.gradual.copies[i];
        // Solving after the body can settle code elsewhere too; only what
        // lies inside the function is about this copy.
        let within = &self.gradual.fns[&made.of].span;
        let at = e.to_diagnostic().labels.iter().find(|l| l.style == rask_diagnostics::LabelStyle::Primary).map(|l| l.span);
        if at.is_some_and(|at| at.file_id != within.file_id || at.start < within.start || at.end > within.end) {
            return e;
        }
        let DeclKind::Fn(f) = &made.decl.kind else { unreachable!("functions only") };
        let with: Vec<(String, Type)> = f
            .params
            .iter()
            .filter(|p| p.name != "self")
            .zip(&made.params)
            .filter(|(p, _)| p.ty.is_none())
            .map(|(p, t)| (p.name.clone(), t.clone()))
            .collect();
        let function = f.name.clone();
        while let Some(up) = self.gradual.copies[i].parent {
            i = up;
        }
        TypeError::InCopy { function, with, inner: Box::new(e), span: self.gradual.copies[i].call }
    }

    /// GC15: an error every copy makes at the same line is reported once.
    /// Copies whose literals only got their types in the final solve each
    /// report what defaulting showed about their body, at the body's line,
    /// so the same error arrives once per copy.
    pub(super) fn drop_repeated_copy_errors(&mut self) {
        if self.gradual.copies.is_empty() {
            return;
        }
        let bodies: Vec<Span> = self.gradual.fns.values().map(|d| d.span).collect();
        let inside = |at: Span| bodies.iter().any(|b| b.file_id == at.file_id && b.start <= at.start && at.end <= b.end);
        let mut seen = HashSet::new();
        self.errors.retain(|e| {
            let d = e.to_diagnostic();
            let Some(at) = d.labels.iter().find(|l| l.style == rask_diagnostics::LabelStyle::Primary).map(|l| l.span) else {
                return true;
            };
            !inside(at) || seen.insert(error_key(e))
        });
    }

    /// The program the later passes walk: what was written, less the
    /// functions that only exist as copies, plus the copies.
    pub(super) fn program_with_copies(&self, decls: &[Decl]) -> Option<Vec<Decl>> {
        if self.gradual.copies.is_empty() {
            return None;
        }
        let replaced = self.replaced_originals();
        let mut out: Vec<Decl> = decls.iter().filter(|d| !replaced.contains(&d.id)).cloned().collect();
        out.extend(self.gradual.copies.iter().map(|c| c.decl.clone()));
        Some(out)
    }

    /// The functions no call reached, checked as written (GC17).
    pub(super) fn gradual_waiting_for_a_call(&self) -> HashSet<NodeId> {
        self.gradual.kept.iter().map(|s| self.gradual.fns[s].id).collect()
    }

    fn replaced_originals(&self) -> HashSet<NodeId> {
        self.gradual
            .fns
            .iter()
            .filter(|(sym, _)| !self.gradual.kept.contains(sym))
            .map(|(_, d)| d.id)
            .collect()
    }

    /// Once literals have their defaults: merge copies whose types came out
    /// the same, point their calls at the one kept, and give each copy kept
    /// a symbol name of its own.
    pub(super) fn settle_gradual_copies(&mut self) -> GradualCopies {
        let n = self.gradual.copies.len();
        let keys: Vec<Vec<Type>> = (0..n).map(|i| self.applied(&self.gradual.copies[i].params)).collect();
        for i in 0..n {
            let of = self.gradual.copies[i].of;
            if let Some(j) = (0..i).find(|&j| {
                self.gradual.copies[j].of == of && self.gradual.copies[j].merged_into.is_none() && keys[j] == keys[i]
            }) {
                self.gradual.copies[i].merged_into = Some(j);
                let uses = std::mem::take(&mut self.gradual.copies[i].uses);
                for (ident, call) in uses {
                    self.gradual_use(j, ident, call);
                }
            }
        }

        let mut count: HashMap<SymbolId, usize> = HashMap::new();
        let mut copies = Vec::new();
        let mut copy_of = Vec::new();
        for c in self.gradual.copies.iter().filter(|c| c.merged_into.is_none()) {
            let k = count.entry(c.of).or_insert(0);
            *k += 1;
            let original = &self.gradual.fns[&c.of];
            let DeclKind::Fn(f) = &original.kind else { unreachable!("functions only") };
            let base = self.resolved.link_symbols.get(&original.id).cloned().unwrap_or_else(|| f.name.clone());
            // The first copy of a function that no longer exists as written
            // can have its name.
            if *k > 1 || self.gradual.kept.contains(&c.of) {
                self.resolved.link_symbols.insert(c.decl.id, format!("{base}${k}"));
            }
            copy_of.push((c.decl.id, original.id));
            copies.push(c.decl.clone());
        }
        GradualCopies { copies, replaced: self.replaced_originals(), copy_of }
    }
}

/// The type parameters `ty` names, as the checker spells one inside a
/// generic body: a bare name it couldn't resolve to a type.
fn type_param_names(ty: &Type, out: &mut Vec<String>) {
    let found = std::cell::RefCell::new(Vec::new());
    ty.contains(&|t| {
        if let Type::UnresolvedNamed(n) = t {
            found.borrow_mut().push(n.clone());
        }
        false
    });
    out.extend(found.into_inner());
}

/// Whether `inner` appears inside `outer`, below its top.
fn type_contains(outer: &Type, inner: &Type) -> bool {
    let below = |t: &Type| t == inner || type_contains(t, inner);
    match outer {
        Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args.iter().any(|a| match a {
            rask_types::GenericArg::Type(t) => below(t.as_ref()),
        }),
        Type::Fn { params, ret } => params.iter().any(|p| below(&p.ty)) || below(ret),
        Type::Tuple(items) | Type::Union(items) => items.iter().any(below),
        Type::Array { elem, .. } | Type::RawPtr(elem) | Type::SimdVector { elem, .. } => below(elem),
        Type::Result { ok, err } => below(ok) || below(err),
        Type::InterfaceObject { args, .. } => args.iter().any(below),
        _ => false,
    }
}
