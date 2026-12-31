// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Type definitions used throughout the checker.

use std::collections::HashMap;

use rask_ast::NodeId;
use rask_ast::ty::ParamMode;
use rask_resolve::SymbolId;

use super::type_table::TypeTable;
use rask_types::{ErrorWrap, MethodSig, TypeBinding, TypeDef};

use rask_types::{Type, TypeId};

/// The function a call expression resolves to (CALL6). Recorded once during
/// type checking so lowering and the hidden-param pass never re-derive it
/// from a reconstructed name.
///
/// A structured id, never a name string:
/// - `Free` for `f(...)` — the callee's resolved symbol.
/// - `Method` for `recv.m(...)` / `T.m(...)` — the *resolved* receiver type
///   plus the method name selected by dispatch. Methods have no single symbol
///   id yet, so `(receiver type, name)` stands in as the structured id.
///
/// The receiver is stored fully applied — substitutions run, aliases resolved —
/// which is the part consumers can't reconstruct. `node_types` holds whatever
/// the receiver *expression* was assigned, and that is routinely still a type
/// variable (or missing entirely, for nodes synthesized after checking).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Callee {
    Free(SymbolId),
    Method {
        recv: Type,
        method: String,
        /// XC4/XC5: the package whose `extend` block supplies this method, when
        /// more than one declares it. `None` is the ordinary case — one block,
        /// one body, nothing to choose between.
        package: Option<String>,
        /// The declaration the call runs, when the checker could tell: the
        /// receiver was concrete and the method has a body of its own. A
        /// receiver that is a type parameter leaves it to each instance
        /// (`TypeTable::method_body`).
        body: Option<NodeId>,
    },
}

/// A stdlib module's function named as a value (`TypedProgram::module_function_values`).
#[derive(Debug, Clone)]
pub struct ModuleFunctionValue {
    /// The declaration in the module's `extend` block.
    pub decl: NodeId,
    /// The module's own name, whatever an import aliased it to (`fs`).
    pub module: String,
    /// The function's own name there (`exists`).
    pub function: String,
}

/// A call's parameter modes, in parameter order (the order `place_args`
/// leaves the arguments in), and whether it takes its receiver.
#[derive(Debug, Clone, Default)]
pub struct CallModes {
    pub takes_self: bool,
    pub params: Vec<ParamMode>,
}

impl Callee {
    /// The receiver's TypeId, for user-defined types. `None` for stdlib and
    /// primitive receivers, which have no entry in the type table.
    pub fn recv_type_id(&self) -> Option<TypeId> {
        match self {
            Callee::Method { recv: Type::Named(id), .. } => Some(*id),
            Callee::Method { recv: Type::Generic { base, .. }, .. } => Some(*base),
            _ => None,
        }
    }
}

/// Canonical name for a method receiver, matching how monomorphization mangles
/// `{Type}_{method}`. Returns `None` for receivers that don't qualify a method
/// name on their own (bare type variables, tuples, unit).
pub fn receiver_name(ty: &Type, types: &TypeTable) -> Option<String> {
    match ty {
        Type::Named(id) | Type::Generic { base: id, .. } => {
            types.get(*id).map(|_| types.type_name(*id))
        }
        Type::UnresolvedNamed(name) => Some(name.clone()),
        Type::UnresolvedGeneric { name, .. } => Some(name.clone()),
        Type::String => Some("string".to_string()),
        Type::Bytes => Some("bytes".to_string()),
        // `T?` is `T or none`; it dispatches as Option, everything else as Result.
        Type::Result { err, .. } if **err == Type::None => Some("Option".to_string()),
        Type::Result { .. } => Some("Result".to_string()),
        Type::RawPtr(_) => Some("Ptr".to_string()),
        Type::Bool => Some("bool".to_string()),
        Type::Char => Some("char".to_string()),
        Type::I8 => Some("i8".to_string()),
        Type::I16 => Some("i16".to_string()),
        Type::I32 => Some("i32".to_string()),
        Type::I64 => Some("i64".to_string()),
        Type::I128 => Some("i128".to_string()),
        Type::U8 => Some("u8".to_string()),
        Type::U16 => Some("u16".to_string()),
        Type::U32 => Some("u32".to_string()),
        Type::U64 => Some("u64".to_string()),
        Type::U128 => Some("u128".to_string()),
        Type::Isize => Some("isize".to_string()),
        Type::Usize => Some("usize".to_string()),
        Type::F32 => Some("f32".to_string()),
        Type::F64 => Some("f64".to_string()),
        Type::InterfaceObject { interface_name, .. } => Some(interface_name.clone()),
        _ => None,
    }
}

/// type.generics/GT7: a call through a bound naming a generic interface's
/// conformance. Which filed method that is depends on what the bound's
/// parameter turns out to be, so the backends look it up per instantiation.
#[derive(Debug, Clone, PartialEq)]
pub struct ConformanceCall {
    /// The method as written.
    pub method: String,
    /// The bound's interface arguments, in the generic body's own terms.
    pub args: Vec<Type>,
}

/// A literal built by its type's conformance (type.primitives/L9).
#[derive(Debug, Clone, PartialEq)]
pub struct LiteralConversion {
    /// The type the literal builds.
    pub ty: TypeId,
    /// The literal's value, as the conversion's parameter takes it.
    pub value: LiteralValue,
    /// The conversion, as the stdlib's interface declares it.
    pub method: String,
    /// Where the literal is: a conversion that fails is an error here.
    pub span: rask_ast::Span,
}

/// What a converted literal hands its conversion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LiteralValue {
    /// For `FromLiteral<i64>`.
    Int(i64),
    /// For `FromLiteral<f64>`.
    Float(f64),
}

/// What `.hash()`, `.eq(…)` or `.clone()` on a tuple, optional or result runs.
/// A wrapper declares no methods, so the call reaches the function the checker
/// wrote for its type, or is the value itself when a copy is already a clone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WrapperMethod {
    Runs(rask_resolve::SymbolId),
    IsCopy,
}

impl TypedProgram {
    /// Whether `sym` is an `extern "C"` declaration.
    pub fn is_extern_fn(&self, sym: SymbolId) -> bool {
        self.symbols.get(sym).is_some_and(|s| matches!(s.kind, rask_resolve::SymbolKind::ExternFunction { .. }))
    }

    /// What `method` on a value of wrapper type `recv` runs. Asked at an
    /// instance of a generic body, where a call through a bound
    /// (`K: Hashable`) lands on whatever `K` is; outside one the checker
    /// rewrote the call itself (`wrapper_calls`). `None` when `recv` isn't a
    /// wrapper or nothing was written for it.
    ///
    /// A newtype that writes no `clone` clones as what it wraps, so `T` bound
    /// to `type Pair = (Names, i64)` runs the tuple's clone.
    pub fn wrapper_method(&self, recv: &Type, method: &str) -> Option<WrapperMethod> {
        let peeled;
        let recv = if method == "clone" {
            peeled = self.types.clone_as(recv);
            &peeled
        } else {
            recv
        };
        let fns = self.wrapper_fns.iter().find(|w| &w.ty == recv)?;
        fns.methods.iter().find(|(m, _)| m == method).map(|(_, run)| *run)
    }

    /// A call to one of `reflect`'s functions, however it was written
    /// (`reflect.fields<T>()`, or `fields<T>()` after `import reflect.fields`):
    /// the function's name and the type arguments written on it.
    pub fn reflect_call<'e>(&self, e: &'e rask_ast::expr::Expr) -> Option<(String, &'e [rask_ast::ty::TypeExpr])> {
        use rask_ast::expr::ExprKind;
        use rask_resolve::SymbolKind;
        let written = match &e.kind {
            ExprKind::MethodCall { type_args: Some(args), .. } => args.as_slice(),
            ExprKind::Call { func, .. } => func.written_type_args(),
            _ => return None,
        };
        // What the checker bound the call to. The stdlib's bodies have only this.
        if let Some(Callee::Method { recv, method, .. }) = self.call_targets.get(&e.id) {
            let module = receiver_name(recv, &self.types)?;
            return (module == "reflect").then(|| (method.clone(), written));
        }
        // A generic body checked per instance has no checked calls as
        // written; what the resolver bound its names to answers there.
        let bound = |id: NodeId| self.symbols.get(*self.resolutions.get(&id)?).map(|s| &s.kind);
        match &e.kind {
            ExprKind::MethodCall { object, method, .. } => match bound(object.id)? {
                SymbolKind::BuiltinModule { module } if module.name() == "reflect" => Some((method.clone(), written)),
                _ => None,
            },
            ExprKind::Call { func, .. } => match bound(func.id)? {
                SymbolKind::ModuleFunction { module, function } if module == "reflect" => Some((function.clone(), written)),
                _ => None,
            },
            _ => None,
        }
    }

    /// What a method call's declaration says it does (`@grows`, `@shrinks`,
    /// `@io`, `@waits`). Nothing for a call that isn't a method call or whose
    /// method declares none.
    pub fn declared_effects(&self, call: NodeId) -> rask_ast::decl::DeclaredEffects {
        let Some(callee @ Callee::Method { method, .. }) = self.call_targets.get(&call) else {
            return Default::default();
        };
        callee
            .recv_type_id()
            .and_then(|id| self.types.get(id))
            .and_then(|def| match def {
                TypeDef::Struct { methods, .. }
                | TypeDef::Enum { methods, .. }
                | TypeDef::NominalAlias { methods, .. } => {
                    methods.iter().find(|m| m.name == *method).map(|m| m.effect)
                }
                _ => None,
            })
            .unwrap_or_default()
    }

    /// What each call the checker resolved runs, keyed by the call's node:
    /// the method a method call reaches and what it does to its receiver's
    /// size, and which calls go through a local binding instead of naming a
    /// function.
    pub fn call_targets(&self) -> rask_ast::decl::CallTargets {
        use rask_resolve::SymbolKind;
        let mut out = rask_ast::decl::CallTargets::default();
        for (node, callee) in &self.call_targets {
            match callee {
                Callee::Method { recv, method, .. } => {
                    if let Type::UnresolvedNamed(param) = recv {
                        out.param_methods.insert(*node, (param.clone(), method.clone()));
                    }
                    if let Some(ty) = receiver_name(recv, &self.types) {
                        out.methods.insert(*node, rask_ast::decl::MethodTarget {
                            name: format!("{ty}.{method}"),
                            effect: self.declared_effects(*node),
                        });
                    }
                }
                Callee::Free(sym) => {
                    let local = self.symbols.get(*sym).is_some_and(|s| {
                        matches!(s.kind, SymbolKind::Variable { .. } | SymbolKind::Constant { .. } | SymbolKind::Parameter { .. })
                    });
                    if local {
                        out.value_calls.insert(*node);
                    }
                }
            }
        }
        let target = |ty: &Type| match ty {
            Type::UnresolvedNamed(name) => Some(rask_ast::decl::TypeArgTarget::Param(name.clone())),
            ty => Some(rask_ast::decl::TypeArgTarget::Named(receiver_name(ty, &self.types)?)),
        };
        for (node, bindings) in &self.call_type_args {
            let args: Vec<_> =
                bindings.iter().filter_map(|b| Some((b.param.clone(), target(&b.ty)?))).collect();
            out.type_args.entry(*node).or_default().extend(args);
        }
        // A method of a generic type also binds the type's parameters, from
        // the receiver: `Holder(x: Green(..)).call()` runs `call` with `T` as
        // `Green` (generics/G6a).
        for (node, callee) in &self.call_targets {
            let Callee::Method { recv: Type::Generic { base, args }, .. } = callee else { continue };
            let Some(def) = self.types.get(*base) else { continue };
            let bound: Vec<_> = def
                .type_params()
                .iter()
                .zip(args)
                .filter_map(|(param, rask_types::GenericArg::Type(ty))| Some((param.clone(), target(ty)?)))
                .collect();
            out.type_args.entry(*node).or_default().extend(bound);
        }
        for (node, sym) in &self.resolutions {
            let function = self.symbols.get(*sym).is_some_and(|s| {
                matches!(s.kind, SymbolKind::Function { .. } | SymbolKind::ExternFunction { .. })
            });
            if function {
                out.function_refs.insert(*node);
            }
        }
        out
    }

    /// Program functions whose name is already some method's symbol, each
    /// against a symbol of its own, by `Decl` id: `Vec_len` → `Vec_len#fn`.
    ///
    /// A method `m` on `T` is `T_m` to every backend, and a function is its
    /// name, so `func Vec_len` and `Vec.len` were one symbol. `#` is in no
    /// identifier, so the new name can't be one either. The method keeps its
    /// symbol because the stdlib's tables, and MIR's own spellings for it, are
    /// keyed on that. The entry point and a function with a foreign ABI keep theirs:
    /// something outside the program calls them by it.
    fn functions_needing_symbols(&self, decls: &[rask_ast::decl::Decl]) -> HashMap<NodeId, String> {
        use rask_ast::decl::DeclKind;
        let method_symbols: std::collections::HashSet<String> = self
            .types
            .types
            .iter()
            .flat_map(|def| {
                let methods: &[MethodSig] = match def {
                    TypeDef::Struct { methods, .. }
                    | TypeDef::Enum { methods, .. }
                    | TypeDef::NominalAlias { methods, .. } => methods,
                    _ => &[],
                };
                let ty = def.name();
                methods.iter().map(move |m| format!("{ty}_{}", m.name))
            })
            .collect();
        // A C function an extern links to. A program function of that name
        // was the same symbol in the object, so `pa.labs` called the root's
        // own `func labs` (#1754).
        let c_symbols: std::collections::HashSet<String> = decls
            .iter()
            .filter_map(|d| match &d.kind {
                DeclKind::Extern(e) if rask_ast::attr::c_macro(&e.attrs).is_none() => Some(e.c_symbol()),
                _ => None,
            })
            .collect();
        decls
            .iter()
            .filter_map(|d| match &d.kind {
                DeclKind::Fn(f)
                    if Some(f.id) != self.entry
                        && f.abi.is_none()
                        && !self.link_symbols.contains_key(&d.id)
                        && (method_symbols.contains(&f.name)
                            || c_symbols.contains(&f.name)
                            || rask_stdlib::mir_metadata::is_method_symbol(&f.name)) =>
                {
                    Some((d.id, format!("{}#fn", f.name)))
                }
                _ => None,
            })
            .collect()
    }

    /// Hand the checker's own declarations to the program: the derived
    /// `eq`/`hash`/`compare` bodies and wrapper functions it wrote and
    /// checked, and every `==` on two wrappers turned into a call to the
    /// wrapper's `eq` (`checker/derive.rs`).
    ///
    /// Also writes each transparent alias's target where the alias was named.
    ///
    /// Done here, by the entry points that check a program, rather than by
    /// whoever runs next: every pass after this one reads the declarations,
    /// and none of them should have to know the checker wrote some.
    /// Write each call the checker placed into its declaration: arguments in
    /// parameter order, defaults filled in. Without it on the stdlib's copy, a
    /// stdlib body calling a method with a default argument reached codegen
    /// one argument short.
    fn place_args(&self, decls: &mut Vec<rask_ast::decl::Decl>) {
        // Calls the checker placed: each argument moves to its parameter, and
        // a parameter left out gets its default. Where that would change
        // which argument's code runs first, those arguments are bound to
        // temporaries beforehand, in written order, and the call reads them.
        struct Places<'a> {
            placed: &'a HashMap<NodeId, Vec<PlacedArg>>,
            hoists: &'a HashMap<NodeId, ArgHoist>,
            done: std::collections::HashSet<NodeId>,
        }
        impl rask_ast::rewrite::Rewrite for Places<'_> {
            fn expr(&mut self, e: &mut rask_ast::expr::Expr) {
                use rask_ast::expr::{ArgMode, CallArg, Expr, ExprKind};
                use rask_ast::stmt::{Stmt, StmtKind};
                let Some(placed) = self.placed.get(&e.id) else { return };
                // The call is still inside the block that replaces it.
                if !self.done.insert(e.id) {
                    return;
                }
                let (ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. }) = &mut e.kind else { return };
                if placed.iter().any(|p| matches!(p, PlacedArg::Written(i) if *i >= args.len())) {
                    return;
                }
                let mut written = std::mem::take(args);
                let mut lets = Vec::new();
                if let Some(hoist) = self.hoists.get(&e.id) {
                    for (arg, let_id, ident) in &hoist.binds {
                        let name = format!("__arg_{}", let_id.0);
                        let span = written[*arg].expr.span;
                        let read = Expr { id: *ident, kind: ExprKind::Ident(name.clone()), span };
                        let init = std::mem::replace(&mut written[*arg].expr, read);
                        lets.push(Stmt { id: *let_id, kind: StmtKind::Let { name, name_span: span, ty: None, init }, span });
                    }
                }
                *args = placed
                    .iter()
                    .map(|p| match p {
                        PlacedArg::Written(i) => written[*i].clone(),
                        PlacedArg::Default(expr) => CallArg { name: None, mode: ArgMode::Default, expr: expr.clone(), name_span: rask_ast::Span::new(0, 0) },
                    })
                    .collect();
                if let Some(hoist) = self.hoists.get(&e.id) {
                    let span = e.span;
                    let call = Expr { id: e.id, kind: std::mem::replace(&mut e.kind, ExprKind::Bool(false)), span };
                    lets.push(Stmt { id: hoist.block, kind: StmtKind::Expr(call), span });
                    e.id = hoist.block;
                    e.kind = ExprKind::Block(lets);
                }
            }
        }
        if !self.arg_places.is_empty() {
            rask_ast::rewrite::rewrite_decls(
                decls,
                &mut Places { placed: &self.arg_places, hoists: &self.arg_hoists, done: Default::default() },
            );
        }
    }

    /// Write into `decls` what the checker decided about particular nodes:
    /// a `==` on two wrappers sent to the wrapper's `eq`, a `.clone()` that is
    /// a copy, a collection standing for a `Sequence`, a call's arguments
    /// placed. Keyed by node, so it applies to any copy of checked
    /// declarations: the program's, and each fresh copy of the stdlib's bodies
    /// a backend compiles. Those copies used to get only the placed arguments,
    /// so a stdlib body couldn't write what a program can (#1621).
    /// The stdlib bodies this program carries, with what the checker decided
    /// about them written in: the copy every pass after the check compiles.
    pub fn stdlib_bodies(&self) -> Vec<rask_ast::decl::Decl> {
        let mut bodies = rask_stdlib::StubRegistry::compilable_decls(&self.stdlib_reach).to_vec();
        self.rewrite_checked_nodes(&mut bodies);
        bodies
    }

    pub fn rewrite_checked_nodes(&self, decls: &mut Vec<rask_ast::decl::Decl>) {
        if !self.heap_index_derefs.is_empty() {
            rask_ast::rewrite::rewrite_decls(decls, &mut HeapIndexDerefs(&self.heap_index_derefs));
        }
        rask_ast::rewrite::rewrite_decls(decls, &mut Calls(&self.wrapper_calls, &self.copied_clones));

        // A collection standing in for a `Sequence<E>` (SEQ48) gets the
        // `as_sequence()` the checker typed for it. The wrapping call is the
        // node the slot's type and the call's target were recorded on.
        // The walk goes on into the wrapped value, which still has its own
        // id, so each one is wrapped once.
        struct ChainHeads<'a>(&'a HashMap<NodeId, NodeId>, std::collections::HashSet<NodeId>);
        impl rask_ast::rewrite::Rewrite for ChainHeads<'_> {
            fn expr(&mut self, e: &mut rask_ast::expr::Expr) {
                use rask_ast::expr::{Expr, ExprKind};
                let Some(call) = self.0.get(&e.id) else { return };
                if !self.1.insert(e.id) {
                    return;
                }
                let span = e.span;
                let value = std::mem::replace(e, Expr { id: *call, kind: ExprKind::Bool(false), span });
                e.kind = ExprKind::MethodCall {
                    object: Box::new(value),
                    method: "as_sequence".to_string(),
                    type_args: None,
                    args: Vec::new(), method_span: rask_ast::Span::new(0, 0)
                };
            }
        }
        if !self.sequence_coercions.is_empty() {
            rask_ast::rewrite::rewrite_decls(decls, &mut ChainHeads(&self.sequence_coercions, Default::default()));
        }

        self.place_args(decls);
        self.reads_as.rewrite(decls);
        self.filed_methods.rewrite(decls);
    }

    pub fn attach_derived(&mut self, decls: &mut Vec<rask_ast::decl::Decl>) {
        self.rewrite_checked_nodes(decls);

        if !self.struct_shorthand_patterns.is_empty() {
            struct_shorthands(decls, &self.struct_shorthand_patterns);
        }

        // A program type sharing a stdlib type's name has gone by its symbol
        // in the table since it was registered (`TypeTable::written_names`).
        // From here the written name means the stdlib's type, the way it
        // does inside the stdlib's bodies; the backends read the checker's
        // types by declaration, so the program's never reaches them by name
        // (#1333). What the checker wrote itself is named from the table
        // already, which is why this runs before those are added.
        self.types.release_written_names();

        // A program function gets a symbol of its own when its name is one the
        // backends already use for a method: `func Vec_len(v)` and `v.len()`
        // were one `Vec_len` to native, and the method call ran the program's
        // body (#1307). By declaration, not by name: a dependency's `extern
        // func labs` keeps its name while the program's `func labs` moves.
        let symbols = self.functions_needing_symbols(decls);
        self.link_symbols.extend(symbols);

        let mut derived = std::mem::take(&mut self.derived_decls);
        rask_ast::rewrite::rewrite_decls(&mut derived, &mut Calls(&self.wrapper_calls, &self.copied_clones));
        self.derived_ids.extend(derived.iter().map(|d| d.id));
        decls.extend(derived);
    }
}

/// A concrete error boxed into `any I` where it leaves a function.
#[derive(Debug, Clone)]
pub struct ErasedError {
    /// The error being boxed, in the body's own terms: a generic body's
    /// mentions its parameters.
    pub error: Type,
    /// What it's boxed as.
    pub boxed: BoxedAs,
}

/// TR5: what a value is boxed as. The interface's symbol
/// (`TypeTable::interface_symbol`), and the package whose code does the
/// boxing when the build has a foreign conformance (XC5): two packages can
/// each make the same type conform, and a box made in `libb` runs `libb`'s
/// bodies (#1771).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BoxedAs {
    pub interface: String,
    pub package: Option<String>,
    /// The interface's declaration and arguments. A type conforming to
    /// `Render<Html>` and `Render<Text>` has two `render` bodies; a box of
    /// `any Render<Text>` takes the one whose `F` is `Text` (#1759).
    pub decl: Option<TypeId>,
    pub args: Vec<Type>,
}

/// Where an `extend` block's method is filed under a name of its own, and the
/// calls that reach it: written into the declarations so every backend sees
/// one name per body.
#[derive(Debug, Clone, Default)]
pub struct FiledMethods {
    /// `(impl block, method as written)` → the name it's filed under.
    pub decls: HashMap<(NodeId, String), String>,
    /// A call → the filed name of the method it reaches.
    pub calls: HashMap<NodeId, String>,
}

impl FiledMethods {
    fn rewrite(&self, decls: &mut Vec<rask_ast::decl::Decl>) {
        if self.decls.is_empty() && self.calls.is_empty() {
            return;
        }
        for decl in decls.iter_mut() {
            if let rask_ast::decl::DeclKind::Impl(i) = &mut decl.kind {
                for m in &mut i.methods {
                    if let Some(filed) = self.decls.get(&(decl.id, m.name.clone())) {
                        m.name = filed.clone();
                    }
                }
            }
        }
        struct Calls<'a>(&'a HashMap<NodeId, String>);
        impl rask_ast::rewrite::Rewrite for Calls<'_> {
            fn expr(&mut self, e: &mut rask_ast::expr::Expr) {
                if let Some(filed) = self.0.get(&e.id) {
                    if let rask_ast::expr::ExprKind::MethodCall { method, .. } = &mut e.kind {
                        *method = filed.clone();
                    }
                }
            }
        }
        rask_ast::rewrite::rewrite_decls(decls, &mut Calls(&self.calls));
    }
}

/// The wrapper `==` calls and copied clones the checker recorded, keyed by
/// node (`rewrite_checked_nodes`).
struct Calls<'a>(&'a HashMap<NodeId, (NodeId, String)>, &'a std::collections::HashSet<NodeId>);
impl rask_ast::rewrite::Rewrite for Calls<'_> {
    fn expr(&mut self, e: &mut rask_ast::expr::Expr) {
        use rask_ast::expr::{Expr, ExprKind, CallArg, ArgMode};
        if self.1.contains(&e.id) {
            if let ExprKind::MethodCall { object, .. } = &e.kind {
                *e = object.as_ref().clone();
            }
            return;
        }
        let Some((callee, name)) = self.0.get(&e.id) else { return };
        let old = std::mem::replace(&mut e.kind, ExprKind::Bool(false));
        let ExprKind::MethodCall { object, mut args, .. } = old else {
            e.kind = old;
            return;
        };
        let mut call_args = vec![CallArg { name: None, mode: ArgMode::Default, expr: *object, name_span: rask_ast::Span::new(0, 0) }];
        call_args.extend(args.drain(..).map(|a| CallArg { name: None, mode: ArgMode::Default, expr: a.expr, name_span: rask_ast::Span::new(0, 0) }));
        e.kind = ExprKind::Call {
            func: Box::new(Expr { id: *callee, kind: ExprKind::Ident(name.clone()), span: e.span }),
            args: call_args,
        };
    }
}

/// Arguments of a placed call bound to temporaries so they run in the order
/// written (`arg_labels::plan_hoist`).
#[derive(Debug, Clone)]
pub struct ArgHoist {
    /// The block that replaces the call.
    pub block: NodeId,
    /// `(written argument, its let's id, the temporary's use's id)`, in
    /// written order.
    pub binds: Vec<(usize, NodeId, NodeId)>,
}

/// Where one parameter's argument comes from in a placed call.
#[derive(Debug, Clone)]
pub enum PlacedArg {
    /// The argument written at this index.
    Written(usize),
    /// The parameter's default, copied for this call.
    Default(rask_ast::expr::Expr),
}

/// Result of type checking.
/// An extern's callback and context pair (struct.c-interop/CB3).
#[derive(Debug, Clone)]
pub struct CContext {
    pub spec: rask_ast::attr::ContextSpec,
    /// The callback's parameters as C declares them, context included.
    pub c_params: Vec<Type>,
    pub ret: Type,
}

/// An extern that stands for a C function-like macro (PP4).
#[derive(Debug, Clone)]
pub struct CMacroDef {
    /// The extern's name, unique in the program: a header package's macro
    /// carries its link symbol (`c.F`).
    pub name: String,
    /// The macro's name in C: `@c_name` when an import renamed it.
    pub c_name: String,
    pub params: Vec<String>,
    /// The parsed body and its text, or why it can't be called.
    pub body: Result<(String, rask_c_parse::cexpr::CExpr), String>,
    /// The header a macro that reads memory is compiled with.
    pub header: Option<String>,
}

#[derive(Debug)]
pub struct TypedProgram {
    /// The stdlib files this program carries: every `core` and `alloc`
    /// file, and the `std` libraries it imports (#2903). Everything after
    /// the check takes the stdlib through `stdlib_bodies`, so a library the
    /// checker skipped is never instantiated or lowered unchecked.
    pub stdlib_reach: rask_stdlib::Reach,
    /// Resolved symbols from name resolution.
    pub symbols: rask_resolve::SymbolTable,
    /// Symbol resolutions from name resolution.
    pub resolutions: HashMap<NodeId, SymbolId>,
    /// The symbols each `ensure` body or closure declares
    /// (`ResolvedProgram::body_locals`).
    pub body_locals: HashMap<NodeId, std::ops::Range<u32>>,
    /// `ResolvedProgram::pattern_bindings`.
    pub pattern_bindings: HashMap<NodeId, std::ops::Range<u32>>,
    /// `ResolvedProgram::statement_symbols`.
    pub statement_symbols: HashMap<NodeId, SymbolId>,
    /// `ResolvedProgram::decl_symbols`.
    pub decl_symbols: HashMap<NodeId, SymbolId>,
    /// Type table with all type definitions.
    pub types: TypeTable,
    /// Computed type for each expression node.
    pub node_types: HashMap<NodeId, Type>,
    /// Resolved type arguments for each generic call site, each named by the
    /// type parameter it binds. Key is the Call/MethodCall expression's NodeId.
    pub call_type_args: HashMap<NodeId, Vec<TypeBinding>>,
    /// CALL6: the function each call resolves to, keyed by the Call/MethodCall
    /// expression's NodeId. The single source of truth for dispatch — lowering
    /// and the hidden-param pass read this instead of mangling type names.
    pub call_targets: HashMap<NodeId, Callee>,
    /// A method call on a type parameter or an `any` box: the interface
    /// whose declaration the call names. No body is known there
    /// (`Callee::Method::body` is `None`), so this is what a tool asking
    /// "which method does this call" goes by.
    pub interface_calls: HashMap<NodeId, TypeId>,
    /// A stdlib module's function named as a value rather than called
    /// (`exists` after `import fs.exists`, or `fs.exists`): the name's node →
    /// the function. Its type arguments, when it has any, are in
    /// `call_type_args` under the same node.
    pub module_function_values: HashMap<NodeId, ModuleFunctionValue>,
    /// OR1: operator calls the pair resolved to a conformance, keyed by the
    /// MethodCall's NodeId.
    ///
    /// `a * b` is a machine instruction on some pairs and a call on others, and
    /// on a primitive receiver the right operand is what decides — so the
    /// backends read the answer here rather than each deciding again from the
    /// receiver alone.
    pub operator_targets: HashMap<NodeId, super::operators::OperatorTarget>,
    /// type.simd/MM1: calls to a `@lanewise` function (`min(a, b)`) whose
    /// arguments are vectors. The call's type argument is the lane type, and
    /// the backends call that instance once per lane.
    pub lanewise_calls: std::collections::HashSet<NodeId>,
    /// type.primitives/L9: number literals a type builds itself from, keyed by
    /// the literal's node. `let half: Fixed = 0.5` is `Fixed.from_literal(0.5)`,
    /// computed while compiling; the backends read the folded value.
    pub literal_conversions: HashMap<NodeId, LiteralConversion>,
    /// GT7: calls through a bound that names a generic interface.
    pub conformance_calls: HashMap<NodeId, ConformanceCall>,
    /// TR5: implicit interface coercion sites, by the value's node.
    pub interface_coercions: HashMap<NodeId, BoxedAs>,
    /// TR5: `value as any I`, by the cast's node.
    pub interface_casts: HashMap<NodeId, BoxedAs>,
    /// ER32 at a `try`: its error is a concrete type and the function's is
    /// `any I`, so the error is boxed on the way out. Keyed by the `try`'s
    /// node.
    pub erased_try_errors: HashMap<NodeId, ErasedError>,
    /// ER18: what a `try { … } catch e =>` handler binds, the error the block
    /// propagates. Keyed by the `catch` node.
    pub catch_block_errors: HashMap<NodeId, Type>,
    /// An `if`/`match` arm that gains a `T?` layer because another arm is a
    /// `T?` (`CoercionSite::Branch`): the arm's node → the whole expression's
    /// type. Lowering wraps the arm's value there.
    pub arm_widenings: HashMap<NodeId, Type>,
    /// CB1/CB2: a function value handed where C wants a function pointer. MIR
    /// passes its code address instead of a closure (struct.c-interop).
    pub c_fn_pointers: std::collections::HashSet<NodeId>,
    /// mem.heap/HP5: a `Heap<T>` value that went where a `T` goes. MIR reads
    /// the payload out of the box at exactly these nodes.
    pub heap_payload_reads: std::collections::HashSet<NodeId>,
    /// mem.heap/HP5: a plain `T` value that went where a `Heap<T>` goes. MIR
    /// allocates the box at exactly these nodes, whatever the site.
    pub heap_slot_boxes: std::collections::HashSet<NodeId>,
    /// The `comptime if` statements this check emptied, to run their
    /// conditions (`CallConditions::blank_rest`). Empty on a real check.
    pub blanked_comptime_ifs: std::collections::HashSet<NodeId>,
    /// CB3: each extern whose callback takes a closure through its context
    /// pointer, by name: which parameters, and the callback's C signature
    /// for the trampoline MIR builds.
    pub c_contexts: HashMap<String, CContext>,
    /// struct.c-interop/PP4: each call of a C function-like macro, keyed by the
    /// call node: the body, and the C types its arguments and result have at
    /// that call. Lowering folds a constant one and routes the rest to a C
    /// function for those types.
    pub c_macro_calls: HashMap<NodeId, rask_c_parse::cexpr::MacroCall>,
    /// What each C macro's body does, by the extern's `Decl` id, for effect
    /// inference. One whose body doesn't parse can't be called and isn't here.
    pub c_macro_bodies: HashMap<NodeId, rask_ast::decl::CMacroBody>,
    /// The symbol a function or const links under, by `Decl` id, where it
    /// isn't its name: a dependency's (`ResolvedProgram::link_symbols`), and
    /// a program function whose name a method or C function already links
    /// under (`Vec_len#fn`).
    pub link_symbols: HashMap<NodeId, String>,
    /// GC1/GC18: the copies of functions checked per call, and the functions
    /// they replace. `typecheck` swaps them into the program.
    pub gradual: super::gradual::GradualCopies,
    /// GC17: the functions with untyped parameters that no call reached.
    /// Checked as written and kept in the program, so every check that reads
    /// the program sees them, but never lowered: what depends on an untyped
    /// parameter has no type until a call gives it one.
    pub waiting_for_a_call: std::collections::HashSet<NodeId>,
    /// See `rask_resolve::ResolvedProgram::comptime_params`.
    pub comptime_params: std::collections::HashSet<SymbolId>,
    /// See `ResolvedProgram::entry`.
    pub entry: Option<NodeId>,
    /// XC5: `extend` blocks whose methods need the declaring package in their
    /// symbol, because another package declares the same method on the same
    /// type. Impl decl id → package name. Empty in every program without a
    /// collision, which is nearly all of them.
    ///
    /// Without it both blocks' `label` mangle to one `Doc_label` and whichever
    /// the pass read last wins, so `liba`'s own call ran `libb`'s body.
    pub conformance_disambiguation: HashMap<NodeId, String>,
    /// OR4: the interface each `implements` block conforms to, by its own
    /// name. Impl decl id → `Mul` for `Meters implements ops.Mul<f64>`.
    /// An operator conformance's methods are filed under the applied argument,
    /// and whether the block is one depends on which interface it names, not
    /// on how the header spelled it.
    pub conformance_interfaces: HashMap<NodeId, String>,
    /// ER31a: `try` sites whose error is wrapped in a variant of the enclosing
    /// function's error enum. NodeId of the `try` expression → the variant.
    pub error_wraps: HashMap<NodeId, ErrorWrap>,
    /// What each pattern resolved to, by the pattern's id: which variant a
    /// `Name(…)` names, whether a bare name binds or names a variant.
    pub pattern_targets: HashMap<NodeId, rask_types::PatternTarget>,
    /// ER14a: `??` sites whose right side is still wrapped. There the present
    /// path hands back the left operand unchanged — unwrapping it would throw
    /// away the layer the chain is still carrying.
    pub fallback_keeps_shape: std::collections::HashSet<NodeId>,
    /// The terminals the stdlib and the program mark `@keeps_items` or
    /// `@picks_item`, by receiver type name and method (type.sequence/SEQ47).
    pub item_terminals: HashMap<(String, String), crate::lent_items::Terminal>,
    /// ER9: the value of each `return` that goes to the error side of the
    /// function's `T or E`. The checker picked the side by type when it
    /// accepted the return; the backends wrap by this instead of comparing
    /// types again — a `type Code = i64` error is an `i64` to both of them.
    pub err_returns: std::collections::HashSet<NodeId>,
    /// conc.sync/SH9: `take` calls on a `Shared` whose payload is a type
    /// parameter, by call node → the parameter. Sound only where the
    /// parameter is a value consumed exactly once, which each instance
    /// answers for itself.
    pub generic_shared_takes: HashMap<NodeId, String>,
    /// CM1: closure literals that outlive the frame that built them, so their
    /// captures travel with them instead of being pointed at. Lowering and the
    /// interpreter both read it, so they agree (`closures::find`, like the
    /// other closure facts below).
    pub escaping_closures: std::collections::HashSet<NodeId>,
    /// What each closure literal captures, by name, with the body's first
    /// read of each (by symbol, so a shadowing inner binding isn't it); the
    /// interpreter's carrying closure holds these.
    pub closure_captures: HashMap<NodeId, Vec<(String, NodeId)>>,
    /// Reads that hand a binding to a new owner (`moving_reads::find`).
    /// The interpreter empties those slots so a moved channel end closes
    /// when its new owner is done with it (#2037); lowering takes the value
    /// out of a slot it reaches by address. A `match` arm that binds the
    /// whole scrutinee variable is here by its pattern's id: the value
    /// leaves when that arm is entered, not when the scrutinee is read.
    pub moving_reads: std::collections::HashSet<NodeId>,
    /// The `match` expressions that take a variable or field they match on:
    /// an arm hands the whole value or a payload binding (or part of one) to
    /// a new owner, so after the match it's gone or maybe gone (type.enums,
    /// `[takes]`). A match on a fresh value isn't listed: nothing names it
    /// afterwards.
    pub taking_matches: std::collections::HashSet<NodeId>,
    /// The captures each carrying closure takes, each with its first read
    /// in the closure's body.
    pub moved_captures: HashMap<NodeId, Vec<(String, NodeId)>>,
    /// Assignments whose new value is built out of the old one, so the slot's
    /// old value isn't released before the write (`field_reuses::find`).
    pub field_reuses: std::collections::HashSet<NodeId>,
    /// `for` loops over links whose body can't delete anything, by source
    /// expression: lowering walks those without recording the list with its
    /// rack (mem.racks/RK16). Worked out by `quiet_loops::find`.
    pub quiet_loops: std::collections::HashSet<NodeId>,
    /// Consuming expression → the `ensure` statements it cancels
    /// (`ensure_cancels::find`, ctrl.ensure/C1).
    pub ensure_cancels: std::collections::HashMap<NodeId, Vec<NodeId>>,
    /// `ensure` statement → the binding its cleanup consumes
    /// (ctrl.ensure/C6).
    pub ensure_subjects: std::collections::HashMap<NodeId, String>,
    /// Closure literals that capture a link or a `Local` box, so they may not
    /// reach another task (mem.ownership/T2, conc.sync/SH7). A task block that
    /// names one of these by itself is rejected at compile time; one that
    /// captures such a closure value is refused when the task starts, from a
    /// flag the closure carries (#1356).
    pub task_bound_closures: std::collections::HashSet<NodeId>,
    /// Closure literals in a generic body — task blocks' own included — that
    /// capture a name whose type mentions a type parameter, with each such
    /// capture's name and type. Whether one is task-bound depends on the
    /// instantiation, and both backends decide it from the substituted types
    /// through `TypeTable::generic_closure_task_bound`.
    pub generic_closure_captures: HashMap<NodeId, Vec<(String, Type)>>,
    /// For each closure that outlives its frame, the captures that are lent
    /// parameters of that frame (mem.closures/CM3): held, not owned.
    pub lent_captures: HashMap<NodeId, Vec<String>>,
    /// ER16a: `try` node → the postfix-chain step it attaches to, when that
    /// isn't the operand itself. `try read_file(p).len()` maps the `try` to the
    /// `read_file(p)` call, so lowering branches there and hands `.len()` the
    /// payload. A `try` absent from this map wraps its whole operand.
    pub try_chain_placement: HashMap<NodeId, NodeId>,
    /// ER22: the type `else as e` binds, keyed by the `if … is` node. On a
    /// flat `T? or E` that's a re-shaped value (`E?`, `T or E`, `T?`), not a
    /// payload the scrutinee already holds, so a backend has to build it.
    pub else_binding_types: HashMap<NodeId, Type>,
    /// Unsafe operations recorded during type checking (span + category).
    pub unsafe_ops: Vec<(rask_ast::Span, super::UnsafeCategory)>,
    /// Types for binding names and parameters, keyed by (span.start, span.end, file_id).
    /// Used by the LSP for hover on identifiers that aren't expression nodes.
    pub span_types: HashMap<(usize, usize, u16), Type>,
    /// GC9: methods whose `self` is mutable, keyed by the method's span.
    ///
    /// `mutate self` and `take self` say so in the signature, but a private
    /// method may omit the mode and have it inferred from the body — so the
    /// signature alone doesn't answer the question. This is where the answer
    /// the checker already worked out gets recorded, so MIR lowering can read it
    /// rather than re-deriving GC9 with a second walker that could drift.
    ///
    /// Keyed by `FnDecl::id`, which an instantiation's copy keeps.
    pub mutate_self_fns: std::collections::HashSet<NodeId>,
    /// GC9's other inferred mode: a private method with a plain `self` whose
    /// body gives the receiver away (`return self.items`) is `take self`.
    /// Lowering reads it to own and drop the receiver in the callee (#2737).
    /// Keyed like `mutate_self_fns`, and disjoint from it.
    pub take_self_fns: std::collections::HashSet<NodeId>,
    /// The `with` blocks that hold a lock across their body: a binding is
    /// `read()`, `write()` or `staged()` on a `Shared` whose strategy locks
    /// (anything but `Local`). A call in the body that can pause keeps the
    /// lock held while it waits (tool.annotate, `⟨pauses⟩`). Keyed by the
    /// `WithAs` expression's id.
    pub lock_withs: std::collections::HashSet<NodeId>,
    /// Each checked function's signature, by `FnDecl::id`. A generic one's
    /// types mention its parameters.
    pub fn_sigs: HashMap<NodeId, rask_types::FnSignature>,
    /// Each module const's type, by `Decl` id. Later passes read this, not
    /// the written annotation: after checking a written `ParseError` means
    /// the stdlib's, even where the program declared its own (#2437).
    pub const_types: HashMap<NodeId, Type>,
    /// Each extern's signature, by `Decl` id, for the same reason. A
    /// parameter or return the checker couldn't resolve is `Error`.
    pub extern_sigs: HashMap<NodeId, rask_types::FnSignature>,
    /// Bare names in a pattern that the checker read as a type test rather
    /// than as a variant or a binding — `r is ParseError` — by pattern, with
    /// the name.
    ///
    /// A bare `ParseError` can be any of the three, and only the scrutinee's
    /// type says which. The playground interpreter renames the first kind
    /// and leaves `AppError`'s `ParseError` variant alone (#2344).
    pub type_test_patterns: HashMap<NodeId, String>,
    /// Bare `Pair(a, b)` patterns that matched a struct, by pattern. Some
    /// enum also has a `Pair` variant, so the desugarer left the pattern as
    /// written; `attach_derived` makes each one the struct pattern
    /// `Pair(a: a, b: b)`.
    pub struct_shorthand_patterns: std::collections::HashSet<NodeId>,
    /// Calls whose labels or defaults moved their arguments: call → where each
    /// parameter's argument comes from. The checker placed them where it knew
    /// the callee; `attach_derived` writes them into the call.
    pub arg_places: HashMap<NodeId, Vec<PlacedArg>>,
    /// What each call's parameters do with their arguments, by call node:
    /// the declared callee's modes, read where the checker resolved it.
    pub call_modes: HashMap<NodeId, CallModes>,
    /// Placed calls whose arguments are bound first, by call.
    pub arg_hoists: HashMap<NodeId, ArgHoist>,
    /// Function declaration → inferred return type, for functions that don't declare one
    /// (`func f() { return 41 }`). An absent annotation is not the same as
    /// returning nothing, and the declaration string is the only thing lowering
    /// can otherwise see — so without this the signature came out `void` while
    /// the body returned a value.
    pub inferred_fn_ret: HashMap<NodeId, Type>,
    /// Function declaration → the types inferred for its untyped parameters
    /// (`func greet(name) { … }`), in declaration order and paired with the
    /// parameter name. The declaration string is empty for those, and empty
    /// reads as `void` everywhere downstream — which is how an inferred
    /// `string` parameter reached MIR as a void and printed as an address
    /// (#905). Written back into the declarations after checking.
    pub inferred_fn_params: HashMap<NodeId, Vec<(String, Type)>>,
    /// Declarations the checker wrote and checked (`checker/derive.rs`).
    /// `attach_derived` moves them into the program.
    pub derived_decls: Vec<rask_ast::decl::Decl>,
    /// The ids of those declarations once they're in the program: nobody
    /// wrote them, so tools listing the source leave them out.
    pub derived_ids: std::collections::HashSet<NodeId>,
    /// Template copies (`rask-template`): each copy's function, by id, with
    /// the template's function id and the instance's type arguments. Set by
    /// the driver once the last round is checked.
    pub template_copies: HashMap<NodeId, (NodeId, Vec<TypeBinding>)>,
    /// Method calls on a wrapper (`==`, `.clone()`) that go through the
    /// function written for its type: call node → (callee node, function
    /// name). Applied by `attach_derived`.
    pub wrapper_calls: HashMap<NodeId, (NodeId, String)>,
    /// `.clone()` on a wrapper a copy duplicates: the call is its receiver.
    /// Applied by `attach_derived`.
    pub copied_clones: std::collections::HashSet<NodeId>,
    /// The receivers of those clones. With the call gone, each is read in
    /// its place, and the read is a copy, not a view of the receiver's
    /// storage: `p.big.clone()` on a `(i64, i64, i64)` (#1843).
    pub copied_reads: std::collections::HashSet<NodeId>,
    /// A collection filling a `Sequence<E>` slot: value node → the node of
    /// the `as_sequence()` call `attach_derived` wraps it in (SEQ48).
    pub sequence_coercions: HashMap<NodeId, NodeId>,
    /// An index whose container is in a box (`hb[i]` on a `Heap<[T; N]>`)
    /// → the derefs its object gets, innermost first: `hb[i]` is
    /// `(*hb)[i]` (mem.heap/HP5), so every pass after the check sees the
    /// explicit form. Applied by `rewrite_checked_nodes`.
    pub heap_index_derefs: HashMap<NodeId, Vec<NodeId>>,
    /// Receivers read through the field their type reads as (`reads_as.rs`).
    pub reads_as: super::ReadsAs,
    /// Methods filed under a name of their own because another `extend` block
    /// with a different header declares the same one, and the calls that
    /// reach them.
    pub filed_methods: FiledMethods,
    /// The `eq`/`hash` written for each wrapper type, for a map keyed by one.
    pub wrapper_fns: Vec<super::derive::WrapperFns>,
    /// The methods the checker wrote for generic types, as `Type_method`
    /// (`Slot_clone`). Reached only through a call pinned to the type, so
    /// mono never widens a call it couldn't pin onto one (#1434).
    pub derived_generic_methods: std::collections::HashSet<String>,
}

/// Bare `Pair(a, b)` patterns the checker matched against a struct become
/// that struct's pattern. Spans are the ones `check_pattern` was handed.
fn struct_shorthands(
    decls: &mut [rask_ast::decl::Decl],
    found: &std::collections::HashSet<NodeId>,
) {
    use rask_ast::expr::{Pattern, PatternKind};

    struct Shorthands<'a>(&'a std::collections::HashSet<NodeId>);

    impl rask_ast::rewrite::Rewrite for Shorthands<'_> {
        fn pattern(&mut self, p: &mut Pattern) {
            if !self.0.contains(&p.id) {
                return;
            }
            let PatternKind::Constructor { name, fields, as_type, name_span } = &p.kind else { return };
            let name_span = *name_span;
            let fields = fields
                .iter()
                .filter_map(|f| match (&f.kind, f.as_field_rename()) {
                    (PatternKind::Ident(n), _) => Some((n.clone(), f.span, f.clone())),
                    (_, Some((field, field_span, b, b_span))) => Some((
                        field.to_string(),
                        field_span,
                        Pattern::new(f.id, PatternKind::Ident(b.to_string()), b_span),
                    )),
                    _ => None,
                })
                .collect();
            let name = as_type.clone().unwrap_or_else(|| name.clone());
            p.kind = PatternKind::Struct { name, fields, rest: false, name_span };
        }
    }

    rask_ast::rewrite::rewrite_decls(decls, &mut Shorthands(found));
}


/// Writes `heap_index_derefs` in: `hb[i]` becomes `(*hb)[i]`.
struct HeapIndexDerefs<'a>(&'a HashMap<NodeId, Vec<NodeId>>);

impl rask_ast::rewrite::Rewrite for HeapIndexDerefs<'_> {
    fn expr(&mut self, e: &mut rask_ast::expr::Expr) {
        use rask_ast::expr::{Expr, ExprKind, UnaryOp};
        let Some(derefs) = self.0.get(&e.id) else { return };
        let ExprKind::Index { object, .. } = &mut e.kind else { return };
        // The walk can reach a node twice; the outermost deref marks it done.
        if derefs.last() == Some(&object.id) {
            return;
        }
        for &id in derefs {
            let span = object.span;
            let inner = std::mem::replace(object.as_mut(), Expr { id, kind: ExprKind::Bool(false), span });
            **object = Expr { id, kind: ExprKind::Unary { op: UnaryOp::Deref, operand: Box::new(inner) }, span };
        }
    }
}
