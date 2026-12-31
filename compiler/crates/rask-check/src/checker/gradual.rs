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
//!
//! A private method is the same (GC1 names no exception). It has no resolver
//! symbol, so it gets one here, and its copies go back into the block that
//! declared it: a call dispatches by the method's name under the receiver's
//! type, so each copy after the first is filed under a name of its own
//! (`dbl$copy2`) and its calls are pointed at that name.

use rask_ast::decl::{Decl, DeclKind, EnumDecl, FnDecl, StructDecl};
use rask_ast::ty::TypeExpr;
use rask_ast::rewrite::{self, FreshIds};
use rask_ast::{NodeId, Span};
use rask_resolve::{SymbolId, SymbolKind};
use rask_diagnostics::ToDiagnostic;
use rask_types::{MethodSig, Type};
use std::collections::{HashMap, HashSet};

use super::inference::TypeConstraint;
use super::{Callee, Growing, TypeChecker, TypeError};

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
    /// A generic function's own type parameters at a reference, by its
    /// identifier: a fresh variable each, settled by the call.
    own_args: HashMap<NodeId, Vec<(String, Type)>>,
    /// A call's variables for its callee's type parameters, made by
    /// `check_call` before it reads the callee, written type arguments
    /// already pinned: `first<string>(5, 0)`. Taken by `gradual_reference`
    /// as the reference's own arguments.
    pub(super) call_type_args: HashMap<NodeId, Vec<(String, Type)>>,
    /// GC23: a generic function checked per call still keeps the promise
    /// its bounds make. What its body gets wrong whatever `T` is, checked
    /// once with `T` as a parameter (`written_type_errors`), reported as it
    /// is.
    bound_errors: HashMap<SymbolId, Vec<TypeError>>,
    /// References waiting for a copy: their instance only settles once the
    /// arguments' constraints are solved.
    waiting: Vec<Waiting>,
    copies: Vec<Copy>,
    /// The copy whose body is being checked.
    current: Option<usize>,
    /// Functions checked as written because no call reached them (GC17).
    kept: HashSet<SymbolId>,
    /// The methods among `fns`, by symbol: where each was declared.
    homes: HashMap<SymbolId, Home>,
    /// A method checked per call, by its declaration.
    methods: HashMap<NodeId, SymbolId>,
    /// A method checked once whose return is left out — one generic of its
    /// own, or `comptime` — with the type it lives on and the variable its
    /// signature returns until its body settles it.
    open_method_returns: Vec<(rask_types::TypeId, NodeId, Type)>,
    /// A call to such a method and its instance. A method call can be
    /// checked again while its receiver settles; it waits for a copy once.
    method_calls: HashMap<NodeId, Type>,
    /// A method's signature as declared, kept once its first copy has
    /// taken its place in the type.
    declared_sigs: HashMap<NodeId, rask_types::MethodSig>,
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
    /// GC24: methods a conformance claims, whose unwritten parameter and
    /// return types are the interface's. One method each, never per call.
    pub(super) typed_by_conformance: HashSet<NodeId>,
}

/// What tells two reports of an error apart: code, message, and every
/// label with its text. The labels carry what the message leaves out:
/// "mismatched types" alone doesn't say which types, and two different
/// mismatches can sit on the same expression.
type ErrorKey = (String, String, Vec<(Span, Option<String>)>);

fn primary_span(e: &TypeError) -> Option<Span> {
    let d = e.to_diagnostic();
    d.labels.iter().find(|l| l.style == rask_diagnostics::LabelStyle::Primary).map(|l| l.span)
}

fn error_key(e: &TypeError) -> ErrorKey {
    let d = e.to_diagnostic();
    let labels = d.labels.into_iter().map(|l| (l.span, l.message)).collect();
    (format!("{:?}", d.code), d.message, labels)
}

/// Where a method checked per call was declared.
#[derive(Clone)]
struct Home {
    /// The struct, enum or `extend` block holding it.
    block: NodeId,
    /// The type whose method table it is filed in: a program type, or a
    /// primitive's stand-in for `extend string`.
    type_id: rask_types::TypeId,
    /// The type `self` is in its body.
    self_ty: Type,
    /// The block's type parameters, in scope in the body.
    type_params: Vec<String>,
    /// What the block lets its methods assume about those parameters.
    bounds: HashMap<String, Vec<TypeExpr>>,
}

/// A method call's receiver, when its home has type parameters: the type
/// `self` is at the call, and what each of the block's names is bound to.
/// A copy is made per receiver as well as per argument types, so a body
/// storing an untyped parameter into a `T` field is checked with `T` as
/// the receiver has it.
#[derive(Clone)]
struct Receiver {
    self_ty: Type,
    args: Vec<(String, Type)>,
}

struct Waiting {
    of: SymbolId,
    instance: Type,
    receiver: Option<Receiver>,
    /// A generic function's type parameters at this reference.
    own: Vec<(String, Type)>,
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
    /// The copy's name for it: the caller's, unless a method's block uses
    /// that name. Then the caller's `T` is the copy's `T1`, because inside
    /// the copy `T` is the block's, bound to the receiver's argument.
    name: String,
    /// The caller's name for it. The copy's `params`, `ret` and `receiver`
    /// stay in the caller's names: calls are matched to copies in them.
    caller: String,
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
    receiver: Option<Receiver>,
    /// A generic function's own type parameters at the call's types. The
    /// copy is checked with each name meaning its type, like a method's
    /// block parameters: `put<T>(take a: T, mutate xs)` called with an
    /// `i64` and a `Vec<i64>` is checked with `T` as `i64`, so the body's
    /// `xs.push(a)` meets the caller's vector.
    own: Vec<(String, Type)>,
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
    /// When the copy renames a caller's name: each type the call left open,
    /// paired with the copy's own variable for it. The copy settles its own
    /// in its names; the call's gets that in the caller's.
    open: Vec<(Type, Type)>,
}

/// A type the caller wrote in its names, in the copy's.
fn in_copy_names(ty: &Type, generics: &[CopyParam]) -> Type {
    if generics.iter().all(|g| g.name == g.caller) {
        return ty.clone();
    }
    let subst: HashMap<&str, Type> = generics
        .iter()
        .filter(|g| g.name != g.caller)
        .map(|g| (g.caller.as_str(), Type::UnresolvedNamed(g.name.clone())))
        .collect();
    TypeChecker::substitute_type_params(ty, &subst)
}

/// A type in the copy's names, back in the caller's.
fn in_caller_names(ty: &Type, generics: &[CopyParam]) -> Type {
    let subst: HashMap<&str, Type> = generics
        .iter()
        .filter(|g| g.name != g.caller)
        .map(|g| (g.name.as_str(), Type::UnresolvedNamed(g.caller.clone())))
        .collect();
    if subst.is_empty() {
        return ty.clone();
    }
    TypeChecker::substitute_type_params(ty, &subst)
}

/// What `TypedProgram` carries out: the copies to compile, and the functions
/// they replace.
#[derive(Debug, Clone, Default)]
pub struct GradualCopies {
    pub copies: Vec<Decl>,
    /// Copies of methods, each with the declaration of the block it goes in.
    pub methods: Vec<(NodeId, FnDecl)>,
    /// The functions and methods that only exist as copies.
    pub replaced: HashSet<NodeId>,
    /// Each copy's `FnDecl` id against the function or method it was made
    /// from, in the order the copies were made. What a reader is shown for an untyped
    /// function is its copies' signatures (type.gradual/IS3).
    pub copy_of: Vec<(NodeId, NodeId)>,
}

impl GradualCopies {
    /// The program as compiled: the originals that only exist as copies
    /// taken out, the copies put in.
    /// `copy_of` stays, for the tools that show which copy came from where.
    pub fn place(&mut self, decls: &mut Vec<Decl>) {
        let methods = std::mem::take(&mut self.methods);
        place_copies(decls, &std::mem::take(&mut self.replaced), std::mem::take(&mut self.copies), &methods);
    }
}

fn place_copies(decls: &mut Vec<Decl>, replaced: &HashSet<NodeId>, copies: Vec<Decl>, methods: &[(NodeId, FnDecl)]) {
    decls.retain(|d| !replaced.contains(&d.id));
    if !methods.is_empty() {
        for decl in decls.iter_mut() {
            let list = match &mut decl.kind {
                DeclKind::Struct(s) => &mut s.methods,
                DeclKind::Enum(e) => &mut e.methods,
                DeclKind::Impl(i) => &mut i.methods,
                _ => continue,
            };
            list.retain(|m| !replaced.contains(&m.id));
            list.extend(methods.iter().filter(|(block, _)| *block == decl.id).map(|(_, m)| m.clone()));
        }
    }
    decls.extend(copies);
}

/// Whether a function or method is checked per call: a parameter other
/// than `self` has no written type, and nothing else fixes its signature.
/// A generic function too: its copy is checked with its type parameters
/// at the call's types (`Copy::own`).
///
/// A method is also checked per call when only its return is left out
/// (GC2). Its type may be generic, and the return can then name the type's
/// parameters (`func first(self) { return self.items[0] }` on `Bag<T>`):
/// one shared variable would hand every caller the bare `T`. A copy per
/// call is checked against the receiver's type like any other. Left on the
/// written signature, the method returned `void` (#3027).
fn checked_per_call(f: &FnDecl, is_method: bool) -> bool {
    let untyped = f.params.iter().any(|p| p.name != "self" && p.ty.is_none());
    let return_left_out = is_method
        && f.ret_ty.is_none()
        && (TypeChecker::body_returns_a_value(&f.body) || TypeChecker::body_propagates(&f.body));
    (untyped || return_left_out) && !f.is_pub && !f.is_comptime && f.abi.is_none() && !f.body_lives_elsewhere()
}

/// A function's own type parameters: written, or single letters in its
/// signature (PC1). A method's `block_params`, the `T` of `extend Box<T>`,
/// are its receiver's, fixed by the receiver and part of a copy's key: a
/// method using only those is checked per call (#2970).
///
/// Not its `comptime` values: `N` in `rep<comptime N: i64>(x)` stays a
/// parameter of every copy, passed at each call as before.
fn own_type_params(f: &FnDecl, block_params: &[String]) -> Vec<String> {
    let mut names: Vec<String> = f.type_params.iter().filter(|p| !p.is_comptime).map(|p| p.name.clone()).collect();
    for n in rask_ast::type_params::signature_type_param_names(f) {
        let written = f.type_params.iter().any(|p| p.name == n);
        if !written && !names.contains(&n) && !block_params.contains(&n) {
            names.push(n);
        }
    }
    names
}

impl TypeChecker {
    /// Record which of the program's functions are checked per call.
    pub(super) fn collect_gradual_fns(&mut self, decls: &[Decl]) {
        for decl in decls {
            let DeclKind::Fn(f) = &decl.kind else {
                self.collect_gradual_methods(decl);
                continue;
            };
            if !checked_per_call(f, false) || f.params.iter().any(|p| p.name == "self") {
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

    /// The methods of a type's declaration or `extend` block checked per
    /// call. Not in a conformance block, whose methods answer an interface's
    /// signature. On a generic type a copy is still generic over the type's
    /// parameters, and mono makes one body per instance of the type as for
    /// any of its methods.
    fn collect_gradual_methods(&mut self, decl: &Decl) {
        // The names in a dependency's block are its own: run where it was
        // written, so `extend Acc` finds the dependency's `Acc`, not an
        // app's type of the same name.
        self.in_code_at(decl.span, |this| {
            let type_params = super::declarations::owner_type_params(&decl.kind, &this.types);
            this.with_type_params(type_params.clone(), |this| this.collect_gradual_methods_in(decl, type_params));
        });
    }

    fn collect_gradual_methods_in(&mut self, decl: &Decl, type_params: Vec<String>) {
        let (methods, type_id, self_ty) = match &decl.kind {
            DeclKind::Struct(StructDecl { methods, .. }) | DeclKind::Enum(EnumDecl { methods, .. }) => {
                let Some(id) = self.types.declared_type(decl.id) else { return };
                (methods, id, Some(self.own_self_type(id)))
            }
            DeclKind::Impl(i) if i.interface.is_none() => {
                let Some(id) = self.impl_target_id(&i.target_ty) else { return };
                (&i.methods, id, self.resolve_impl_self_type(&i.target_ty))
            }
            _ => return,
        };
        let Some(self_ty) = self_ty else { return };
        let bounds = self.block_type_param_bounds(&decl.kind);
        let typed = std::mem::take(&mut self.gradual.typed_by_conformance);
        let per_call: Vec<&FnDecl> =
            methods.iter().filter(|m| checked_per_call(m, true) && !typed.contains(&m.id)).collect();
        self.gradual.typed_by_conformance = typed;
        for m in per_call {
            if !self.inferred_fn_types.contains_key(&m.id) {
                let sig = self.inferred_fn_signature(m);
                self.inferred_fn_types.insert(m.id, sig);
            }
            let (params, ret) = self.inferred_fn_types[&m.id].clone();
            let params = m
                .params
                .iter()
                .filter(|p| p.name != "self")
                .zip(params)
                .map(|(p, (_, ty))| rask_types::FnParam { mode: rask_ast::ty::ParamMode::from_flags(p.is_take, p.is_mutate), ty })
                .collect();
            let kind = SymbolKind::Function { params: Vec::new(), ret_ty: m.ret_ty.clone(), is_unsafe: m.is_unsafe, decl: m.id };
            let sym = self.resolved.symbols.insert(m.name.clone(), kind, None, m.span, false);
            self.symbol_types.insert(sym, Type::Fn { params, ret: Box::new(ret) });
            self.gradual.fns.insert(sym, Decl { id: m.id, kind: DeclKind::Fn(m.clone()), span: m.span });
            self.gradual.order.push(sym);
            self.gradual.homes.insert(sym, Home { block: decl.id, type_id, self_ty: self_ty.clone(), type_params: type_params.clone(), bounds: bounds.clone() });
            self.gradual.methods.insert(m.id, sym);
        }
        // A method checked once — generic of its own, or `comptime` — whose
        // return is left out returns what its body returns, as a generic
        // function does (GC2). Its signature returns the variable the body
        // settles; the signature as filed said `void`, so `func id<T>(self,
        // take v: T) { return v }` was "expected `void`, found `T`" (#3027).
        let open: Vec<&FnDecl> = methods
            .iter()
            .filter(|m| {
                !self.gradual.methods.contains_key(&m.id)
                    && !self.gradual.typed_by_conformance.contains(&m.id)
                    && self.return_is_inferred(m)
            })
            .collect();
        for m in open {
            if !self.inferred_fn_types.contains_key(&m.id) {
                let sig = self.inferred_fn_signature(m);
                self.inferred_fn_types.insert(m.id, sig);
            }
            let ret = self.inferred_fn_types[&m.id].1.clone();
            if let Some(sig) = self.types.method_by_decl_mut(type_id, m.id) {
                sig.ret = ret.clone();
                self.gradual.open_method_returns.push((type_id, m.id, ret));
            }
        }
    }

    /// The returns of the methods above, as their bodies settled them, filed
    /// for everything after the checker.
    pub(super) fn file_open_method_returns(&mut self) {
        for (type_id, decl, ret) in std::mem::take(&mut self.gradual.open_method_returns) {
            let ret = self.ctx.apply(&ret);
            if let Some(sig) = self.types.method_by_decl_mut(type_id, decl) {
                sig.ret = ret;
            }
        }
    }

    /// GC24: a method written in a `T implements I` block takes the types
    /// `I` declares for the parameters and return it leaves out. Dispatch
    /// through `any I` needs one signature, so it is one method rather than
    /// a copy per call. A method elsewhere that an empty block claims keeps
    /// what it wrote: a claim on another line mustn't change its type.
    ///
    /// Runs before the blocks' methods are registered, so `method_signature`
    /// reads these types.
    pub(super) fn type_conformance_methods(&mut self, decls: &[Decl]) {
        for decl in decls {
            let DeclKind::Impl(i) = &decl.kind else { continue };
            let Some(interface) = &i.interface else { continue };
            if i.methods.is_empty() {
                continue;
            }
            self.in_code_at(decl.span, |this| {
                let params = super::declarations::owner_type_params(&decl.kind, &this.types);
                this.with_type_params(params, |this| {
                    let Some(self_ty) = this.resolve_impl_self_type(&i.target_ty) else { return };
                    let required =
                        crate::interfaces::InterfaceChecker::new(&this.types).required_signatures(&self_ty, interface);
                    // The interface's own parameters ride along in each
                    // method's `type_params`; only what's left is the method's.
                    let iface_params: Vec<String> = match this
                        .types
                        .interface_decl(interface)
                        .and_then(|id| this.types.get(id))
                    {
                        Some(rask_types::TypeDef::Interface { type_params, .. }) => {
                            type_params.iter().map(|p| p.name.clone()).collect()
                        }
                        _ => Vec::new(),
                    };
                    // The block's `type Item = ...` lines aren't filed until its
                    // methods are registered, which needs these types first, so
                    // read them off the block itself.
                    let block_assoc: std::collections::HashMap<String, Type> = i
                        .assoc_bindings
                        .iter()
                        .filter_map(|b| {
                            let ty = super::parse_type::resolve_type_expr(&b.ty, &this.types).ok()?;
                            Some((format!("Self.{}", b.name), ty))
                        })
                        .collect();
                    for req in required {
                        if let Some(m) = i.methods.iter().find(|m| m.name == req.name) {
                            let req = crate::interfaces::substitute_signature(&req, &block_assoc);
                            this.type_from_interface(m, &req, &iface_params);
                        }
                    }
                });
            });
        }
    }

    fn type_from_interface(&mut self, m: &FnDecl, req: &rask_types::MethodSig, iface_params: &[String]) {
        let params: Vec<_> = m.params.iter().filter(|p| p.name != "self").collect();
        let untyped = params.iter().any(|p| p.ty.is_none());
        if !untyped && m.ret_ty.is_some() {
            return;
        }
        // A shape that differs is E0888's to report; filling some of it in
        // would only blur what the method says.
        let has_self = params.len() != m.params.len();
        let req_has_self = req.self_param != rask_types::SelfParam::None;
        if params.len() != req.params.len()
            || has_self != req_has_self
            || req.type_params.iter().any(|(n, _)| !iface_params.contains(n))
            || !m.type_params.is_empty()
        {
            return;
        }
        let filled: Vec<(String, Type)> =
            params.iter().zip(&req.params).map(|(p, (ty, _))| (p.name.clone(), ty.clone())).collect();
        self.inferred_fn_types.insert(m.id, (filled, req.ret.clone()));
        self.gradual.typed_by_conformance.insert(m.id);
    }

    /// The signature registered for a method declaration, as declared:
    /// before a copy took its place.
    fn method_sig_declared(&mut self, type_id: rask_types::TypeId, decl: NodeId) -> Option<rask_types::MethodSig> {
        if let Some(sig) = self.gradual.declared_sigs.get(&decl) {
            return Some(sig.clone());
        }
        let sig = match self.types.get(type_id)? {
            rask_types::TypeDef::Struct { methods, .. }
            | rask_types::TypeDef::Enum { methods, .. }
            | rask_types::TypeDef::NominalAlias { methods, .. }
            | rask_types::TypeDef::Primitive { methods, .. } => methods.iter().find(|m| m.decl == Some(decl))?.clone(),
            _ => return None,
        };
        self.gradual.declared_sigs.insert(decl, sig.clone());
        Some(sig)
    }

    /// A method whose body is only checked in its copies.
    pub(super) fn is_gradual_method(&self, method: NodeId) -> bool {
        self.gradual.methods.contains_key(&method)
    }

    /// A call to a method checked per call: its arguments settle a fresh
    /// instance of the method's signature, and once they have, the call is
    /// pointed at the copy for those types. `None` for any other method.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn gradual_method_call(
        &mut self,
        method_sig: &MethodSig,
        receiver: &Type,
        subst: &HashMap<&str, Type>,
        args: &[Type],
        ret: &Type,
        call: Option<NodeId>,
        span: Span,
    ) -> Option<Result<bool, TypeError>> {
        let sym = *self.gradual.methods.get(&method_sig.decl?)?;
        let call = call?;
        let instance = match self.gradual.method_calls.get(&call) {
            Some(instance) => instance.clone(),
            None => {
                // The receiver's arguments bind the block's names in the
                // signature, as for any method. The method's own names get
                // a variable per call, or the type the call wrote
                // (`b.put<i64>(…)`): the copy is checked with them as those
                // types, like a generic function's (`Copy::own`).
                let mut written = self.written_method_type_args.get(&call).cloned().unwrap_or_default().into_iter();
                let args: Vec<(String, Type)> = method_sig
                    .type_params
                    .iter()
                    .filter(|(n, _)| !subst.contains_key(n.as_str()))
                    .map(|(n, _)| (n.clone(), written.next().unwrap_or_else(|| self.ctx.fresh_var())))
                    .collect();
                // #314: what they settle to meets the method's bounds.
                self.note_bound_obligations(&args, method_sig.type_params.iter().map(|(n, b)| (n, b)), span);
                let mut full = subst.clone();
                full.extend(args.iter().map(|(n, t)| (n.as_str(), t.clone())));
                // A `comptime` value stays a parameter of the copy, passed
                // at the call; the rest are what the copy is checked with.
                let DeclKind::Fn(f) = &self.gradual.fns[&sym].kind else { unreachable!("methods are functions") };
                let comptime: Vec<String> = f.type_params.iter().filter(|p| p.is_comptime).map(|p| p.name.clone()).collect();
                let (values, own): (Vec<_>, Vec<_>) = args.iter().cloned().partition(|(n, _)| comptime.contains(n));
                if !values.is_empty() {
                    self.pending_call_type_args.push((call, values));
                }
                let instance = Self::substitute_type_params(&self.gradual_instance(sym), &full);
                if !own.is_empty() {
                    self.gradual.own_args.insert(call, own);
                }
                let names = &self.gradual.homes[&sym].type_params;
                let receiver = (!names.is_empty()).then(|| {
                    let mut args: Vec<(String, Type)> = subst
                        .iter()
                        .filter(|(name, _)| names.iter().any(|n| n == *name))
                        .map(|(name, ty)| (name.to_string(), ty.clone()))
                        .collect();
                    args.sort_by(|a, b| a.0.cmp(&b.0));
                    Receiver { self_ty: receiver.clone(), args }
                });
                self.gradual.method_calls.insert(call, instance.clone());
                self.gradual_wait(sym, instance.clone(), receiver, call, Some(call), span);
                instance
            }
        };
        let Type::Fn { params, ret: theirs } = instance else { unreachable!("methods checked per call are functions") };
        let mut progress = false;
        for (i, (param, arg)) in params.iter().zip(args).enumerate() {
            let node = self.method_arg(Some(call), i);
            match self.coerce_arg(&param.ty, arg, node, span) {
                Ok(moved) => progress |= moved,
                Err(e) => return Some(Err(e)),
            }
        }
        match self.unify(&theirs, ret, span) {
            Ok(moved) => Some(Ok(progress | moved)),
            Err(e) => Some(Err(e)),
        }
    }

    /// Check a copy's body, or a function no call reached. A method's body
    /// sees `self` as its type: the receiver's, once the call settled every
    /// argument of it, with the block's names in the copy written as those
    /// types; otherwise the block's own, generic over its names.
    fn check_gradual_body(&mut self, of: SymbolId, copy: Option<usize>, decl: &Decl) {
        let Some(Home { self_ty, type_params, bounds, .. }) = self.gradual.homes.get(&of).cloned() else {
            // The own types are in the caller's names, like the copy's
            // parameters: in the copy's they name its renamed generics.
            let own: Vec<(String, Type)> = copy
                .map(|i| {
                    let c = &self.gradual.copies[i];
                    c.own.iter().map(|(n, t)| (n.clone(), in_copy_names(&self.ctx.apply(t), &c.generics))).collect()
                })
                .unwrap_or_default();
            let mark = self.types.bind_type_params(own);
            self.in_code_at(decl.span, |this| this.check_decl(decl));
            self.types.pop_type_params(mark);
            return;
        };
        let DeclKind::Fn(f) = &decl.kind else { unreachable!("methods are functions") };
        // A generic method's own names read as the call's types, as a
        // generic function's do: `put<T>(take a: T, mutate xs)` called with
        // an `i64` checks `xs.push(a)` with `T` as `i64` (#3014).
        let generics = copy.map(|i| self.gradual.copies[i].generics.clone()).unwrap_or_default();
        let own: Vec<(String, Type)> = copy
            .map(|i| {
                let own = self.gradual.copies[i].own.clone();
                own.iter().map(|(n, t)| (n.clone(), in_copy_names(&self.ctx.apply(t), &generics))).collect()
            })
            .unwrap_or_default();
        // A copy is checked at its receiver's types: the block's `T` reads
        // as the receiver's argument, settled or still open. An open one
        // settles with the body, like an open argument does (GC22):
        // `Holder(value: 5)` then `u.set(0.5)` makes the `5` an `f64`.
        let receiver = copy.and_then(|i| self.gradual.copies[i].receiver.clone());
        let Some(r) = receiver else {
            // Generic over the block's names, so it may assume what the
            // block does: `T: Integer` on `struct Box<T: Integer>`.
            let outer = self.current_self_type.replace(self_ty);
            let outer_bounds = std::mem::replace(&mut self.current_impl_type_param_bounds, bounds);
            let mark = self.types.bind_type_params(own);
            self.in_code_at(decl.span, |this| this.with_type_params(type_params, |this| this.check_fn(f)));
            self.types.pop_type_params(mark);
            self.current_impl_type_param_bounds = outer_bounds;
            self.current_self_type = outer;
            return;
        };
        let bound: Vec<(String, Type)> = r
            .args
            .iter()
            .map(|(n, t)| (n.clone(), in_copy_names(&self.ctx.apply(t), &generics)))
            .chain(own)
            .collect();
        let outer = self.current_self_type.replace(in_copy_names(&self.ctx.apply(&r.self_ty), &generics));
        let mark = self.types.bind_type_params(bound);
        self.in_code_at(decl.span, |this| this.check_fn(f));
        self.types.pop_type_params(mark);
        self.current_self_type = outer;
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
        let mut instance = self.gradual_instance(sym);
        // A generic function's parameters get a fresh variable each, as at
        // any generic call; the copy is made at what they settle to.
        // A method's block parameters come with its receiver instead.
        let (names, values) = match &self.gradual.fns[&sym].kind {
            DeclKind::Fn(f) if !self.gradual.homes.contains_key(&sym) => {
                let values: Vec<String> = f.type_params.iter().filter(|p| p.is_comptime).map(|p| p.name.clone()).collect();
                (own_type_params(f, &[]), values)
            }
            _ => (Vec::new(), Vec::new()),
        };
        if !names.is_empty() || !values.is_empty() {
            let pairs = self.gradual.call_type_args.remove(&ident);
            let mut at_call = |this: &mut Self, n: String| {
                let ty = pairs.as_ref().and_then(|p| p.iter().find(|(p, _)| *p == n)).map(|(_, t)| t.clone());
                (n, ty.unwrap_or_else(|| this.ctx.fresh_var()))
            };
            let own: Vec<(String, Type)> = names.into_iter().map(|n| at_call(self, n)).collect();
            // A `comptime` length takes the call's variable too, so the
            // argument's length settles it and the call records it; it stays
            // a parameter of the copy rather than one of its own types
            // (`[i64; N]` given a `[i64; 4]` passes `N = 4`, #3123).
            let lengths: Vec<(String, Type)> = values.into_iter().map(|n| at_call(self, n)).collect();
            if pairs.is_none() {
                // The call noted their bounds itself.
                if let Some(bounds) = self.fn_type_param_bounds.get(&sym).cloned() {
                    self.note_bound_obligations(&own, &bounds, span);
                }
            }
            let subst: HashMap<&str, Type> =
                own.iter().chain(&lengths).map(|(n, t)| (n.as_str(), t.clone())).collect();
            instance = Self::substitute_type_params(&instance, &subst);
            if !own.is_empty() {
                self.gradual.own_args.insert(ident, own);
            }
        }
        if callee {
            self.gradual.callees.insert(ident, instance.clone());
        } else {
            self.gradual_wait(sym, instance.clone(), None, ident, None, span);
        }
        instance
    }

    /// The variables a call made for its callee's type parameters, for
    /// `gradual_reference` to use as the callee's own: one set per call, so
    /// a written type argument reaches the copy.
    pub(super) fn note_call_type_args(&mut self, callee: NodeId, pairs: &[(String, Type)]) {
        self.gradual.call_type_args.insert(callee, pairs.to_vec());
    }

    /// The end of a call to a function checked per call.
    pub(super) fn finish_gradual_call(&mut self, call: NodeId, func: NodeId, span: Span) {
        let Some(instance) = self.gradual.callees.remove(&func) else { return };
        let Some(&sym) = self.resolved.resolutions.get(&func) else { return };
        self.gradual_wait(sym, instance, None, func, Some(call), span);
    }

    fn gradual_wait(
        &mut self,
        of: SymbolId,
        instance: Type,
        receiver: Option<Receiver>,
        ident: NodeId,
        call: Option<NodeId>,
        span: Span,
    ) {
        if self.gradual.probing {
            self.gradual.own_args.remove(&ident);
            // A probe makes no copy, so what an untyped callee returns
            // isn't known here: it waits like an untyped parameter does.
            if let Type::Fn { ret, .. } = &instance {
                if matches!(self.ctx.apply(ret), Type::Var(_)) {
                    let _ = self.unify(ret, &Type::Error, span);
                }
            }
            return;
        }
        let within = self.gradual.current;
        let bounds = self.current_type_param_bounds.clone();
        let lengths = self.current_comptime_params.clone().unwrap_or_default();
        let own = self.gradual.own_args.remove(&ident).unwrap_or_default();
        self.gradual.waiting.push(Waiting { of, instance, receiver, own, ident, call, span, within, bounds, lengths });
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
        let (sym, of) = (copy.sym, copy.of);
        // A copy generic over the caller's `T` (GC23) takes that same `T`, a
        // method's copy included. A call's type arguments are recorded at the
        // call, a function value's at its name; lowering and mono read them
        // there.
        let mut passed: Vec<(String, Type)> =
            copy.generics.iter().map(|g| (g.name.clone(), Type::UnresolvedNamed(g.caller.clone()))).collect();
        if !passed.is_empty() {
            // The copy keeps the callee's `comptime` values beside them, and
            // the call already recorded those. This entry replaces that one,
            // so it carries them too: `lp<comptime N>(a: [i64; N], x)` called
            // inside `outer<comptime N>` needs the caller's `N` and its own.
            let node = call.unwrap_or(ident);
            let DeclKind::Fn(f) = &copy.decl.kind else { unreachable!("functions only") };
            let values: Vec<String> = f
                .type_params
                .iter()
                .filter(|p| p.is_comptime && !passed.iter().any(|(n, _)| *n == p.name))
                .map(|p| p.name.clone())
                .collect();
            if let Some((_, earlier)) = self.pending_call_type_args.iter().rev().find(|(n, _)| *n == node) {
                passed.extend(earlier.iter().filter(|(n, _)| values.contains(n)).cloned());
            }
            self.pending_call_type_args.push((node, passed));
        }
        // A method's calls are pointed at their copy by name once copies
        // settle (`settle_gradual_copies`).
        if self.gradual.homes.contains_key(&of) {
            return;
        }
        self.resolved.resolutions.insert(ident, sym);
        if let Some(call) = call {
            self.call_targets.insert(call, Callee::Free(sym));
        }
    }

    /// The copy of `of` for this instance: an existing one with the same
    /// argument types, a recursive call landing on a copy above it, or a new
    /// one.
    fn gradual_copy(
        &mut self,
        of: SymbolId,
        instance: &Type,
        receiver: Option<Receiver>,
        own: Vec<(String, Type)>,
        span: Span,
        within: Option<usize>,
        caller_bounds: &HashMap<String, Vec<TypeExpr>>,
        caller_lengths: &[String],
    ) -> usize {
        let Type::Fn { params, ret } = instance else {
            unreachable!("collect_gradual_fns takes functions only")
        };
        let params: Vec<Type> = params.iter().map(|p| p.ty.clone()).collect();
        // A method's receiver arguments and a generic's own type arguments
        // come first: they are part of what the body is checked with.
        let with_receiver =
            |this: &Self, params: &[Type], receiver: &Option<Receiver>, own: &[(String, Type)]| -> Vec<Type> {
                let args = receiver.iter().flat_map(|r| r.args.iter().map(|(_, t)| t));
                args.chain(own.iter().map(|(_, t)| t)).chain(params).map(|t| this.ctx.apply(t)).collect()
            };
        let key = with_receiver(self, &params, &receiver, &own);
        // GC23: a `T` means what its function's bounds say, so two generic
        // callers' `Vec<T>` are one copy only when their bounds agree.
        let mut named = Vec::new();
        for t in &key {
            type_param_names(t, &mut named);
        }
        named.sort();
        named.dedup();
        // Inside the copy the callee's own names mean the callee's types:
        // its block's, its own type parameters and its `comptime` values. A
        // caller's name that is one of them gets another, or the caller's
        // `T` and the callee's `T` would be one name for two types.
        let mut callee: Vec<String> = receiver.iter().flat_map(|r| r.args.iter().map(|(n, _)| n.clone())).collect();
        if let DeclKind::Fn(f) = &self.gradual.fns[&of].kind {
            callee.extend(f.type_params.iter().map(|p| p.name.clone()));
            callee.extend(rask_ast::type_params::signature_type_param_names(f));
        }
        let mut taken: HashSet<String> = callee.iter().cloned().chain(named.iter().cloned()).collect();
        let generics: Vec<CopyParam> = named
            .iter()
            .map(|caller| {
                let name = if callee.contains(caller) {
                    let fresh = (1..).map(|k| format!("{caller}{k}")).find(|n| !taken.contains(n)).expect("a free name");
                    taken.insert(fresh.clone());
                    fresh
                } else {
                    caller.clone()
                };
                CopyParam {
                    bounds: caller_bounds.get(caller).cloned().unwrap_or_default(),
                    length: caller_lengths.contains(caller),
                    name,
                    caller: caller.clone(),
                }
            })
            .collect();

        // GC18: the same argument types share a copy.
        let same = (0..self.gradual.copies.len()).find(|&i| {
            let c = &self.gradual.copies[i];
            c.of == of
                && c.merged_into.is_none()
                && c.generics == generics
                && with_receiver(self, &c.params, &c.receiver, &c.own) == key
        });
        if let Some(i) = same {
            self.join_copy(i, &own, &params, ret, span);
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
                let c = &self.gradual.copies[i];
                let above = with_receiver(self, &c.params, &c.receiver, &c.own);
                if let Some(pos) = (0..key.len()).find(|&p| key[p] != above[p] && type_contains(&key[p], &above[p])) {
                    self.report_growing(of, pos, &receiver, &above[pos], &key[pos], span);
                    return i;
                }
                if (0..key.len()).all(|p| self.could_share(&key[p], &above[p])) {
                    self.join_copy(i, &own, &params, ret, span);
                    return i;
                }
            }
            up = parent;
        }
        // A long chain only means recursion when the function is on it.
        if let Some(i) = nearest_self.filter(|_| depth >= COPY_DEPTH_LIMIT) {
            let c = &self.gradual.copies[i];
            let above = with_receiver(self, &c.params, &c.receiver, &c.own);
            let pos = (0..key.len()).find(|&p| key[p] != above[p]).unwrap_or(0);
            self.report_growing(of, pos, &receiver, &above[pos], &key[pos], span);
            return i;
        }

        self.new_copy(of, params, (**ret).clone(), receiver, own, span, within, generics)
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
    fn join_copy(&mut self, i: usize, own: &[(String, Type)], params: &[Type], ret: &Type, span: Span) {
        let (theirs, their_ret) = (self.gradual.copies[i].params.clone(), self.gradual.copies[i].ret.clone());
        let their_own: Vec<Type> = self.gradual.copies[i].own.iter().map(|(_, t)| t.clone()).collect();
        for (a, b) in own.iter().map(|(_, t)| t).zip(&their_own).chain(params.iter().zip(&theirs)) {
            if let Err(e) = self.unify(a, b, span) {
                self.errors.push(e);
            }
        }
        if let Err(e) = self.unify(ret, &their_ret, span) {
            self.errors.push(e);
        }
    }

    /// `pos` indexes a copy's key: the receiver's type arguments, then the
    /// parameters other than `self`.
    fn report_growing(
        &mut self,
        of: SymbolId,
        pos: usize,
        receiver: &Option<Receiver>,
        from: &Type,
        to: &Type,
        span: Span,
    ) {
        let decl = &self.gradual.fns[&of];
        let DeclKind::Fn(f) = &decl.kind else { unreachable!("functions only") };
        let ahead = receiver.as_ref().map_or(0, |r| r.args.len());
        let grows = match receiver.as_ref().and_then(|r| r.args.get(pos)) {
            Some((name, _)) => Growing::Receiver(name.clone()),
            None => {
                let param = f.params.iter().filter(|p| p.name != "self").nth(pos - ahead);
                Growing::Param(param.map(|p| p.name.clone()).unwrap_or_default())
            }
        };
        self.errors.push(TypeError::GrowingRecursion {
            function: f.name.clone(),
            grows,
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
        receiver: Option<Receiver>,
        own: Vec<(String, Type)>,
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
            if let Some(r) = self.resolved.pattern_bindings.get(&old).cloned() {
                self.resolved.pattern_bindings.insert(new, r);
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
        // GC9: a method inferred to take its receiver takes it in every copy.
        // check_fn and lowering look the mode up by the function's id, and
        // the copy's is new (#2950).
        if let (DeclKind::Fn(copy), DeclKind::Fn(original)) = (&decl.kind, &self.gradual.fns[&of].kind) {
            if self.take_self_fns.contains(&original.id) {
                self.take_self_fns.insert(copy.id);
            }
        }

        // GC23: a copy made at a caller's `T` is generic over that `T`, with
        // the caller's bounds. Its body is checked like the generic's own,
        // and each instance of the caller gets its own instance of the copy:
        // `Vec<i64>` and `Vec<f64>` don't share one body.
        // A probe (no own arguments) keeps the generic's own parameters: it
        // checks the body against their bounds.
        if let DeclKind::Fn(f) = &mut decl.kind {
            let at = f.span;
            let mut kept = std::mem::take(&mut f.type_params);
            if !own.is_empty() {
                kept.retain(|p| p.is_comptime);
            }
            f.type_params = generics
                .iter()
                .map(|g| rask_ast::decl::TypeParam {
                    name: g.name.clone(),
                    is_comptime: g.length,
                    comptime_type: g.length.then(|| TypeExpr::named("usize")),
                    bounds: g.bounds.iter().map(|ty| rask_ast::decl::Bound { ty: ty.clone(), span: at }).collect(),
                    default: None,
                })
                .chain(kept)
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
        // The copy's own view of its types, in its names; vars still open
        // stay shared with the caller.
        let mut own_params: Vec<Type> = params.iter().map(|t| in_copy_names(&self.ctx.apply(t), &generics)).collect();
        let mut own_ret = in_copy_names(&self.ctx.apply(&ret), &generics);
        // A variable still open is shared with the caller only when both
        // spell their types alike. Renamed, the copy's `Vec<T1>` would reach
        // the caller as a `T1` it doesn't have, and the value was read as
        // whatever the caller's type happened to be (`gw<T>` returning
        // `vw(t, 0)` printed "abc" as a number).
        let mut open = Vec::new();
        if generics.iter().any(|g| g.name != g.caller) {
            let mut fresh = HashMap::new();
            for t in own_params.iter().chain(std::iter::once(&own_ret)) {
                self.collect_type_vars(t, &mut fresh);
            }
            // A literal's variable stays a literal's, so `2.5` still
            // defaults to a float on the copy's side.
            for (v, inner) in fresh.iter_mut() {
                if let Some(&kind) = self.ctx.literal_vars.get(v) {
                    *inner = self.ctx.fresh_literal_var(kind);
                }
            }
            own_params = own_params.iter().map(|t| self.apply_type_var_substitution(t, &fresh)).collect();
            own_ret = self.apply_type_var_substitution(&own_ret, &fresh);
            open = fresh.into_iter().map(|(v, inner)| (Type::Var(v), inner)).collect();
        }
        let instance = Type::Fn {
            params: match self.symbol_types.get(&of) {
                Some(Type::Fn { params: written, .. }) => written
                    .iter()
                    .zip(&own_params)
                    .map(|(w, t)| rask_types::FnParam { mode: w.mode, ty: t.clone() })
                    .collect(),
                _ => Vec::new(),
            },
            ret: Box::new(own_ret.clone()),
        };
        self.symbol_types.insert(sym, instance);
        if let Some(d) = self.fn_defaults.get(&of).cloned() {
            self.fn_defaults.insert(sym, d);
        }
        let names = f.params.iter().filter(|p| p.name != "self").map(|p| p.name.clone());
        self.inferred_fn_types.insert(f.id, (names.zip(own_params).collect(), own_ret));

        self.gradual.copies.push(Copy {
            of,
            sym,
            decl,
            params,
            ret,
            receiver,
            own,
            parent: within,
            call: span,
            checked: false,
            uses: Vec::new(),
            merged_into: None,
            generics,
            open,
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
                    let k = self.gradual_copy(w.of, &w.instance, w.receiver, w.own, w.span, w.within, &w.bounds, &w.lengths);
                    self.gradual_use(k, w.ident, w.call);
                }
                continue;
            }
            let ready = self.gradual.copies.iter().position(|c| !c.checked);
            if let Some(i) = ready {
                self.gradual.copies[i].checked = true;
                let decl = self.gradual.copies[i].decl.clone();
                let of = self.gradual.copies[i].of;
                let outer = self.gradual.current.replace(i);
                let before = self.errors.len();
                self.link_open_types(i, true);
                self.check_gradual_body(of, Some(i), &decl);
                // What the body's own constraints say about it is part of
                // checking it at these types.
                self.propagate_constraints();
                self.link_open_types(i, false);
                self.propagate_constraints();
                self.gradual.current = outer;
                let found: Vec<TypeError> = self.errors.drain(before..).collect();
                let of = self.gradual.copies[i].of;
                if !found.is_empty() || !self.gradual.copies[i].own.is_empty() {
                    self.written_type_errors(of);
                }
                self.gradual.copy_errors.extend(found.into_iter().map(|e| (i, e)));
                continue;
            }
            if self.relink_open_types() {
                continue;
            }
            if self.settle_gradual_receivers() {
                continue;
            }
            let called: HashSet<SymbolId> = self.gradual.copies.iter().map(|c| c.of).collect();
            let uncalled = self
                .gradual
                .order
                .iter()
                .copied()
                .find(|s| !called.contains(s) && !self.gradual.kept.contains(s));
            let Some(sym) = uncalled else {
                self.join_open_types();
                break;
            };
            self.gradual.kept.insert(sym);
            self.check_uncalled(sym);
        }
        self.report_copy_errors();
    }

    /// GC17: a function nothing calls is checked as written, with an error
    /// type for each untyped parameter. The error type takes part in nothing,
    /// so what depends on one waits for a call: `let n = x.len()` was "couldn't
    /// work out the type of `n`" (#2675). What doesn't depend on one is checked
    /// as usual. Like a probe, it makes no copies of what it calls: a call
    /// passing `x` has nothing to make one at, and nothing lowers this body.
    fn check_uncalled(&mut self, sym: SymbolId) {
        let decl = self.gradual.fns[&sym].clone();
        let DeclKind::Fn(f) = &decl.kind else { unreachable!("functions only") };
        if let Some((params, _)) = self.inferred_fn_types.get_mut(&f.id) {
            let untyped: HashSet<&str> =
                f.params.iter().filter(|p| p.ty.is_none()).map(|p| p.name.as_str()).collect();
            for (name, ty) in params.iter_mut() {
                if untyped.contains(name.as_str()) {
                    *ty = Type::Error;
                }
            }
        }
        let was_probing = std::mem::replace(&mut self.gradual.probing, true);
        self.check_gradual_body(sym, None, &decl);
        self.gradual.probing = was_probing;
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
        // Where a generic's body is wrong whatever `T` is, that error says
        // so; a copy failing at the same spot adds nothing.
        let mut at_bounds: HashSet<Span> = HashSet::new();
        for (_, errors) in std::mem::take(&mut self.gradual.bound_errors) {
            for e in errors {
                at_bounds.extend(primary_span(&e));
                self.errors.push(e);
            }
        }
        let found: Vec<(usize, TypeError)> =
            found.into_iter().filter(|(_, e)| primary_span(e).is_none_or(|at| !at_bounds.contains(&at))).collect();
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

    /// A call whose type arguments miss a bound (`biggest(x, y)` with `U`
    /// unbounded) is reported as that. Its copy fails inside for the same
    /// reason, and saying so again names a symptom.
    pub(super) fn drop_copies_failing_a_bound(&mut self) {
        let unbounded: HashSet<Span> = self
            .errors
            .iter()
            .filter_map(|e| match e {
                TypeError::InterfaceNotSatisfied { span, .. } => Some(*span),
                _ => None,
            })
            .collect();
        if unbounded.is_empty() {
            return;
        }
        self.errors.retain(|e| !matches!(e, TypeError::InCopy { span, .. } if unbounded.contains(span)));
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
        // A method's own names, not its block's: those come with the receiver.
        let block = self.gradual.homes.get(&of).map(|h| h.type_params.clone()).unwrap_or_default();
        let generic = !own_type_params(f, &block).is_empty();
        let (params, ret) = match self.symbol_types.get(&of) {
            Some(Type::Fn { params, ret }) => (
                params
                    .iter()
                    .zip(&untyped)
                    .map(|(p, &open)| if open { Type::Error } else { p.ty.clone() })
                    .collect(),
                // An unwritten return is `()` when the body never returns a
                // value; an error type would report a missing `return`.
                if ret_written {
                    (**ret).clone()
                } else if !self.has_explicit_return(&f.body) {
                    Type::Unit
                } else {
                    Type::Error
                },
            ),
            _ => return,
        };
        let span = self.gradual.fns[&of].span;
        // Made at no caller's `T`: generic over nothing (GC23). A method's
        // probe has no receiver: `self` is its block's own type.
        let probe = self.new_copy(of, params, ret, None, Vec::new(), span, None, Vec::new());
        self.gradual.copies[probe].checked = true;
        let decl = self.gradual.copies[probe].decl.clone();
        let outer = self.gradual.current.replace(probe);
        let was_probing = std::mem::replace(&mut self.gradual.probing, true);
        let before = self.errors.len();
        self.check_gradual_body(of, None, &decl);
        self.propagate_constraints();
        let found: Vec<TypeError> = self.errors.drain(before..).collect();
        let keys = found.iter().map(error_key).collect();
        if generic {
            self.gradual.bound_errors.insert(of, found);
        }
        self.gradual.probing = was_probing;
        self.gradual.current = outer;
        // It made no copies, so it is still the last.
        debug_assert_eq!(probe, self.gradual.copies.len() - 1);
        self.gradual.copies.pop();
        self.gradual.written_errors.insert(of, keys);
    }

    /// A call that still waits on its receiver once every body is walked,
    /// to a method that may be checked per call: `let a = Holder(value: 5)`
    /// then `a.dbl(1.5)`, with `dbl` in an `extend Holder<i64>` block. Which
    /// block the call reaches turns on the `5`, which nothing settles, so the
    /// call was resolved only after literal defaulting: long after the copies
    /// were made, and `dbl` had been checked as uncalled, as written. Nothing
    /// is left to settle the receiver but its default (type.gradual/GC22), so
    /// it takes it here and the call makes its copy like any other. `true`
    /// when a receiver was settled.
    fn settle_gradual_receivers(&mut self) -> bool {
        let names: HashSet<String> = self
            .gradual
            .methods
            .values()
            .filter_map(|sym| match &self.gradual.fns.get(sym)?.kind {
                DeclKind::Fn(f) => Some(f.name.clone()),
                _ => None,
            })
            .collect();
        if names.is_empty() {
            return false;
        }
        let receivers: Vec<Type> = self
            .ctx
            .constraints
            .iter()
            .chain(&self.deferred_methods)
            .filter_map(|c| match c {
                TypeConstraint::HasMethod { ty, method, .. } if names.contains(method) => Some(self.ctx.apply(ty)),
                _ => None,
            })
            .collect();
        let open: Vec<rask_types::TypeVarId> = self
            .ctx
            .literal_vars
            .keys()
            .copied()
            .filter(|&id| {
                let tail = self.ctx.apply(&Type::Var(id));
                matches!(tail, Type::Var(_)) && receivers.iter().any(|r| *r == tail || type_contains(r, &tail))
            })
            .collect();
        if open.is_empty() {
            return false;
        }
        self.ctx.apply_literal_defaults_where(|id| open.contains(&id));
        // A call that deferred itself waits for the retry after defaulting;
        // its receiver is settled now, so it goes round with the rest.
        let (retry, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.deferred_methods)
            .into_iter()
            .partition(|c| matches!(c, TypeConstraint::HasMethod { method, .. } if names.contains(method)));
        self.deferred_methods = keep;
        for c in retry {
            self.ctx.add_constraint(c);
        }
        true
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
        let mut out = decls.to_vec();
        let (copies, methods) = self.copies_by_home(self.gradual.copies.iter().filter(|c| c.merged_into.is_none()));
        place_copies(&mut out, &self.replaced_originals(), copies, &methods);
        Some(out)
    }

    /// Free functions' copies, and methods' copies with the block each goes
    /// in.
    fn copies_by_home<'c>(&self, copies: impl Iterator<Item = &'c Copy>) -> (Vec<Decl>, Vec<(NodeId, FnDecl)>) {
        let mut free = Vec::new();
        let mut methods = Vec::new();
        for c in copies {
            match (self.gradual.homes.get(&c.of), &c.decl.kind) {
                (Some(home), DeclKind::Fn(f)) => methods.push((home.block, f.clone())),
                _ => free.push(c.decl.clone()),
            }
        }
        (free, methods)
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
        let keys: Vec<Vec<Type>> = (0..n)
            .map(|i| {
                let c = &self.gradual.copies[i];
                let receiver = c.receiver.iter().flat_map(|r| r.args.iter().map(|(_, t)| t.clone()));
                let own = c.own.iter().map(|(_, t)| t.clone());
                receiver.chain(own).chain(self.applied(&c.params)).map(|t| self.ctx.apply(&t)).collect()
            })
            .collect();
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
        let mut filed: HashMap<(rask_types::TypeId, String), usize> = HashMap::new();
        for i in 0..n {
            if self.gradual.copies[i].merged_into.is_some() {
                continue;
            }
            let of = self.gradual.copies[i].of;
            let k = count.entry(of).or_insert(0);
            *k += 1;
            let k = *k;
            // The first copy of a function that no longer exists as written
            // can have its name.
            let renamed = k > 1 || self.gradual.kept.contains(&of);
            if let Some(home) = self.gradual.homes.get(&of) {
                // Copies share their type's method table, which two blocks
                // can each declare a method of one name in (`extend
                // Holder<i64>` and `extend Holder<string>` both with `lab`):
                // the suffix counts per type and name, not per declaration.
                let DeclKind::Fn(f) = &self.gradual.fns[&of].kind else { unreachable!("methods are functions") };
                let suffix = renamed.then(|| {
                    let n = filed.entry((home.type_id, f.name.clone())).or_insert(1);
                    *n += 1;
                    *n
                });
                self.file_method_copy(i, suffix);
                continue;
            }
            let original = &self.gradual.fns[&of];
            let DeclKind::Fn(f) = &original.kind else { unreachable!("functions only") };
            let base = self.resolved.link_symbols.get(&original.id).cloned().unwrap_or_else(|| f.name.clone());
            if renamed {
                let id = self.gradual.copies[i].decl.id;
                self.resolved.link_symbols.insert(id, format!("{base}${k}"));
            }
        }
        let kept = || self.gradual.copies.iter().filter(|c| c.merged_into.is_none());
        let copy_of = kept()
            .filter_map(|c| match (&c.decl.kind, &self.gradual.fns[&c.of].kind) {
                (DeclKind::Fn(copy), DeclKind::Fn(original)) => Some((copy.id, original.id)),
                _ => None,
            })
            .collect();
        let (copies, methods) = self.copies_by_home(kept());
        GradualCopies { copies, methods, replaced: self.replaced_originals(), copy_of }
    }

    /// A renaming copy's open types (`Copy::open`): before its body is
    /// checked, what the caller has settled goes in, in the copy's names;
    /// after, what the body settled comes out, in the caller's.
    fn link_open_types(&mut self, i: usize, inward: bool) {
        let c = &self.gradual.copies[i];
        let (open, generics, span) = (c.open.clone(), c.generics.clone(), c.call);
        for (outer, inner) in open {
            let result = if inward {
                let settled = self.ctx.apply(&outer);
                if matches!(settled, Type::Var(_)) {
                    continue;
                }
                self.unify(&inner, &in_copy_names(&settled, &generics), span)
            } else {
                let settled = self.ctx.apply(&inner);
                if matches!(settled, Type::Var(_)) {
                    continue;
                }
                self.unify(&outer, &in_caller_names(&settled, &generics), span)
            };
            if let Err(e) = result {
                self.errors.push(e);
            }
        }
    }

    /// Each checked renaming copy's open types, linked again: a type the
    /// caller settles after the copy's body was checked (by another copy, or
    /// a receiver) has to reach the copy too, and the other way round. True
    /// when that settled anything.
    fn relink_open_types(&mut self) -> bool {
        let snapshot = |this: &Self| -> Vec<Type> {
            this.gradual
                .copies
                .iter()
                .flat_map(|c| c.open.iter().flat_map(|(o, i)| [o.clone(), i.clone()]))
                .map(|t| this.ctx.apply(&t))
                .collect()
        };
        let before = snapshot(self);
        for i in 0..self.gradual.copies.len() {
            if !self.gradual.copies[i].checked || self.gradual.copies[i].open.is_empty() {
                continue;
            }
            let at = self.errors.len();
            self.link_open_types(i, true);
            self.link_open_types(i, false);
            let found: Vec<TypeError> = self.errors.drain(at..).collect();
            self.gradual.copy_errors.extend(found.into_iter().map(|e| (i, e)));
        }
        self.propagate_constraints();
        snapshot(self) != before
    }

    /// Once no copy is left to check, nothing can settle a renaming copy's
    /// open type to a name only one side has, so a pair still open on both
    /// sides becomes one variable and defaults as one: an unsuffixed literal
    /// gets the same type in the caller and the copy.
    fn join_open_types(&mut self) {
        for i in 0..self.gradual.copies.len() {
            let c = &self.gradual.copies[i];
            let (open, span) = (c.open.clone(), c.call);
            for (outer, inner) in open {
                let (o, n) = (self.ctx.apply(&outer), self.ctx.apply(&inner));
                if matches!((&o, &n), (Type::Var(_), Type::Var(_))) {
                    if let Err(e) = self.unify(&o, &n, span) {
                        self.gradual.copy_errors.push((i, e));
                    }
                }
            }
        }
    }

    /// A method's copy, once its types are settled: the signature calls
    /// dispatch on, filed under the copy's own name when it has one
    /// (`dbl$copy2`), and its calls pointed at it.
    fn file_method_copy(&mut self, i: usize, number: Option<usize>) {
        let c = &self.gradual.copies[i];
        let generics = c.generics.clone();
        let params: Vec<Type> = self.applied(&c.params).iter().map(|t| in_copy_names(t, &generics)).collect();
        let (of, ret) = (c.of, in_copy_names(&self.ctx.apply(&c.ret), &generics));
        let original = self.gradual.fns[&of].id;
        let type_id = self.gradual.homes[&of].type_id;
        let DeclKind::Fn(f) = &mut self.gradual.copies[i].decl.kind else { unreachable!("methods are functions") };
        if let Some(k) = number {
            f.name = format!("{}$copy{k}", f.name);
        }
        let (name, body) = (f.name.clone(), f.id);
        let filed = number.is_some();
        let Some(mut sig) = self.method_sig_declared(type_id, original) else {
            unreachable!("a declared method has a signature")
        };
        let Some(
            rask_types::TypeDef::Struct { methods, .. }
            | rask_types::TypeDef::Enum { methods, .. }
            | rask_types::TypeDef::NominalAlias { methods, .. }
            | rask_types::TypeDef::Primitive { methods, .. },
        ) = self.types.get_mut(type_id)
        else {
            unreachable!("a method's home is a type with methods")
        };
        sig.name = name.clone();
        sig.decl = Some(body);
        for ((ty, _), settled) in sig.params.iter_mut().zip(params) {
            *ty = settled;
        }
        sig.ret = ret;
        // A copy made at a caller's `T` (GC23) is a method generic over it.
        sig.type_params = generics.iter().map(|g| (g.name.clone(), g.bounds.clone())).collect();
        match methods.iter().position(|m| m.decl == Some(original)).filter(|_| !filed) {
            // The first copy takes the method's place.
            Some(at) => methods[at] = sig,
            None => methods.push(sig),
        }
        for (_, call) in self.gradual.copies[i].uses.clone() {
            let Some(call) = call else { continue };
            if let Some(Callee::Method { method, body: runs, .. }) = self.call_targets.get_mut(&call) {
                *method = name.clone();
                *runs = Some(body);
            }
            if filed {
                self.filed_methods.calls.insert(call, name.clone());
            }
        }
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
        Type::Array { elem, .. } | Type::RawPtr(elem) | Type::Heap(elem) | Type::ArrayView(elem) | Type::SimdVector { elem, .. } => below(elem),
        Type::Result { ok, err } => below(ok) || below(err),
        Type::InterfaceObject { args, .. } => args.iter().any(below),
        _ => false,
    }
}

