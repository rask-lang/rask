// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The symbol a call runs, worked out once. Monomorphization asks it to know
//! what to generate, and MIR asks it to know what to call; neither builds a
//! name of its own.

use std::collections::HashMap;

use rask_ast::ty::TypeExpr;
use rask_ast::NodeId;
use rask_types::{Type, TypeBinding};

use crate::reachability::mangle_name;

/// The generic type a method is declared on.
#[derive(Debug, Clone)]
pub(crate) struct MethodOwner {
    /// Type parameter names in declaration order, bounds stripped. A tuple
    /// argument contributes each of its members, so `Sequence<(K, V)>` says
    /// `["K", "V"]` — the two names a call binds — rather than one name that
    /// happens to be spelled `(K, V)`.
    pub(crate) params: Vec<String>,
    /// The target as written, so the receiver's type can be rebuilt by
    /// substituting into it. Reconstructing it as `base<args…>` is only right
    /// when the parameters sit directly under the angle brackets:
    /// `extend Sequence<(K, V)>` came back as `Sequence<i32>`, dropping `V`,
    /// and the receiver then had a scalar element type where a pair was due.
    pub(crate) template: TypeExpr,
    /// What the owner promises about its parameters: an `extend` block's
    /// `where` clause, or the type's own parameter list for a method declared
    /// inside it. The checker reads a method body with these in scope.
    pub(crate) bounds: Vec<rask_ast::decl::TypeParam>,
    /// Which of `params` the owning type declares `comptime`: numbers, not
    /// types. A stand-in binds each to a length of its own (`STAND_IN_LEN`).
    pub(crate) comptime_params: Vec<String>,
}

/// Every function's symbol, by its declaration.
#[derive(Debug, Clone, Default)]
pub struct Symbols {
    /// Each declaration compiled from Rask → the symbol it's emitted under,
    /// before any instance's type arguments. A native has no entry: the
    /// compiled stdlib leaves its declaration out.
    pub(crate) by_decl: HashMap<NodeId, String>,
    /// A method of a generic type, by symbol → the type it's declared on.
    pub(crate) owners: HashMap<String, MethodOwner>,
    /// The declarations with a body to make a copy of per instance. A stdlib
    /// function generic in its signature but backed by one C entry point
    /// isn't one: mangling a call to it names a symbol nothing emits.
    pub(crate) instantiable: std::collections::HashSet<NodeId>,
    /// Every instance monomorphization made, by the symbol it is emitted
    /// under → its id. Filled once reachability is done.
    pub(crate) instances: HashMap<String, crate::FuncId>,
}

/// A call that runs a body in Rask, a method's or a free function's.
#[derive(Debug, Clone)]
pub struct ResolvedCall {
    /// The body's symbol before type arguments: what is generated.
    pub qualified: String,
    /// The receiver's type arguments, then the method's own.
    pub type_args: Vec<TypeBinding>,
    /// What the call names: `qualified` with `type_args` mangled in.
    pub symbol: String,
    /// The instance the call runs. `None` while reachability is still
    /// finding instances.
    pub func: Option<crate::FuncId>,
}

/// How an error's `message()` is reached (`Symbols::error_messages`).
#[derive(Debug, Clone)]
pub enum MessageCall {
    /// A body of its own, called by symbol.
    Direct(ResolvedCall),
    /// An `any I` error: whatever is in the box, through its vtable.
    Vtable { interface: String },
}

impl Symbols {
    /// The symbol a declaration is emitted under. `None` for a native.
    pub fn of_decl(&self, decl: NodeId) -> Option<&str> {
        self.by_decl.get(&decl).map(String::as_str)
    }

    /// What a method call runs: `callee` is the checker's target at the
    /// instance being lowered, `own_args` the type arguments the call passes
    /// the method itself. `None` for a call with no body in Rask behind it: a
    /// native, a primitive's operation, a builtin.
    ///
    /// A method on a generic type gets one body per receiver instantiation, so
    /// `One<Big>.get()` and `One<i64>.get()` don't share a `self` layout (#814).
    pub fn method_call(
        &self,
        callee: &rask_check::Callee,
        own_args: Vec<TypeBinding>,
        types: &rask_check::TypeTable,
    ) -> Option<ResolvedCall> {
        let rask_check::Callee::Method { recv, body: Some(decl), .. } = callee else { return None };
        let qualified = self.by_decl.get(decl)?.clone();
        let own_args: Vec<TypeBinding> = match self.owners.get(&qualified) {
            Some(owner) => own_args.into_iter().filter(|b| !owner.params.contains(&b.param)).collect(),
            None => own_args,
        };
        let type_args: Vec<TypeBinding> =
            self.receiver_bindings(recv, &qualified, types).into_iter().chain(own_args).collect();
        let symbol = if type_args.is_empty() {
            qualified.clone()
        } else {
            mangle_name(&qualified, &type_args, Some(types))
        };
        let func = self.instances.get(&symbol).copied();
        Some(ResolvedCall { qualified, type_args, symbol, func })
    }

    /// What a call to a free function runs: `callee` is the checker's target,
    /// `type_args` the arguments the call passes it. `None` for a function
    /// with nothing compiled from Rask behind it.
    pub fn free_call(
        &self,
        callee: &rask_check::Callee,
        type_args: Vec<TypeBinding>,
        typed: &rask_check::TypedProgram,
    ) -> Option<ResolvedCall> {
        let rask_check::Callee::Free(sym) = callee else { return None };
        let decl = match &typed.symbols.get(*sym)?.kind {
            rask_resolve::SymbolKind::Function { decl, .. } => decl,
            rask_resolve::SymbolKind::BuiltinFunction { decl: Some(decl), .. } => decl,
            _ => return None,
        };
        self.decl_call(*decl, type_args, typed)
    }

    /// The body `decl` declares, at `type_args` when it's copied per instance.
    fn decl_call(
        &self,
        decl: NodeId,
        type_args: Vec<TypeBinding>,
        typed: &rask_check::TypedProgram,
    ) -> Option<ResolvedCall> {
        let decl = &decl;
        let qualified = self.by_decl.get(decl)?.clone();
        let type_args = if self.instantiable.contains(decl) { type_args } else { Vec::new() };
        let symbol = if type_args.is_empty() {
            qualified.clone()
        } else {
            mangle_name(&qualified, &type_args, Some(&typed.types))
        };
        let func = self.instances.get(&symbol).copied();
        Some(ResolvedCall { qualified, type_args, symbol, func })
    }

    /// A function named as a value (`http.serve(addr, handle)`, `let f =
    /// make<i32>`, `fs.exists`): the symbol of the function the name resolved to, of the
    /// copy for the type arguments the checker recorded at the name. `None`
    /// when the name is a variable, or the function has no body in Rask.
    pub fn function_value(
        &self,
        name_node: NodeId,
        type_args: Vec<TypeBinding>,
        typed: &rask_check::TypedProgram,
    ) -> Option<ResolvedCall> {
        if let Some(f) = typed.module_function_values.get(&name_node) {
            return self.decl_call(f.decl, type_args, typed);
        }
        let sym = *typed.resolutions.get(&name_node)?;
        self.free_call(&rask_check::Callee::Free(sym), type_args, typed)
    }

    /// How to get the message of each error a `T or E` can carry, in the
    /// order of the union's members when `E` is one (the member index a
    /// value carries picks the arm). `None` when any of them has no body in
    /// Rask, or `E` is an optional's `none`: a switch missing an arm would
    /// call a function nothing emits.
    pub fn error_messages(&self, result: &Type, types: &rask_check::TypeTable) -> Option<Vec<MessageCall>> {
        let Type::Result { err, .. } = result else { return None };
        let members: Vec<&Type> = match &**err {
            Type::None => return None,
            Type::Union(members) => members.iter().collect(),
            other => vec![other],
        };
        members
            .into_iter()
            .map(|member| match member {
                Type::InterfaceObject { interface_name, .. } => {
                    Some(MessageCall::Vtable { interface: interface_name.clone() })
                }
                _ => self.member_method(member, "message", None, types).map(MessageCall::Direct),
            })
            .collect()
    }

    /// What `e.method()` on a union runs: each member's own body, in member
    /// order (the index a value carries picks the arm). `None` when `callee`
    /// isn't a union's method, or any member has no body in Rask.
    pub fn union_method_calls(
        &self,
        callee: &rask_check::Callee,
        types: &rask_check::TypeTable,
    ) -> Option<Vec<ResolvedCall>> {
        let rask_check::Callee::Method { recv: Type::Union(members), method, package, .. } = callee else {
            return None;
        };
        members.iter().map(|member| self.member_method(member, method, package.as_deref(), types)).collect()
    }

    fn member_method(
        &self,
        member: &Type,
        method: &str,
        package: Option<&str>,
        types: &rask_check::TypeTable,
    ) -> Option<ResolvedCall> {
        let callee = rask_check::Callee::Method {
            recv: member.clone(),
            method: method.to_string(),
            package: package.map(str::to_string),
            body: types.method_body(member, method, package),
        };
        self.method_call(&callee, Vec::new(), types)
    }

    /// What `json.encode(v)` runs for a `JsonValue`: the value's own
    /// `to_string` (`to_string_pretty` for `encode_pretty`), the encoder in
    /// stdlib/json.rk.
    pub fn json_value_encoder(&self, pretty: bool, types: &rask_check::TypeTable) -> Option<ResolvedCall> {
        let json_value = rask_types::Type::Named(types.lang(rask_types::LangItem::JsonValue)?);
        let method = if pretty { "to_string_pretty" } else { "to_string" };
        let callee = rask_check::Callee::Method {
            body: types.method_body(&json_value, method, None),
            recv: json_value,
            method: method.to_string(),
            package: None,
        };
        self.method_call(&callee, Vec::new(), types)
    }

    /// What `json.decode<JsonValue>` runs: the module's own `parse`, the
    /// untyped parser in stdlib/json.rk. `decode` is the checker's target for
    /// the call; its receiver is the `json` module the call reached.
    pub fn json_parser(&self, decode: &rask_check::Callee, types: &rask_check::TypeTable) -> Option<ResolvedCall> {
        let rask_check::Callee::Method { recv, .. } = decode else { return None };
        self.member_method(recv, "parse", None, types)
    }

    /// What a `for` over a `Range<T>` held in a value runs: the range's own
    /// `as_sequence` (SEQ48). `None` when `range` isn't a `Range<T>`.
    ///
    /// A range written in the loop (`0..n`, `(0..n).rev()`) is lowered to a
    /// counter loop and never needs this. One bound to a name first had no
    /// lowering at all: native treated the struct as a `Vec` (#2167).
    pub fn range_sequence(&self, range: &Type, types: &rask_check::TypeTable) -> Option<ResolvedCall> {
        let Type::Generic { base, .. } = range else { return None };
        if types.lang(rask_types::LangItem::Range)? != *base {
            return None;
        }
        self.member_method(range, "as_sequence", None, types)
    }

    /// The runtime entry point a native method or module function is called
    /// by: `{type or module}_{name}`, the spelling the C dispatch table files
    /// it under. Only for a call with no body in Rask behind it.
    pub fn native(&self, callee: &rask_check::Callee, types: &rask_check::TypeTable) -> Option<String> {
        let rask_check::Callee::Method { recv, method, .. } = callee else { return None };
        Some(format!("{}_{}", rask_check::receiver_name(recv, types)?, method))
    }

    /// The receiver's own type parameters, bound to what this receiver fixes
    /// them to.
    ///
    /// A method declared in `extend One<A>` takes `A` from the extend header,
    /// not from its own signature, so the checker's per-call record, which is
    /// the *method's* own arguments, is empty for it. The header's parameters
    /// bind against the receiver as written, so a parameter nested in a tuple
    /// binds to the matching member instead of the whole argument (#1046).
    ///
    /// Empty unless every part of the receiver is settled and nameable, and
    /// every parameter the header declares comes out bound. A type parameter
    /// still standing for itself would mangle to `One_get$A`, which is an
    /// instance of nothing.
    pub(crate) fn receiver_bindings(
        &self,
        recv: &Type,
        qualified: &str,
        types: &rask_check::TypeTable,
    ) -> Vec<TypeBinding> {
        let Some(owner) = self.owners.get(qualified) else { return Vec::new() };
        let Type::Generic { args, .. } = recv else { return Vec::new() };

        // Every argument has to be nameable: a nested instantiation has to say
        // which inner type, since `get` on `Wrap<Wrap<i32>>` hands back a
        // `Wrap<i32>` and on `Wrap<i32>` an `i32` (#871).
        let mut actuals = Vec::with_capacity(args.len());
        for arg in args {
            let rask_types::GenericArg::Type(t) = arg else { return Vec::new() };
            if crate::Monomorphizer::nameable_type(t.as_ref(), types).is_none() {
                return Vec::new();
            }
            actuals.push(rask_types::GenericArg::Type(t.clone()));
        }

        let templates = owner.template.args();
        let Some(mut bound) = rask_check::bind_header_patterns(types, &templates, &owner.params, &actuals) else {
            return Vec::new();
        };
        // In the header's order, so the mangled name is stable.
        let bindings: Vec<TypeBinding> =
            owner.params.iter().filter_map(|p| bound.remove(p).map(|ty| TypeBinding::new(p.clone(), ty))).collect();
        if bindings.len() != owner.params.len() {
            return Vec::new();
        }
        bindings
    }
}
