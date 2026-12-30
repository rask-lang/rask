// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Interface checking for Rask.
//!
//! Implements structural interface satisfaction: a type satisfies an interface if it has
//! all required methods with matching signatures.

use rask_types::{GenericArg, Type, TypeId};
use crate::checker::TypeTable;
use rask_types::{TypeDef, MethodSig, SelfParam};
use rask_ast::ty::ParamMode;
use rask_ast::Span;
use rask_ast::ty::TypeExpr;
use std::collections::HashMap;
use thiserror::Error;

// ============================================================================
// Interface Bound
// ============================================================================

/// An interface bound like `T: Comparable` or `K: Hashable + Clone`.
#[derive(Debug, Clone)]
pub struct InterfaceBound {
    /// The type parameter name (e.g., "T").
    pub type_param: String,
    /// The interfaces it must satisfy.
    pub interfaces: Vec<TypeExpr>,
}

impl InterfaceBound {
    pub fn new(type_param: impl Into<String>, interfaces: Vec<TypeExpr>) -> Self {
        Self {
            type_param: type_param.into(),
            interfaces,
        }
    }

    pub fn single(type_param: impl Into<String>, interface: TypeExpr) -> Self {
        Self {
            type_param: type_param.into(),
            interfaces: vec![interface],
        }
    }
}

// ============================================================================
// Interface Errors
// ============================================================================

/// Errors during interface checking.
#[derive(Debug, Error)]
pub enum InterfaceError {
    #[error("Type {ty} does not satisfy interface {interface_name}")]
    NotSatisfied { ty: String, interface_name: String, span: Span },

    #[error("Missing method '{method}' required by interface {interface_name}")]
    MissingMethod {
        ty: String,
        interface_name: String,
        method: String,
        /// The signature the interface asks for, so the message can show the line
        /// to write rather than only the name that's absent.
        signature: String,
        span: Span,
    },

    #[error("Method '{method}' signature mismatch: expected {expected}, found {found}")]
    SignatureMismatch {
        ty: String,
        interface_name: String,
        method: String,
        expected: String,
        found: String,
        span: Span,
    },

    #[error("Unknown interface: {0}")]
    UnknownInterface(String),
}

// ============================================================================
// Interface Checker
// ============================================================================

/// A builtin collection, in either spelling, with its type arguments.
///
/// The one answer to which contract interfaces each collection has. The bound
/// check, `check_satisfies` and the `<` rejection all read it (#1491, #1495).
pub(crate) struct Collection {
    pub kind: CollectionKind,
    pub parts: Vec<Type>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollectionKind {
    /// `Vec<T>` or `[T; N]`.
    Sequence,
    Map,
    Set,
}

impl CollectionKind {
    /// What a diagnostic calls one.
    pub(crate) fn noun(self) -> &'static str {
        match self {
            CollectionKind::Sequence => "a sequence",
            CollectionKind::Map => "a map",
            CollectionKind::Set => "a set",
        }
    }
}

impl Collection {
    pub(crate) fn of(types: &TypeTable, ty: &Type) -> Option<Collection> {
        let (name, args) = match ty {
            Type::Array { elem, .. } => {
                return Some(Collection { kind: CollectionKind::Sequence, parts: vec![(**elem).clone()] });
            }
            Type::Generic { base, args } => (types.type_name(*base), args),
            Type::UnresolvedGeneric { name, args } => (name.clone(), args),
            _ => return None,
        };
        let kind = match name.as_str() {
            "Vec" => CollectionKind::Sequence,
            "Map" => CollectionKind::Map,
            "Set" => CollectionKind::Set,
            _ => return None,
        };
        let parts: Vec<Type> = args
            .iter()
            .filter_map(|a| match a {
                GenericArg::Type(t) => Some((**t).clone()),
            })
            .collect();
        let arity = if kind == CollectionKind::Map { 2 } else { 1 };
        if parts.len() != arity {
            return None;
        }
        Some(Collection { kind, parts })
    }

    /// `Some(true)`: the collection has `interface` when all its parts do.
    /// `Some(false)`: never. `None`: not a contract interface.
    ///
    /// type.generics: `Vec` is Equal, Hashable and Cloneable through `T`
    /// (EQ4, HA3b, CL1) and has no order (CO1). `Map` and `Set` are Equal and
    /// Cloneable through their parts (EQ4a, CL1) and neither hash nor order.
    pub(crate) fn contract(&self, interface: &str) -> Option<bool> {
        match interface {
            "Equal" | "Cloneable" => Some(true),
            "Hashable" => Some(self.kind == CollectionKind::Sequence),
            "Comparable" => Some(false),
            _ => None,
        }
    }
}

/// What a walk of the types a decode or a write reaches does with each one.
enum Walk<R> {
    /// This is the one: stop.
    Found(R),
    /// Leave it alone, fields and all.
    Skip,
    /// Nothing wrong with it; look at what it holds.
    Descend,
}

/// E12b: a type that reads itself through its own `decode` but has no say in
/// how it is written.
#[derive(Debug, Clone)]
pub struct UnpairedDecode {
    pub id: TypeId,
    pub ty: String,
    /// What its `decode` takes, as a message reads it.
    pub wire: String,
}

/// Checks structural interface satisfaction.
pub struct InterfaceChecker<'a> {
    /// The type table containing all type definitions.
    types: &'a TypeTable,
    /// Collected errors.
    errors: Vec<InterfaceError>,
    /// Answering `ClaimInput` rather than `Decode`: a type that builds itself
    /// (`claims.Generate`) counts wherever it sits.
    claim_input: bool,
    /// Answering `Decode` (or `ClaimInput`, which builds what a decode would):
    /// a type that writes its own `decode` counts wherever it sits, whatever
    /// its fields are (std.encoding/E12b).
    decoding: bool,
    /// Answering `Encode`: the same for a type with its own `encode`.
    encoding: bool,
    /// The newtypes being checked against an interface, with its name.
    /// `type Tree = Vec<Tree> implements Cloneable` is Cloneable when
    /// `Vec<Tree>` is, which asks `Tree` again; asked a second time, it
    /// counts, the same as a recursive struct's derive (#3119). Ends at
    /// `INSTANTIATION_LIMIT` for one that grows instead.
    newtypes_asked: Vec<(Type, String)>,
}

impl<'a> InterfaceChecker<'a> {
    pub fn new(types: &'a TypeTable) -> Self {
        Self { types, errors: Vec::new(), claim_input: false, decoding: false, encoding: false, newtypes_asked: Vec::new() }
    }

    /// A checker that answers the `Decode` questions, for the diagnostics that
    /// hunt for the field a decode trips on.
    pub fn for_decode(types: &'a TypeTable) -> Self {
        Self { decoding: true, ..Self::new(types) }
    }

    /// The same for `Encode`.
    pub fn for_encode(types: &'a TypeTable) -> Self {
        Self { encoding: true, ..Self::new(types) }
    }

    /// The type reads or writes itself through its own `decode` or `encode`,
    /// whichever is being asked, so its fields have no say.
    fn writes_itself(&self, id: TypeId) -> bool {
        (self.decoding && self.types.custom_decode(id).is_some())
            || (self.encoding && self.types.custom_encode(id).is_some())
    }

    fn generates(&self, id: TypeId) -> bool {
        self.types.builds_claim_inputs(id)
    }

    /// Every method a declared interface requires: its own, then its
    /// declared parents' (TD3), the first declaration of a name winning.
    ///
    /// Walked by `TypeId`, each parent named as the interface's own side reads
    /// it. Keyed by name, a program's `interface Writer` replaced the stdlib's
    /// and every stdlib `Buffer implements Writer` was checked against the
    /// program's methods (#1329). `seen` stops a cycle.
    fn declared_interface_methods(&self, id: TypeId, seen: &mut Vec<TypeId>) -> Vec<MethodSig> {
        if seen.contains(&id) {
            return Vec::new();
        }
        seen.push(id);
        let Some(TypeDef::Interface { super_interfaces, methods, type_params, .. }) = self.types.get(id) else {
            return Vec::new();
        };
        let mut all = methods.clone();
        for parent in super_interfaces {
            let Some(pid) = self.types.parent_interface(id, parent) else {
                continue;
            };
            // `Fancy<G>: Render<G>`: the parent's methods say `F`, which this
            // interface calls `G`. Unbound, a `Fancy<Text>` conformance was
            // asked for `render(self, F)` and no method could match (#1759).
            let bindings = self.parent_bindings(pid, parent, type_params);
            for m in self.declared_interface_methods(pid, seen) {
                let m = substitute_signature(&m, &bindings);
                if !all.iter().any(|existing| existing.name == m.name) {
                    all.push(m);
                }
            }
        }
        all
    }

    /// What the parent interface `pid`'s parameters are, as `written` in a
    /// child's header, in the child's own terms: a child parameter stays a
    /// parameter.
    fn parent_bindings(
        &self,
        pid: TypeId,
        written: &TypeExpr,
        child_params: &[rask_types::InterfaceTypeParam],
    ) -> HashMap<String, Type> {
        let Some(TypeDef::Interface { type_params, .. }) = self.types.get(pid) else {
            return HashMap::new();
        };
        let args = written.args();
        type_params
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let arg = args.get(i).or(p.default.as_ref())?;
                let ty = match arg.name() {
                    Some(n) if arg.args().is_empty() && child_params.iter().any(|c| c.name == n) => {
                        Type::UnresolvedNamed(n)
                    }
                    _ => crate::checker::resolve_type_expr(arg, self.types).ok()?,
                };
                Some((p.name.clone(), ty))
            })
            .collect()
    }

    /// G1: is this a nominal user-declared interface (registered, not `duck`)?
    /// Builtin/auto-derived interfaces (Equal, Comparable, …) are handled by
    /// eligibility and keep structural matching; only user-declared interfaces
    /// require an explicit `T implements Interface` conformance.
    fn is_nominal_user_interface(&self, interface: &TypeExpr) -> bool {
        // A `@by_shape` stdlib interface is had by having its methods.
        // `Displayable` means "has `to_string`" — std.fmt/D5 says an error type
        // gets it from `message()` alone — and `Error`, `Debug` and `Hashable`
        // are the same kind of rule. Gating them like a program's own
        // interface made every inherent `to_string` in the stdlib stop
        // counting: `StringView` declares one and was reported as not
        // implementing `Displayable` (#990).
        matches!(
            self.types.interface_decl(interface).and_then(|id| self.types.get(id)),
            Some(TypeDef::Interface { is_duck: false, by_shape: false, .. })
        )
    }

    /// G1: when `ty` fails `interface` only because it never declares the
    /// conformance, whether it has every required method anyway. `None` when
    /// the declaration isn't what's missing (a builtin interface, or one the
    /// type does declare). "Missing methods" is wrong for a type that has
    /// them, and the fix there is one empty block.
    pub fn undeclared_conformance(&self, ty: &Type, interface: &TypeExpr) -> Option<bool> {
        if !self.is_nominal_user_interface(interface) {
            return None;
        }
        let id = self.user_type_id(ty)?;
        if self.types.declares_conformance_at(ty, id, interface) {
            return None;
        }
        let required = self.interface_methods(interface).ok()?;
        let have = self.get_type_methods(ty);
        Some(required.iter().all(|r| {
            self.types.interface_has_default(interface, &r.name)
                || have.iter().any(|m| m.name == r.name && self.signatures_match(r, m))
        }))
    }

    /// The registered TypeId of a struct/enum type, for conformance lookup.
    fn user_type_id(&self, ty: &Type) -> Option<rask_types::TypeId> {
        let id = match ty {
            Type::Named(id) => *id,
            Type::Generic { base, .. } => *base,
            Type::UnresolvedNamed(name) => self.types.get_type_id(name)?,
            Type::UnresolvedGeneric { name, .. } => self.types.get_type_id(name)?,
            _ => return None,
        };
        matches!(self.types.get(id), Some(TypeDef::Struct { .. } | TypeDef::Enum { .. }))
            .then_some(id)
    }

    /// The registered TypeId behind a type name, whatever kind it is.
    ///
    /// `user_type_id` narrows to structs and enums, which is what conformance
    /// lookup wants. A nominal newtype has to be reachable too — its `implements`
    /// clause is a conformance declaration of a different shape.
    pub fn named_type_id(&self, ty: &Type) -> Option<rask_types::TypeId> {
        match ty {
            Type::Named(id) => Some(*id),
            Type::Generic { base, .. } => Some(*base),
            Type::UnresolvedNamed(name) => self.types.get_type_id(name),
            Type::UnresolvedGeneric { name, .. } => self.types.get_type_id(name),
            _ => None,
        }
    }

    /// Does a bound or header name an interface at all: a declared one, or one
    /// the compiler answers by name in `check_satisfies` (`Copy`, `Encode`,
    /// the numeric sets, the builtin method lists)?
    pub fn names_an_interface(&self, interface: &TypeExpr) -> bool {
        if self.types.interface_decl(interface).is_some() {
            return true;
        }
        let name = self.types.interface_name(interface);
        matches!(name.as_str(), "Copy" | "Encode" | "Decode" | "ClaimInput")
            || numeric_interface_members(&name).is_some()
    }

    /// Check if a type satisfies an interface bound.
    pub fn check_satisfies(
        &mut self,
        ty: &Type,
        interface: &TypeExpr,
        span: Span,
    ) -> Result<(), InterfaceError> {
        // Encode/Decode are structural markers (std.encoding E12–E17): a type
        // satisfies them by shape, not by a declared `extend`. A base type, a
        // container of encodable elements, or a struct/enum whose fields all
        // encode qualifies. These aren't registered as interfaces, so short-circuit
        // before the method-based logic (which would fail with UnknownInterface).
        let interface_name = self.types.shown_interface(interface);
        let base = self.types.interface_name(interface);
        let base_interface = base.as_str();

        // NT1–NT3: every primitive of the right kind satisfies `Numeric`,
        // `Integer` and `Float` — that's what the rules say those names mean,
        // and the widths and constants they promise (`MIN`, `MAX`, `BITS`,
        // `EPSILON`) aren't things the method-based check below can see.
        //
        // A non-primitive falls through rather than being rejected here.
        // `Numeric` is a nominal interface in the roster with eight methods, and
        // OP1 says generic operator use goes through it "like any other
        // generic call" — so a type that declares the conformance has to count
        // too. Short-circuiting to a membership test alone would have made
        // `MyDecimal implements Numeric` unusable as a bound.
        //
        // Unregistered, these names failed at every call site: `func
        // narrow<T: Integer>` reported "`_` does not implement `Integer`" —
        // `_` because an unknown interface has no type to blame, and unknown
        // because nothing had ever registered the name (#713).
        // mem.value/VS1: `Copy` names the copy rule itself rather than a set
        // of methods, so `T: Copy` holds exactly where a value of `T` copies.
        if base_interface == "Copy" {
            if self.types.is_copy(ty) {
                return Ok(());
            }
            return Err(InterfaceError::NotSatisfied {
                ty: self.type_name(ty),
                interface_name: interface_name.clone(),
                span,
            });
        }

        // TR2: a box satisfies a bound on its own interface, or on one it
        // extends, when every method that bound asks for has a vtable slot:
        // a generic body's calls on it then go through the box. An `any
        // Connection` reaches `read_message<C: Connection>` and an `R: Reader`
        // (#2792). A generic interface's box is left to the check below.
        if let Type::InterfaceObject { decl: Some(boxed), args, .. } = ty {
            if args.is_empty() {
                if let Some(bound) = self.types.interface_decl(interface) {
                    if interface_has_no_type_args(interface)
                        && extends_interface(self.types, *boxed, bound, &mut Vec::new())
                        && every_method_has_slot(self.types, bound, &mut Vec::new())
                    {
                        return Ok(());
                    }
                }
            }
        }

        if let Some(members) = numeric_interface_members(base_interface) {
            if members(ty) {
                return Ok(());
            }
        }

        // What a claim can be handed (type.claims/IN1, IN2): what a decode
        // builds, where any part may instead build itself through
        // `claims.Generate`. Only the compiler writes this bound.
        if base_interface == "ClaimInput" {
            self.claim_input = true;
            self.decoding = true;
            let ok = self.type_is_encodable(ty, &mut Vec::new())
                && self.first_defaultless_excluded_field(ty).is_none();
            self.claim_input = false;
            self.decoding = false;
            if ok {
                return Ok(());
            }
            return Err(InterfaceError::NotSatisfied {
                ty: self.type_name(ty),
                interface_name: interface_name.clone(),
                span,
            });
        }

        if matches!(base_interface, "Encode" | "Decode") {
            // E16: the owner's opt-out comes first. Its fields may all be
            // perfectly serializable — that's usually why the annotation is
            // there, on a credential or a raw handle whose bytes would go
            // somewhere they shouldn't.
            if self.opts_out_of(ty, base_interface) {
                return Err(InterfaceError::NotSatisfied {
                    ty: self.type_name(ty),
                    interface_name: interface_name.clone(),
                    span,
                });
            }
            self.decoding = base_interface == "Decode";
            self.encoding = base_interface == "Encode";
            let structurally_ok = self.type_is_encodable(ty, &mut Vec::new());
            // E13a: decoding has one requirement encoding doesn't. Encoding never
            // needs a value for a field it leaves out; decoding has to build the
            // whole struct, so an excluded field with no default has nothing to
            // come from.
            let decodable = base_interface != "Decode"
                || self.first_defaultless_excluded_field(ty).is_none();
            // E12e: and a type that reads itself through its own `decode` has
            // to write its own `encode`, or the output isn't what it reads.
            // An empty `Encode` block doesn't do: it says the fields are what
            // is written, which is the mismatch.
            let encodable = base_interface != "Encode" || self.encode_skips_decode(ty).is_none();
            self.decoding = false;
            self.encoding = false;
            if structurally_ok && decodable && encodable {
                return Ok(());
            }
            return Err(InterfaceError::NotSatisfied {
                ty: self.type_name(ty),
                interface_name: interface_name.clone(),
                span,
            });
        }

        // TU8/TU9/TU11: a tuple's value semantics are element-wise, the same way
        // a struct's are field-wise (TU10 makes the layouts the same thing). Its
        // elements have no names to hang an `extend` block on, so a tuple can only
        // ever get a conformance this way — and it had none, so `Map<(i64, i64),
        // V>` failed the moment the Map key bound became a real check (#812).
        //
        // A builtin collection is the same argument over its type arguments,
        // limited to the interfaces `Collection::contract` gives it.
        if let Some(c) = Collection::of(self.types, ty) {
            if let Some(through_parts) = c.contract(base_interface) {
                let ok = through_parts
                    && c.parts.iter().all(|e| {
                        self.check_satisfies(e, &TypeExpr::named(base_interface), span).is_ok()
                    });
                if ok {
                    return Ok(());
                }
                return Err(InterfaceError::NotSatisfied {
                    ty: self.type_name(ty),
                    interface_name: interface_name.clone(),
                    span,
                });
            }
        }

        if let Some(shape) = shape_of(self.types, ty) {
            if shape.conformances.contains(&base_interface) {
                if shape.parts.iter().all(|e| {
                    self.check_satisfies(e, &TypeExpr::named(base_interface), span).is_ok()
                }) {
                    return Ok(());
                }
                return Err(InterfaceError::NotSatisfied {
                    ty: self.type_name(ty),
                    interface_name: interface_name.clone(),
                    span,
                });
            }
        }

        // T11: a nominal newtype inherits exactly the interfaces its `implements`
        // clause lists, delegating to the value it wraps. Method resolution
        // already honoured that, so `UserId(1) == UserId(2)` worked — but this
        // check didn't, so `implements_interface(UserId, "Hashable")` said no for a
        // type whose declaration says yes. Nothing asked until the Map key bound
        // became a real conformance check (#812).
        //
        // Not listed falls through rather than being rejected here: `Debug`
        // applies to every type and doesn't come from the clause.
        //
        // Listing it is not enough on its own: a method the newtype doesn't
        // write runs the wrapped type's body, so the wrapped type has to have
        // it too. `type Fh = Handle implements Cloneable` over a `@resource`
        // passed `T: Cloneable`, and `dup(fh)` duplicated the handle (#2627).
        if let Some(TypeDef::NominalAlias { with_interfaces, underlying, type_params, methods, .. }) =
            self.named_type_id(ty).and_then(|id| self.types.get(id))
        {
            if let Some(listed) = with_interfaces.iter().find(|t| {
                self.types.interface_name(t) == base_interface
            }) {
                let writes_all = self
                    .interface_methods_written(listed)
                    .iter()
                    .all(|m| methods.iter().any(|own| own.name == m.name));
                let args: &[GenericArg] = match ty {
                    Type::Generic { args, .. } => args,
                    _ => &[],
                };
                if writes_all || args.len() != type_params.len() {
                    return Ok(());
                }
                let subst = TypeTable::generic_field_subst(type_params, args);
                let inner = TypeTable::substitute_generic_field(underlying, &subst);
                // Inside the newtype's own declaration its parameters stand
                // for whatever the bounds allow; each instance is checked.
                if inner.contains(&|t| matches!(t, Type::UnresolvedNamed(n) if type_params.contains(n))) {
                    return Ok(());
                }
                let key = (ty.clone(), base_interface.to_string());
                if self.newtypes_asked.contains(&key) {
                    return Ok(());
                }
                // A newtype that grows at every level (`type Gx<T> =
                // Vec<Gx<Vec<T>>>`) never repeats. Past the instantiation
                // limit the answer is no, the same as `clone_rule` gives:
                // no program can build a copy of it per level.
                if self.newtypes_asked.len() > rask_types::INSTANTIATION_LIMIT || rask_types::past_size_limit(ty) {
                    return Err(InterfaceError::NotSatisfied {
                        ty: self.type_name(ty),
                        interface_name: interface_name.clone(),
                        span,
                    });
                }
                self.newtypes_asked.push(key);
                let wrapped = self.check_satisfies(&inner, listed, span);
                self.newtypes_asked.pop();
                return wrapped.map_err(|_| InterfaceError::NotSatisfied {
                    ty: self.type_name(ty),
                    interface_name: interface_name.clone(),
                    span,
                });
            }
        }

        // G1 nominal gate: a user struct/enum satisfies a user-declared interface
        // only through a declared `T implements Interface` (or auto-derive). A
        // matching shape without the declaration is rejected — the flip.
        if self.is_nominal_user_interface(interface) {
            if let Some(type_id) = self.user_type_id(ty) {
                if !self.types.declares_conformance_at(ty, type_id, interface) {
                    return Err(InterfaceError::NotSatisfied {
                        ty: self.type_name(ty),
                        interface_name: interface_name.clone(),
                        span,
                    });
                }
                // CC1: a conditional conformance holds only for instantiations
                // that satisfy the `where` clause, checked here per instantiation.
                if let Some(cond) = self.types.conformance_condition(type_id, interface).cloned() {
                    if let Some(err) = self.check_conformance_condition(ty, type_id, interface, &cond, span) {
                        return Err(err);
                    }
                }
            }
        }

        // GT2/AT6: the interface's parameters come from the header, and each
        // `Self.X` from what the conformance answers with. Without this the
        // signature still says `Rhs` and `Self.Out`, neither of which any
        // implementation can match — which is what made every conformance to a
        // generic interface fail claiming a missing method (#1164).
        let subst = self.conformance_substitution(ty, interface);
        // A written `Self` is the implementing type, on both sides. Left as a
        // placeholder it matched anything, so `func dup(self) -> Bb` passed
        // for an interface asking `-> Self` on an `Aa`. Only a plain type:
        // a generic one's methods spell `Self` by its parameters. Applied
        // after the conformance's own substitution, so `Self.Out` has already
        // become what the conformance answers.
        let plain_self = matches!(ty, Type::Named(_));
        let self_only: HashMap<String, Type> = if plain_self {
            HashMap::from([("Self".to_string(), ty.clone())])
        } else {
            HashMap::new()
        };
        let required_methods: Vec<MethodSig> = self
            .interface_methods(interface)?
            .into_iter()
            .map(|m| substitute_signature(&substitute_signature(&m, &subst), &self_only))
            .collect();

        // Get the type's available methods
        let type_methods: Vec<MethodSig> = self
            .get_type_methods(ty)
            .iter()
            .map(|m| substitute_signature(m, &self_only))
            .collect();

        // Check each required method exists with matching signature
        for required in &required_methods {
            // GT3/AT8: a type may carry two conformances of one generic interface
            // (`Mul<f64>` and `Mul<Meters>`), and then two methods answer to
            // one name. Match the one this conformance asks for; falling back
            // to the first by name checked `Mul<Meters>` against the `f64`
            // method and reported a mismatch on a block that was correct.
            // OR4: an operator conformance files its method under the applied
            // argument (`mul$f64`), so compare on the name the interface asked for.
            let by_name: Vec<&MethodSig> = type_methods
                .iter()
                .filter(|m| rask_stdlib::operators::method_display(&m.name) == required.name)
                .collect();
            // A primitive can carry a conformance of its own beside the ones the
            // compiler gives it: `i64 implements Mul<Duration>` files a `mul`
            // under `i64`. Falling back to that one for a `Mul<i64>` bound
            // reported a mismatch against a method the bound never asked for,
            // so `squared(7)` failed once an unsuffixed literal defaulted to
            // `i64` (#1935). The compiler's own conformance answers first.
            // TR11: an interface's `clone(self) -> any I` is filled by the
            // type's own `clone(self) -> Self`; the box's slot boxes the copy.
            if self.fills_box_clone(required, &by_name, ty) {
                continue;
            }
            let exact = by_name.iter().find(|m| self.signatures_match(required, m)).copied();
            let found = match exact {
                Some(m) => Some(m),
                None if self.has_builtin_method(ty, &required.name) => None,
                None => by_name.first().copied(),
            };
            if let Some(found) = found {
                // Check signature matches
                if !self.signatures_match(required, found) {
                    return Err(InterfaceError::SignatureMismatch {
                        ty: self.type_name(ty),
                        interface_name: interface_name.clone(),
                        method: required.name.clone(),
                        expected: self.format_signature(required),
                        found: self.format_signature(found),
                        span,
                    });
                }
            } else {
                // The type has the method, in a block whose header this
                // instance doesn't fit: it doesn't conform, rather than
                // missing a method its declaration plainly has.
                if self.declared_for_other_instances(ty, &required.name) {
                    return Err(InterfaceError::NotSatisfied {
                        ty: self.type_name(ty),
                        interface_name: interface_name.clone(),
                        span,
                    });
                }
                // Check for primitive/builtin methods
                if !self.has_builtin_method(ty, &required.name) {
                    return Err(InterfaceError::MissingMethod {
                        ty: self.type_name(ty),
                        interface_name: interface_name.clone(),
                        method: required.name.clone(),
                        signature: self.format_signature(required),
                        span,
                    });
                }
            }
        }

        Ok(())
    }

    /// std.encoding E12–E17: does `ty` encode structurally? Base types, optionals,
    /// tuples/arrays, the `Vec`/`Map`/`Set` containers, and structs/enums whose
    /// public fields (variant payloads) all encode. `visited` breaks cycles in
    /// recursive types — a self-referential field is treated coinductively.
    /// E16: does this type's declaration refuse `Encode`/`Decode` outright?
    ///
    /// Only the named type itself. A `Vec<Secret>` is already not encodable
    /// because `Secret` isn't, and reporting the container would name the
    /// wrong declaration.
    pub fn opts_out_of(&self, ty: &Type, base_interface: &str) -> bool {
        let (Type::Named(id) | Type::Generic { base: id, .. }) = ty else {
            return false;
        };
        let (no_encode, no_decode) = match self.types.get(*id) {
            Some(TypeDef::Struct { no_encode, no_decode, .. })
            | Some(TypeDef::Enum { no_encode, no_decode, .. }) => (*no_encode, *no_decode),
            _ => return false,
        };
        match base_interface {
            "Encode" => no_encode,
            "Decode" => no_decode,
            _ => false,
        }
    }

    fn type_is_encodable(&self, ty: &Type, visited: &mut Vec<TypeId>) -> bool {
        use rask_types::GenericArg;
        match ty {
            // E14: base types
            Type::Bool
            | Type::String
            | Type::Unit
            | Type::I8
            | Type::I16
            | Type::I32
            | Type::I64
            | Type::Isize
            | Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::Usize
            | Type::F32
            | Type::F64 => true,
            // A claim can be handed these; JSON has no form for them (E14
            // lists what it has), and a JSON encoder that met one wrote its
            // bits as a number or refused at run time.
            Type::Char | Type::I128 | Type::U128 => self.claim_input,
            // E15: `T?` (Result with an absent err) encodes when its payload does
            Type::Result { ok, err } if matches!(**err, Type::None) => {
                self.type_is_encodable(ok, visited)
            }
            // `T or E`, when both sides are. A claim builds one (type.claims);
            // JSON has no form for it yet, and a decode that reaches one says so.
            Type::Result { ok, err } => {
                self.claim_input
                    && self.type_is_encodable(ok, visited)
                    && self.type_is_encodable(err, visited)
            }
            Type::Array { elem, .. } => self.type_is_encodable(elem, visited),
            Type::Tuple(elems) => self.claim_input && elems.iter().all(|e| self.type_is_encodable(e, visited)),
            Type::Named(id) => self.named_is_encodable(*id, &[], visited),
            Type::UnresolvedNamed(name) => match self.types.get_type_id(name) {
                Some(id) => self.named_is_encodable(id, &[], visited),
                None => false,
            },
            Type::Generic { base, args } => {
                let targs: Vec<Type> = args
                    .iter()
                    .filter_map(|a| match a {
                        GenericArg::Type(t) => Some((**t).clone()),
                    })
                    .collect();
                let name = self.types.get(*base).map(TypeDef::name);
                self.container_or_named_encodable(name.as_deref(), Some(*base), &targs, visited)
            }
            Type::UnresolvedGeneric { name, args } => {
                let targs: Vec<Type> = args
                    .iter()
                    .filter_map(|a| match a {
                        GenericArg::Type(t) => Some((**t).clone()),
                    })
                    .collect();
                let id = self.types.get_type_id(name);
                self.container_or_named_encodable(Some(name), id, &targs, visited)
            }
            _ => false,
        }
    }

    /// The first field that keeps a type from being Encode/Decode, as
    /// `("home.zip", "Socket")`. Only for the diagnostic — "this struct isn't
    /// serializable" without saying which field leaves you reading the
    /// declaration line by line (the shape std.encoding's E12 error shows).
    ///
    /// Returns None for a type that qualifies, or one that fails for a reason
    /// other than a field (a bare pointer asked about directly, say).
    pub fn first_unencodable_field(&self, ty: &Type) -> Option<(String, String)> {
        let id = match ty {
            Type::Named(id) => Some(*id),
            Type::UnresolvedNamed(name) => self.types.get_type_id(name),
            Type::Generic { base, .. } => Some(*base),
            Type::UnresolvedGeneric { name, .. } => self.types.get_type_id(name),
            _ => None,
        }?;
        let targs = match ty {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => Self::type_args(args),
            _ => Vec::new(),
        };
        self.unencodable_field_of(id, &targs, &mut Vec::new())
    }

    /// E13a: the first field the wire form leaves out that has no default to
    /// fill it from on decode. Reported by name, since the fix is on that field.
    pub fn first_defaultless_excluded_field(&self, ty: &Type) -> Option<String> {
        let id = match ty {
            Type::Named(id) => Some(*id),
            Type::UnresolvedNamed(name) => self.types.get_type_id(name),
            Type::Generic { base, .. } => Some(*base),
            Type::UnresolvedGeneric { name, .. } => self.types.get_type_id(name),
            _ => None,
        }?;
        self.defaultless_excluded_field_of(id, &mut Vec::new())
    }

    /// E12e: the first type a write of `ty` would emit as its fields although
    /// it reads itself through its own `decode` and has no `encode` of its own
    /// (an empty `Encode` block writes the fields, so it doesn't count).
    /// Reaches through containers, fields and payloads.
    pub fn encode_skips_decode(&self, ty: &Type) -> Option<UnpairedDecode> {
        self.find_wire_type(ty, &mut Vec::new(), &|id| {
            if self.writes_itself(id) {
                return Walk::Skip;
            }
            let Some(custom) = self.types.custom_decode(id) else { return Walk::Descend };
            Walk::Found(UnpairedDecode {
                id,
                ty: self.types.get(id).map(|d| d.name().to_string()).unwrap_or_default(),
                wire: self.display_ty(&custom.wire),
            })
        })
    }

    /// Walk the types a decode or a write of `ty` reaches (containers, fields,
    /// payloads, aliases) and answer the first one `pick` finds. A field the
    /// wire form leaves out is never visited.
    fn find_wire_type<R>(
        &self,
        ty: &Type,
        visited: &mut Vec<TypeId>,
        pick: &dyn Fn(TypeId) -> Walk<R>,
    ) -> Option<R> {
        match ty {
            Type::Result { ok, err } if matches!(**err, Type::None) => self.find_wire_type(ok, visited, pick),
            Type::Result { ok, err } => self
                .find_wire_type(ok, visited, pick)
                .or_else(|| self.find_wire_type(err, visited, pick)),
            Type::Array { elem, .. } => self.find_wire_type(elem, visited, pick),
            Type::Tuple(elems) => elems.iter().find_map(|e| self.find_wire_type(e, visited, pick)),
            Type::Named(id) => self.find_wire_type_of(*id, &[], visited, pick),
            Type::UnresolvedNamed(name) => {
                self.find_wire_type_of(self.types.get_type_id(name)?, &[], visited, pick)
            }
            Type::Generic { base, args } => {
                let targs = Self::type_args(args);
                self.find_wire_type_generic(self.types.get(*base).map(TypeDef::name).as_deref(), Some(*base), &targs, visited, pick)
            }
            Type::UnresolvedGeneric { name, args } => {
                let targs = Self::type_args(args);
                self.find_wire_type_generic(Some(name), self.types.get_type_id(name), &targs, visited, pick)
            }
            _ => None,
        }
    }

    fn type_args(args: &[GenericArg]) -> Vec<Type> {
        args.iter()
            .filter_map(|a| match a {
                GenericArg::Type(t) => Some((**t).clone()),
            })
            .collect()
    }

    fn find_wire_type_generic<R>(
        &self,
        name: Option<&str>,
        id: Option<TypeId>,
        targs: &[Type],
        visited: &mut Vec<TypeId>,
        pick: &dyn Fn(TypeId) -> Walk<R>,
    ) -> Option<R> {
        if matches!(name, Some("Vec" | "Map" | "Set")) {
            return targs.iter().find_map(|t| self.find_wire_type(t, visited, pick));
        }
        self.find_wire_type_of(id?, targs, visited, pick)
    }

    fn find_wire_type_of<R>(
        &self,
        id: TypeId,
        targs: &[Type],
        visited: &mut Vec<TypeId>,
        pick: &dyn Fn(TypeId) -> Walk<R>,
    ) -> Option<R> {
        if visited.contains(&id) {
            return None;
        }
        visited.push(id);
        let found = match pick(id) {
            Walk::Found(r) => Some(r),
            Walk::Skip => None,
            Walk::Descend => match self.types.get(id) {
                Some(TypeDef::Struct { fields, type_params, field_decls, .. }) => {
                    let subst = Self::build_subst(type_params, targs);
                    fields.iter().enumerate().find_map(|(i, (_, fty))| {
                        if !Self::on_the_wire(field_decls, i) {
                            return None;
                        }
                        self.find_wire_type(&Self::apply_subst(fty, &subst), visited, pick)
                    })
                }
                Some(TypeDef::Enum { variants, type_params, .. }) => {
                    let subst = Self::build_subst(type_params, targs);
                    variants.iter().find_map(|(_, payloads)| {
                        payloads
                            .iter()
                            .find_map(|p| self.find_wire_type(&Self::apply_subst(p, &subst), visited, pick))
                    })
                }
                Some(TypeDef::NominalAlias { underlying, type_params, .. }) => {
                    let subst = Self::build_subst(type_params, targs);
                    self.find_wire_type(&Self::apply_subst(underlying, &subst), visited, pick)
                }
                _ => None,
            },
        };
        visited.pop();
        found
    }

    fn defaultless_excluded_field_of(
        &self,
        id: TypeId,
        visited: &mut Vec<TypeId>,
    ) -> Option<String> {
        if visited.contains(&id) || (self.claim_input && self.generates(id)) || self.writes_itself(id) {
            return None;
        }
        visited.push(id);
        let Some(TypeDef::Struct { fields, undecodable_fields, .. }) = self.types.get(id) else {
            return None;
        };
        if let Some(name) = undecodable_fields.first() {
            return Some(name.clone());
        }
        // A nested struct's own excluded fields block the outer type too — the
        // decode builds it the same way.
        fields.iter().find_map(|(fname, fty)| {
            let nested = match fty {
                Type::Named(nid) => Some(*nid),
                Type::UnresolvedNamed(n) => self.types.get_type_id(n),
                _ => None,
            }?;
            self.defaultless_excluded_field_of(nested, &mut visited.clone())
                .map(|inner| format!("{}.{}", fname, inner))
        })
    }

    /// `targs` are the arguments the type was written with, so a field of type
    /// `T` is judged as the `Port` it stands for and not as a bare `T`.
    fn unencodable_field_of(
        &self,
        id: TypeId,
        targs: &[Type],
        visited: &mut Vec<TypeId>,
    ) -> Option<(String, String)> {
        if visited.contains(&id) || self.writes_itself(id) {
            return None;
        }
        visited.push(id);
        let found = match self.types.get(id) {
            Some(TypeDef::Struct { fields, type_params, field_decls, .. }) => {
                let subst = Self::build_subst(type_params, targs);
                fields.iter().enumerate().find_map(|(i, (fname, declared))| {
                    if !Self::on_the_wire(field_decls, i) {
                        return None;
                    }
                    let fty = &Self::apply_subst(declared, &subst);
                    if self.type_is_encodable(fty, &mut visited.clone()) {
                        return None;
                    }
                    // Point at the innermost field, so a nested struct reports
                    // `home.zip` rather than just `home`.
                    match self.nested_field(fty) {
                        Some((inner, inner_args)) => match self.unencodable_field_of(inner, &inner_args, visited) {
                            Some((path, ty_name)) => Some((format!("{}.{}", fname, path), ty_name)),
                            None => Some((fname.clone(), self.display_ty(fty))),
                        },
                        None => Some((fname.clone(), self.display_ty(fty))),
                    }
                })
            }
            _ => None,
        };
        visited.pop();
        found
    }

    /// How a field's type reads in a message — `*u8`, not `RawPtr(U8)`.
    fn display_ty(&self, ty: &Type) -> String {
        self.types.display_type(ty)
    }

    fn nested_field(&self, ty: &Type) -> Option<(TypeId, Vec<Type>)> {
        match ty {
            Type::Named(id) => Some((*id, Vec::new())),
            Type::UnresolvedNamed(name) => Some((self.types.get_type_id(name)?, Vec::new())),
            // A container's own fields aren't the culprit; its elements are,
            // and the field is the right place to point.
            Type::Generic { base, args }
                if !matches!(self.types.get(*base).map(TypeDef::name), Some("Vec" | "Map" | "Set")) =>
            {
                Some((*base, Self::type_args(args)))
            }
            Type::UnresolvedGeneric { name, args } if !matches!(name.as_str(), "Vec" | "Map" | "Set") => {
                Some((self.types.get_type_id(name)?, Self::type_args(args)))
            }
            _ => None,
        }
    }

    /// A container spelling (`Vec`/`Map`/`Set`) encodes when its element types do;
    /// any other generic is a user struct/enum instantiation, checked field-wise.
    fn container_or_named_encodable(
        &self,
        name: Option<&str>,
        id: Option<TypeId>,
        targs: &[Type],
        visited: &mut Vec<TypeId>,
    ) -> bool {
        // E15: a JSON object's keys are strings, so that's the Map JSON has.
        // A claim's map takes any key it compares by bytes, and a claim can
        // be handed a Set; JSON has no form for either.
        let json_key = |t: &Type| matches!(t, Type::String) || matches!(t, Type::UnresolvedNamed(n) if n == "string");
        match name {
            Some("Vec") => return targs.iter().all(|t| self.type_is_encodable(t, visited)),
            Some("Map") => {
                return (self.claim_input || targs.first().is_some_and(json_key))
                    && targs.iter().all(|t| self.type_is_encodable(t, visited));
            }
            Some("Set") => {
                return self.claim_input && targs.iter().all(|t| self.type_is_encodable(t, visited));
            }
            _ => {}
        }
        match id {
            Some(id) => self.named_is_encodable(id, targs, visited),
            None => false,
        }
    }

    /// Encodability of a named struct/enum, with `targs` bound to its type params.
    fn named_is_encodable(&self, id: TypeId, targs: &[Type], visited: &mut Vec<TypeId>) -> bool {
        if visited.contains(&id) {
            return true; // recursive type — assume ok, the non-cyclic fields decide
        }
        if (self.claim_input && self.generates(id)) || self.writes_itself(id) {
            return true;
        }
        visited.push(id);
        let result = match self.types.get(id) {
            Some(TypeDef::Struct { fields, type_params, field_decls, .. }) => {
                let subst = Self::build_subst(type_params, targs);
                // E12: only fields on the wire participate. A `private` or
                // `@no_serialize` one holds whatever it likes without blocking
                // the type (E13, E19).
                fields.iter().enumerate().all(|(i, (_, fty))| {
                    !Self::on_the_wire(field_decls, i)
                        || self.type_is_encodable(&Self::apply_subst(fty, &subst), visited)
                })
            }
            Some(TypeDef::Enum { variants, type_params, .. }) => {
                let subst = Self::build_subst(type_params, targs);
                variants.iter().all(|(_, payloads)| {
                    payloads
                        .iter()
                        .all(|pty| self.type_is_encodable(&Self::apply_subst(pty, &subst), visited))
                })
            }
            Some(TypeDef::NominalAlias { underlying, type_params, .. }) => {
                let subst = Self::build_subst(type_params, targs);
                self.type_is_encodable(&Self::apply_subst(underlying, &subst), visited)
            }
            _ => false,
        };
        visited.pop();
        result
    }

    /// Whether field `i` is part of the wire form. A struct the compiler
    /// made keeps no per-field declarations, and every field of it is.
    fn on_the_wire(field_decls: &[rask_types::MemberDecl], i: usize) -> bool {
        field_decls.get(i).is_none_or(|d| d.serialized)
    }

    fn build_subst(type_params: &[String], targs: &[Type]) -> HashMap<String, Type> {
        type_params
            .iter()
            .cloned()
            .zip(targs.iter().cloned())
            .collect()
    }

    /// Replace bare type-parameter references in `ty` with their bound arguments.
    /// Only substitutes at the positions that matter for encodability (the field's
    /// own type and container element args); anything else passes through.
    fn apply_subst(ty: &Type, subst: &HashMap<String, Type>) -> Type {
        use rask_types::GenericArg;
        match ty {
            Type::UnresolvedNamed(name) => subst.get(name).cloned().unwrap_or_else(|| ty.clone()),
            Type::Generic { base, args } => Type::Generic {
                base: *base,
                args: args
                    .iter()
                    .map(|a| match a {
                        GenericArg::Type(t) => GenericArg::Type(Box::new(Self::apply_subst(t, subst))),
                    })
                    .collect(),
            },
            Type::UnresolvedGeneric { name, args } => Type::UnresolvedGeneric {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|a| match a {
                        GenericArg::Type(t) => GenericArg::Type(Box::new(Self::apply_subst(t, subst))),
                    })
                    .collect(),
            },
            Type::Heap(inner) => Type::Heap(Box::new(Self::apply_subst(inner, subst))),
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(Self::apply_subst(ok, subst)),
                err: Box::new(Self::apply_subst(err, subst)),
            },
            Type::Array { elem, len } => Type::Array {
                elem: Box::new(Self::apply_subst(elem, subst)),
                len: len.map(|t| Self::apply_subst(t, subst)),
            },
            Type::SimdVector { elem, lanes: len } => Type::SimdVector {
                elem: Box::new(Self::apply_subst(elem, subst)),
                lanes: len.map(|t| Self::apply_subst(t, subst)),
            },
            Type::Tuple(elems) => {
                Type::Tuple(elems.iter().map(|e| Self::apply_subst(e, subst)).collect())
            }
            other => other.clone(),
        }
    }

    /// CC1: verify a conditional conformance's `where` clause against the
    /// concrete generic arguments. The clause names the header's parameters,
    /// so `Pair<Vec<T>> implements Marker where T: Show` checks the `T` inside
    /// the `Vec`, not the whole argument (#2575). Returns the first failure, or
    /// None if the condition holds (or the args aren't concrete yet — deferred).
    fn check_conformance_condition(
        &mut self,
        ty: &Type,
        type_id: rask_types::TypeId,
        interface: &TypeExpr,
        cond: &[(String, Vec<TypeExpr>)],
        span: Span,
    ) -> Option<InterfaceError> {
        use rask_types::GenericArg;
        if !matches!(
            self.types.get(type_id),
            Some(TypeDef::Struct { .. } | TypeDef::Enum { .. } | TypeDef::NominalAlias { .. })
        ) {
            return None;
        }
        // Not instantiated with concrete type args: defer (checked at the
        // outermost concrete use). Same when any argument is still abstract (a
        // type var or bare param): the condition is verified once it's concrete.
        let Type::Generic { args, .. } = ty else { return None };
        if args.iter().any(|GenericArg::Type(t)| is_abstract_arg(t)) {
            return None;
        }
        let names = self.types.conformance_names_at(ty, type_id, interface);
        for (param, bounds) in cond {
            if let Some(arg_ty) = names.get(param.as_str()).cloned() {
                for bound in bounds {
                    if let Err(e) = self.check_satisfies(&arg_ty, bound, span) {
                        return Some(e);
                    }
                }
            }
        }
        None
    }

    /// Check if a type satisfies all bounds.
    pub fn check_bounds(
        &mut self,
        concrete_type: &Type,
        bounds: &[InterfaceBound],
        span: Span,
    ) -> Vec<InterfaceError> {
        let mut errors = Vec::new();

        for bound in bounds {
            for interface_name in &bound.interfaces {
                if let Err(e) = self.check_satisfies(concrete_type, interface_name, span) {
                    errors.push(e);
                }
            }
        }

        errors
    }

    /// Get methods required by an interface (public accessor for interface object resolution).
    pub fn get_interface_methods_public(&self, interface_name: &str) -> Vec<MethodSig> {
        self.get_interface_methods(interface_name).unwrap_or_default()
    }

    /// The methods a type parameter's bound gives it in a generic body: the
    /// interface's own, and for `Copy` `Cloneable`'s, since every type that
    /// copies clones too (G1a).
    pub fn methods_bound_gives(&self, bound: &TypeExpr) -> Vec<MethodSig> {
        if bound.bare_name() == Some("Copy") {
            return self.stdlib_interface_methods("Cloneable");
        }
        self.interface_methods_written(bound)
    }

    /// Every method the interface a written reference names declares, its
    /// parents' included; empty for an unknown one.
    pub fn interface_methods_written(&self, interface: &TypeExpr) -> Vec<MethodSig> {
        self.interface_methods(interface).unwrap_or_default()
    }

    /// `io.Writer` is the module's interface, whatever the program declares
    /// (`TypeTable::interface_decl`).
    fn interface_methods(&self, interface: &TypeExpr) -> Result<Vec<MethodSig>, InterfaceError> {
        match self.types.interface_decl(interface) {
            Some(id) => Ok(self.declared_interface_methods(id, &mut Vec::new())),
            None => Err(InterfaceError::UnknownInterface(interface.name().unwrap_or_default())),
        }
    }

    /// Every method the stdlib's interface `name` requires, its parents'
    /// included, whatever the program declares under that name.
    pub fn stdlib_interface_methods(&self, name: &str) -> Vec<MethodSig> {
        self.types
            .stdlib_interface(name)
            .map(|id| self.declared_interface_methods(id, &mut Vec::new()))
            .unwrap_or_default()
    }

    /// The methods an `any` of this interface offers, read off its
    /// declaration (by name when `decl` is `None`).
    pub fn interface_object_methods(&self, interface_name: &str, decl: Option<TypeId>) -> Vec<MethodSig> {
        match decl {
            Some(id) => self.declared_interface_methods(id, &mut Vec::new()),
            None => self.get_interface_methods_public(interface_name),
        }
    }

    /// GT2/AT6: what an interface's written signatures mean for one conformance.
    ///
    /// Maps `Rhs` to the argument the header gave it (or the declared default),
    /// and `Self.Out` to what the conformance's `type Out = ...` named (or the
    /// interface's default for it). Both are lookups: nothing is solved for.
    pub fn conformance_substitution(
        &self,
        self_ty: &Type,
        interface_ref: &TypeExpr,
    ) -> HashMap<String, Type> {
        let mut map = HashMap::new();
        let Some(TypeDef::Interface { type_params, assoc_types, .. }) =
            self.types.interface_decl(interface_ref).and_then(|id| self.types.get(id))
        else {
            return map;
        };

        let written = interface_ref.args();
        for (i, p) in type_params.iter().enumerate() {
            if let Some(arg) = written.get(i).or(p.default.as_ref()) {
                if arg.is_name("Self") {
                    map.insert(p.name.clone(), self_ty.clone());
                } else if let Ok(t) = crate::checker::resolve_type_expr(arg, self.types) {
                    map.insert(p.name.clone(), t);
                }
            }
        }

        if assoc_types.is_empty() {
            return map;
        }
        // `conformance_target`, not `named_type_id`: a primitive's conformance
        // is filed under its stand-in, and asking by name missed `i64
        // implements Shout { type Out = string }`'s binding entirely.
        let type_id = self.types.conformance_target(self_ty);
        for a in assoc_types {
            let bound = type_id
                .and_then(|id| self.types.assoc_binding(id, interface_ref, &a.name))
                .map(|b| self.types.instantiate_assoc(self_ty, b))
                .or_else(|| match &a.default {
                    Some(d) if d.is_name("Self") => Some(self_ty.clone()),
                    Some(d) => crate::checker::resolve_type_expr(d, self.types).ok(),
                    None => None,
                });
            if let Some(t) = bound {
                map.insert(format!("Self.{}", a.name), t);
            } else {
                // AT2: the conformance never said. Leave the projection as
                // written so the unanswered-associated-type error is the one
                // the author sees, not a pile of signature mismatches.
            }
        }
        map
    }

    /// MN3: what a conformance of `interface_ref` by `self_ty` has to provide, with
    /// the interface's parameters and associated types already filled in.
    pub fn required_signatures(&self, self_ty: &Type, interface_ref: &TypeExpr) -> Vec<MethodSig> {
        let subst = self.conformance_substitution(self_ty, interface_ref);
        self.interface_methods_written(interface_ref)
            .into_iter()
            .map(|m| substitute_signature(&m, &subst))
            .collect()
    }

    /// CD2: every method name the interface declares, its parents' included.
    /// `None` when the interface is unknown, which is its own error.
    pub fn declared_method_names(&self, interface_ref: &TypeExpr) -> Option<Vec<String>> {
        self.interface_methods(interface_ref)
            .ok()
            .map(|ms| ms.into_iter().map(|m| m.name).collect())
    }

    /// Whether `found`, a method a type declares as `name` where `interface`
    /// declares one too, has that declaration's shape, reading the declaration's
    /// `Self` as `owner`. `None` when the interface declares no such method
    /// or isn't known.
    pub fn fits_declared(&self, interface: &str, name: &str, found: &MethodSig, owner: rask_types::TypeId) -> Option<bool> {
        let declared = self.get_interface_methods(interface).ok()?.into_iter().find(|m| m.name == name)?;
        let params = declared.self_param == found.self_param
            && declared.params.len() == found.params.len()
            && declared.params.iter().zip(&found.params).all(|((a, am), (b, bm))| am == bm && self.types_equivalent(a, b));
        let ret = if is_self_placeholder(&declared.ret) {
            self.types.names_type(&found.ret, owner)
        } else {
            self.types_equivalent(&declared.ret, &found.ret)
        };
        Some(params && ret)
    }

    /// MN2: could one implementation serve both of these?
    pub fn signatures_agree(&self, a: &MethodSig, b: &MethodSig) -> bool {
        self.signatures_match(a, b)
    }

    /// Get methods required by an interface, by its name as the code being
    /// checked reads it.
    fn get_interface_methods(&self, interface_name: &str) -> Result<Vec<MethodSig>, InterfaceError> {
        let declared = self
            .types
            .get_type_id(interface_name)
            .filter(|id| matches!(self.types.get(*id), Some(TypeDef::Interface { .. })));
        match declared {
            Some(id) => Ok(self.declared_interface_methods(id, &mut Vec::new())),
            None => Err(InterfaceError::UnknownInterface(interface_name.to_string())),
        }
    }
}

/// Are an instance's arguments known well enough to rule a block header out?
/// An inference variable could still turn out to be the argument the header
/// names, so it fits every header here, the way an unresolved type passes the
/// rest of this check. A type parameter is different: inside `func via<R:
/// Reader>(r: BufferedReader<R>)` nothing says `R` is a connection, so the
/// connection's block doesn't hold there, the same answer a method call gives
/// (E0981). Letting it fit took a reader over a File through a `W: Writer`
/// bound and ran the connection's `write` on it.
fn args_settled(args: &[GenericArg]) -> bool {
    args.iter().all(|a| match a {
        GenericArg::Type(t) => !t.has_unsolved_var(),
    })
}

impl<'a> InterfaceChecker<'a> {
    /// Does `ty`'s generic type declare `method` only in blocks whose header
    /// this instance doesn't fit (`get_type_methods` leaves those out)?
    fn declared_for_other_instances(&self, ty: &Type, method: &str) -> bool {
        let Type::Generic { base, args } = ty else { return false };
        args_settled(args) && self.types.declares_method_in_any_block(*base, method)
    }

    /// Get methods available on a type.
    fn get_type_methods(&self, ty: &Type) -> Vec<MethodSig> {
        let id = match ty {
            Type::Named(id) => Some(*id),
            // A generic instantiation carries the base type's methods.
            Type::Generic { base, .. } => Some(*base),
            // A name that hasn't been resolved to `Named` yet (e.g. a stdlib
            // function's return type, parsed lazily from its stub string)
            // still names a registered struct/enum — look it up by name
            // rather than reporting it methodless.
            Type::UnresolvedNamed(name) => self.types.get_type_id(name),
            Type::UnresolvedGeneric { name, .. } => self.types.get_type_id(name),
            // A primitive's conformance blocks file their methods under its
            // stand-in (OR6): `string implements Slice` is checked against them.
            _ => self.types.conformance_target(ty),
        };
        // On an instance the receiver's parameters are its arguments, so the
        // signatures compare against required ones read off the same instance
        // (AT10): `get(self) -> U` in `Boxed<U> implements Unwrap` is
        // `-> f64` on a `Boxed<f64>`, whatever the header called it.
        //
        // A method on an instance must be one this instance has. Two ways it
        // isn't:
        // - A block whose header names a concrete argument holds only for that
        //   instance: `BufferedReader<TcpConnection> implements Writer` gives a
        //   `BufferedReader<File>` no `write`. A method call already refused it
        //   (E0981), but this list didn't, so a `W: Writer` bound or an `any
        //   Writer` took the reader over a File and ran the connection's
        //   `write` on it, writing to whatever its fields held as a descriptor.
        // - A block with a `where` the instance doesn't meet: `Bx<f64>`'s
        //   derived `hash` needs `f64: Hashable`. Kept, a `T: Hashable` bound
        //   took `Bx<f64>` on the strength of a method no call could reach.
        let on_instance = |methods: &Vec<MethodSig>| -> Vec<MethodSig> {
            let Type::Generic { base, args } = ty else { return methods.clone() };
            let settled = args_settled(args);
            methods
                .iter()
                .filter(|m| !settled || self.types.header_fit(m, *base, args) == crate::checker::Fit::Yes)
                .filter(|m| self.types.meets_block_where(m, *base, args))
                .map(|m| {
                    // The second of two blocks declaring `to_string` files it
                    // under a name of its own; the interface asks for the
                    // written one.
                    let mut m = m.clone();
                    m.name = self.types.written_method_name(*base, &m.name).to_string();
                    let map = self.types.header_names(&m.owner_patterns, &m.header_params, *base, args);
                    substitute_signature(&m, &map)
                })
                .collect()
        };
        match id.and_then(|id| self.types.get(id)) {
            Some(TypeDef::Struct { methods, .. }) => on_instance(methods),
            Some(TypeDef::Enum { methods, .. }) => on_instance(methods),
            Some(TypeDef::Interface { methods, .. }) => methods.clone(),
            // T13: an `extend` block on a nominal type puts its methods on the
            // nominal type, which is where `register_impl_methods` writes them.
            // Left out here, `MyDoc implements Labeled { func label … }` came
            // back methodless and G1 reported every interface method missing on a
            // block that had them all — so the newtype, which is the way out of
            // both XC1 and XC3, couldn't carry a conformance at all.
            Some(TypeDef::NominalAlias { methods, .. }) => on_instance(methods),
            // A primitive's builtin methods are checked separately
            // (`has_builtin_method`); these are the ones a conformance wrote.
            Some(TypeDef::Primitive { methods, .. }) => methods.clone(),
            // Unions have builtin methods checked separately.
            _ => Vec::new(),
        }
    }

    /// Whether a primitive answers `method` through a conformance the
    /// compiler provides for it (`primitive_conformances`).
    fn has_builtin_method(&self, ty: &Type, method: &str) -> bool {
        primitive_conformances(ty).iter().any(|i| interface_requires(i, method))
    }

    /// Is `required` an interface's `func clone(self) -> any I`, and does
    /// `ty` have its own `func clone(self) -> Self` to fill it
    /// (type.interfaces/TR11)? A derived clone fills it as well as a written
    /// one. A type with no clone at all doesn't conform.
    fn fills_box_clone(&self, required: &MethodSig, found: &[&MethodSig], ty: &Type) -> bool {
        if !matches!(&required.ret, Type::InterfaceObject { decl: Some(_), .. }) {
            return false;
        }
        // Its arguments aren't compared: `required` is already at this
        // conformance's, and a declaration naming its box at other ones is
        // refused where it is written (E1018), not at every conformer.
        let own_box = required.name == "clone"
            && required.self_param == rask_types::SelfParam::Value
            && required.params.is_empty();
        if !own_box {
            return false;
        }
        let Some(owner) = self.types.conformance_target(ty) else { return false };
        found.iter().any(|m| self.types.clone_shaped(m, owner))
    }

    /// Check if two method signatures match.
    fn signatures_match(&self, required: &MethodSig, found: &MethodSig) -> bool {
        if required.self_param != found.self_param {
            return false;
        }

        if required.params.len() != found.params.len() {
            return false;
        }

        // Check parameter modes and types per position.
        // Type::Var represents Self in builtin interface signatures, and
        // `UnresolvedNamed("Self")` is the written-out Self of a declared
        // interface — both stand in for the implementing type, so skip the type
        // comparison when either side is one of those.
        for ((req_ty, req_mode), (found_ty, found_mode)) in
            required.params.iter().zip(found.params.iter())
        {
            if req_mode != found_mode {
                return false;
            }
            if !is_self_placeholder(req_ty)
                && !matches!(found_ty, Type::Var(_))
                && !self.types_equivalent(req_ty, found_ty)
            {
                return false;
            }
        }

        // Check return type (skip Self placeholders)
        if !is_self_placeholder(&required.ret)
            && !matches!(found.ret, Type::Var(_))
            && !self.types_equivalent(&required.ret, &found.ret)
        {
            return false;
        }

        true
    }

    /// Do two written-out types name the same type?
    ///
    /// A name that wasn't registered yet when its signature was read stays an
    /// `UnresolvedNamed`, and comparing that to the registered `Named` it means
    /// says they differ. So an interface whose method returned a type declared
    /// further down the file rejected every implementation of it — declaration
    /// order decided whether a conformance held.
    fn types_equivalent(&self, a: &Type, b: &Type) -> bool {
        self.normalize(a) == self.normalize(b)
    }

    fn normalize(&self, ty: &Type) -> Type {
        match ty {
            Type::UnresolvedNamed(name) => {
                self.types.lookup(name).unwrap_or_else(|| ty.clone())
            }
            Type::UnresolvedGeneric { name, args } => match self.types.get_type_id(name) {
                Some(base) => Type::Generic {
                    base,
                    args: args.iter().map(|a| self.normalize_arg(a)).collect(),
                },
                None => Type::UnresolvedGeneric {
                    name: name.clone(),
                    args: args.iter().map(|a| self.normalize_arg(a)).collect(),
                },
            },
            Type::Generic { base, args } => Type::Generic {
                base: *base,
                args: args.iter().map(|a| self.normalize_arg(a)).collect(),
            },
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(self.normalize(ok)),
                err: Box::new(self.normalize(err)),
            },
            Type::Tuple(elems) => Type::Tuple(elems.iter().map(|e| self.normalize(e)).collect()),
            Type::RawPtr(inner) => Type::RawPtr(Box::new(self.normalize(inner))),
            Type::Heap(inner) => Type::Heap(Box::new(self.normalize(inner))),
            Type::ArrayView(inner) => Type::ArrayView(Box::new(self.normalize(inner))),
            t @ Type::InterfaceObject { .. } => t.map_interface_args(|a| self.normalize(a)),
            Type::Array { elem, len } => Type::Array {
                elem: Box::new(self.normalize(elem)),
                len: len.map(|t| self.normalize(t)),
            },
            Type::SimdVector { elem, lanes: len } => Type::SimdVector {
                elem: Box::new(self.normalize(elem)),
                lanes: len.map(|t| self.normalize(t)),
            },
            Type::Union(parts) => Type::Union(parts.iter().map(|p| self.normalize(p)).collect()),
            other => other.clone(),
        }
    }

    fn normalize_arg(&self, arg: &GenericArg) -> GenericArg {
        match arg {
            GenericArg::Type(t) => GenericArg::Type(Box::new(self.normalize(t))),
        }
    }

    /// Format a method signature for error messages.
    /// A signature as a reader would write it: `func scale(self, f64) -> Meters`.
    ///
    /// Used to print the checker's own `Debug` — `fn scale(self, I64) ->
    /// Named(TypeId(104))` — which names a type by its slot in a table nobody
    /// outside the compiler can see.
    pub(crate) fn format_signature(&self, sig: &MethodSig) -> String {
        // The separator belongs between the receiver and the first parameter,
        // not after the receiver — `func hash(self, ) -> u64` is what it read
        // for a method that takes nothing else.
        let sep = if sig.params.is_empty() { "" } else { ", " };
        let self_str = match sig.self_param {
            SelfParam::None => String::new(),
            SelfParam::Value => format!("self{}", sep),
            SelfParam::Mutate => format!("mutate self{}", sep),
            SelfParam::Take => format!("take self{}", sep),
        };
        let params_str: Vec<String> = sig.params.iter().map(|(t, mode)| {
            match mode {
                ParamMode::Take => format!("take {}", self.signature_type_name(t)),
                ParamMode::Mutate => format!("mutate {}", self.signature_type_name(t)),
                ParamMode::Borrow => self.signature_type_name(t),
            }
        }).collect();
        let base = sig.name.as_str();
        let ret = self.signature_type_name(&sig.ret);
        if ret == "()" {
            return format!("func {}({}{})", base, self_str, params_str.join(", "));
        }
        format!("func {}({}{}) -> {}", base, self_str, params_str.join(", "), ret)
    }

    /// A type as an error message names it. One still being worked out is
    /// `_`, as everywhere else a type is shown (#1957).
    fn type_name(&self, ty: &Type) -> String {
        self.type_name_with(ty, "_")
    }

    /// A type inside a method signature. There a type variable is the
    /// placeholder for the implementing type: a declared interface writes
    /// `Self`, a compiler-provided one uses a variable, and both read `Self`.
    fn signature_type_name(&self, ty: &Type) -> String {
        self.type_name_with(ty, "Self")
    }

    /// `var` is what a type variable is called.
    fn type_name_with(&self, ty: &Type, var: &str) -> String {
        match ty {
            Type::Named(id) if self.types.get(*id).is_some() => self.types.shown_name(*id),
            Type::Named(id) => format!("Type({})", id.0),
            Type::Unit => "()".to_string(),
            Type::Var(_) => var.to_string(),
            // An unwritten parameter type, or one already reported.
            Type::Error => "_".to_string(),
            Type::Generic { base, args } => {
                let inner: Vec<String> = args
                    .iter()
                    .map(|a| match a {
                        GenericArg::Type(t) => self.type_name_with(t, var),
                        other => format!("{}", other),
                    })
                    .collect();
                format!("{}<{}>", self.types.shown_name(*base), inner.join(", "))
            }
            Type::UnresolvedGeneric { name, args } => {
                let inner: Vec<String> = args
                    .iter()
                    .map(|a| match a {
                        GenericArg::Type(t) => self.type_name_with(t, var),
                        other => format!("{}", other),
                    })
                    .collect();
                format!("{}<{}>", name, inner.join(", "))
            }
            Type::UnresolvedNamed(name) => name.clone(),
            Type::Tuple(elems) => {
                let inner: Vec<String> = elems.iter().map(|e| self.type_name_with(e, var)).collect();
                format!("({})", inner.join(", "))
            }
            Type::Result { ok, err } if matches!(**err, Type::None) => {
                format!("{}?", self.type_name_with(ok, var))
            }
            Type::Result { ok, err } => {
                format!("{} or {}", self.type_name_with(ok, var), self.type_name_with(err, var))
            }
            Type::Array { elem, len } => format!("[{}; {}]", self.type_name_with(elem, var), len),
            Type::RawPtr(inner) => format!("*{}", self.type_name_with(inner, var)),
            Type::Heap(inner) => format!("Heap<{}>", self.type_name_with(inner, var)),
            Type::ArrayView(elem) => format!("[{}]", self.type_name_with(elem, var)),
            _ => format!("{}", ty),
        }
    }

    /// Consume the checker and return any errors.
    pub fn into_errors(self) -> Vec<InterfaceError> {
        self.errors
    }
}

// ============================================================================
// Interface Satisfaction Verification
// ============================================================================

/// Verify interface satisfaction at a generic instantiation site.
pub fn verify_instantiation(
    types: &TypeTable,
    concrete_type: &Type,
    bounds: &[InterfaceBound],
    span: Span,
) -> Result<(), Vec<InterfaceError>> {
    let mut checker = InterfaceChecker::new(types);
    let errors = checker.check_bounds(concrete_type, bounds, span);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Check if a type implements a specific interface.
/// True if `ty` stands in for the implementing type in an interface signature:
/// a builtin-interface type variable, or the written-out `Self`.
pub(crate) fn is_self_placeholder(ty: &Type) -> bool {
    matches!(ty, Type::Var(_)) || matches!(ty, Type::UnresolvedNamed(n) if n == "Self")
}

/// A generic argument that isn't a concrete type yet — an inference var or a
/// bare type parameter. CC1 conditions on these are deferred until concrete.
/// Whether a type argument is still abstract: a type variable or bare
/// parameter, or a type built from one. `(T, T)` is as unknown as `T` until
/// `T` is: a condition checked against it would refuse `Grow<(T, T)>` inside
/// `Grow<T>`'s own derived `eq`.
pub(crate) fn is_abstract_arg(ty: &Type) -> bool {
    ty.contains(&is_abstract_leaf)
}

fn is_abstract_leaf(ty: &Type) -> bool {
    match ty {
        Type::Var(_) | Type::Error => true,
        Type::UnresolvedNamed(n) => {
            let mut chars = n.chars();
            matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_uppercase())
        }
        _ => false,
    }
}

/// A type parameter with this bound is Copy whatever it is instantiated with:
/// `Copy` says so, and every member of `Integer`, `Float` and `Numeric` is a
/// primitive.
pub fn bound_implies_copy(name: &str) -> bool {
    name == "Copy" || numeric_interface_members(name).is_some()
}

/// Membership test for one of the numeric interfaces, or `None` if `name` isn't
/// one of them.
///
/// `stdlib/num.rk` declares what they require, but nothing can implement them:
/// a type is a member because of what it is (NT1–NT3), so the bound is a set
/// test.
fn numeric_interface_members(name: &str) -> Option<fn(&Type) -> bool> {
    match name {
        "Integer" => Some(is_integer_type),
        "Float" => Some(is_float_type),
        "Numeric" => Some(|ty: &Type| is_integer_type(ty) || is_float_type(ty)),
        _ => None,
    }
}

fn is_integer_type(ty: &Type) -> bool {
    matches!(
        ty,
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
    )
}

fn is_float_type(ty: &Type) -> bool {
    matches!(ty, Type::F32 | Type::F64)
}

/// The interfaces a primitive conforms to without any `extend` block.
///
/// This is the one statement of it. The conformance check reads it, and so
/// does the method resolver for the comparisons and hashes a primitive answers
/// without a declaration in `stdlib/*.rk`. Floats aren't `Hashable` (HA4) and
/// have no bit operators; unsigned integers have no `Neg`; `bytes` isn't text,
/// so it isn't `Displayable` (std.bytes/BY6).
pub fn primitive_conformances(ty: &Type) -> &'static [&'static str] {
    const SIGNED: &[&str] = &[
        "Equal", "Comparable", "Hashable", "Cloneable", "Displayable", "Debug",
        "Add", "Sub", "Mul", "Div", "Rem", "Neg",
        "BitAnd", "BitOr", "BitXor", "BitNot", "Shl", "Shr",
    ];
    const UNSIGNED: &[&str] = &[
        "Equal", "Comparable", "Hashable", "Cloneable", "Displayable", "Debug",
        "Add", "Sub", "Mul", "Div", "Rem",
        "BitAnd", "BitOr", "BitXor", "BitNot", "Shl", "Shr",
    ];
    const FLOAT: &[&str] = &[
        "Equal", "Comparable", "Cloneable", "Displayable", "Debug",
        "Add", "Sub", "Mul", "Div", "Rem", "Neg",
    ];
    const SCALAR: &[&str] = &["Equal", "Comparable", "Hashable", "Cloneable", "Displayable", "Debug"];
    const BYTES: &[&str] = &["Equal", "Comparable", "Hashable", "Cloneable", "Debug"];
    const UNIT: &[&str] = &["Equal", "Hashable", "Cloneable", "Displayable", "Debug"];
    // An address: what it points at isn't part of it (mem.unsafe/UT4).
    const POINTER: &[&str] = &["Equal", "Cloneable"];
    match ty {
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize => SIGNED,
        Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize => UNSIGNED,
        Type::F32 | Type::F64 => FLOAT,
        Type::Bool | Type::Char | Type::String => SCALAR,
        Type::Bytes => BYTES,
        Type::Unit => UNIT,
        Type::RawPtr(_) => POINTER,
        _ => &[],
    }
}

/// What a type made of other types gets from its shape: its interfaces, and
/// the parts that each have to have them too.
pub(crate) struct Shape {
    pub conformances: &'static [&'static str],
    pub parts: Vec<Type>,
}

/// The interfaces a tuple, an optional, a result or a link has without any
/// `extend` block, and what has to hold of its parts.
///
/// The one statement of it, like `primitive_conformances` for the primitives.
/// The conformance check and the method resolver both read it.
///
/// A tuple, an optional and a result are Equal, Hashable and Cloneable when
/// their parts are, element by element (type.tuples/TU8, TU9, TU11; the same
/// rule a struct's derive applies to its fields). Order is not on the list.
///
/// A `Link<T>` is a word naming a node: it compares and hashes by that
/// identity, whatever the node holds (mem.racks/RK2), so nothing is asked of
/// `T`. Two distinct nodes with equal fields are different links.
pub(crate) fn shape_of(types: &TypeTable, ty: &Type) -> Option<Shape> {
    const THROUGH_PARTS: &[&str] = &["Equal", "Hashable", "Cloneable"];
    match ty {
        Type::Tuple(elems) => Some(Shape { conformances: THROUGH_PARTS, parts: elems.clone() }),
        // An error union holds one of its members, so it has what all of
        // them have.
        Type::Union(members) => Some(Shape { conformances: THROUGH_PARTS, parts: members.clone() }),
        // A function value is Cloneable and nothing more: what it carries
        // is Cloneable by construction (mem.closures/CV4), and two closures
        // have no equality to compare.
        Type::Fn { .. } => Some(Shape { conformances: &["Cloneable"], parts: Vec::new() }),
        // A vector's lanes are machine numbers or `bool` (types.simd/T2), so
        // it always clones. Not Equal: `==` gives a lane mask (CMP1).
        Type::SimdVector { .. } => Some(Shape { conformances: &["Cloneable"], parts: Vec::new() }),
        // `T?` is `T or none`: one part.
        Type::Result { ok, err } if **err == Type::None => {
            Some(Shape { conformances: THROUGH_PARTS, parts: vec![(**ok).clone()] })
        }
        Type::Result { ok, err } => {
            Some(Shape { conformances: THROUGH_PARTS, parts: vec![(**ok).clone(), (**err).clone()] })
        }
        Type::Generic { base, .. } if types.type_name(*base) == "Link" => {
            Some(Shape { conformances: THROUGH_PARTS, parts: Vec::new() })
        }
        Type::UnresolvedGeneric { name, .. } if name == "Link" => {
            Some(Shape { conformances: THROUGH_PARTS, parts: Vec::new() })
        }
        // A box clones as another handle to the same value, so nothing is
        // asked of the payload (mem.closures/CV4 names it as what to carry
        // instead). A box over a linear payload has one handle and no clone
        // (conc.sync/SH9).
        _ if types.shared_payload(ty).is_some() => {
            let conformances: &'static [&'static str] =
                if types.is_linear_value(ty) { &[] } else { &["Cloneable"] };
            Some(Shape { conformances, parts: Vec::new() })
        }
        _ => None,
    }
}

/// Whether the stdlib interface `interface` requires a method called `method`.
pub fn interface_requires(interface: &str, method: &str) -> bool {
    rask_stdlib::interfaces::requires(interface, method)
}

/// Method names an interface object of `interface_name` can dispatch, in vtable order.
///
/// Declared interfaces answer from their declaration, compiler-provided ones from
/// the builtin table. Object compatibility applies either way (TR2/TR3): a
/// method with its own type parameters, or one with `Self` in its signature,
/// has no vtable slot.
pub fn object_compatible_methods(types: &TypeTable, interface_name: &str) -> Vec<String> {
    object_compatible_methods_seen(types, interface_name, &mut Vec::new())
}

/// `object_compatible_methods`, refusing to walk a super-interface twice — a cycle
/// in the graph would otherwise recurse forever.
fn object_compatible_methods_seen(
    types: &TypeTable,
    interface_name: &str,
    seen: &mut Vec<String>,
) -> Vec<String> {
    let base = interface_name;
    if seen.iter().any(|s| s == base) {
        return Vec::new();
    }
    seen.push(base.to_string());
    if let Some(def) = types.get_type_id(base).and_then(|id| types.get(id)) {
        let mut names = def.object_compatible_method_names();
        if !names.is_empty() {
            // A super-interface's methods are part of the sub-interface's contract, so
            // they need vtable slots of their own. `interface Shouty: Speak` listed
            // only `shout`, so `x.say()` on an `any Shouty` had no slot to
            // dispatch through — MIR gave up on it while the interpreter, which
            // looks the method up by name, ran it (#873).
            //
            // Declared methods first, then inherited, which is the order the
            // checker's own merge uses. Both the vtable layout and MIR's
            // dispatch offsets read this one list, so they agree by
            // construction whatever the order is.
            if let TypeDef::Interface { super_interfaces, .. } = def {
                for parent in super_interfaces {
                    for m in object_compatible_methods_seen(types, &types.interface_name(parent), seen) {
                        if !names.contains(&m) {
                            names.push(m);
                        }
                    }
                }
            }
            return names;
        }
    }
    let checker = InterfaceChecker::new(types);
    checker
        .get_interface_methods_public(base)
        .into_iter()
        .filter(|m| m.type_params.is_empty() && !m.mentions_self())
        .map(|m| m.name)
        .collect()
}

/// Does `ty` fill an `any` of this interface? `decl` is the declaration the
/// interface object names, which decides when the name alone wouldn't: a
/// stdlib `Buffer` implements the stdlib's `Writer`, and a program declaring
/// its own `Writer` hasn't changed that (#1426).
///
/// `args` are the object's own: `any Render<Html>` takes a type declaring
/// `Render<Html>`, and one declaring only `Render<Text>` doesn't fill it
/// (#1759).
pub fn implements_interface_object(
    types: &TypeTable,
    ty: &Type,
    interface_name: &str,
    decl: Option<TypeId>,
    args: &[Type],
) -> bool {
    if let (false, Some(id)) = (args.is_empty(), decl) {
        let target = match ty {
            Type::Named(t) | Type::Generic { base: t, .. } => Some(*t),
            _ => None,
        };
        return target.is_some_and(|t| {
            types.declares_conformance_with_args(ty, t, &crate::checker::type_table::InterfaceIdent::Declared(id), args)
        });
    }
    // Where the name means this declaration anyway, the full check by name
    // applies — it also holds a conformance header to the methods it promises.
    if let Some(id) = decl.filter(|id| types.get_type_id(interface_name) != Some(*id)) {
        let nominal = matches!(types.get(id), Some(TypeDef::Interface { is_duck: false, by_shape: false, .. }));
        let target = match ty {
            Type::Named(t) | Type::Generic { base: t, .. } => Some(*t),
            _ => None,
        }
        .filter(|t| matches!(types.get(*t), Some(TypeDef::Struct { .. } | TypeDef::Enum { .. })));
        if let (true, Some(target)) = (nominal, target) {
            return types.declares_conformance_to_decl(target, id, interface_name);
        }
    }
    implements_interface(types, ty, interface_name)
}

/// The methods a vtable holds for each interface, keyed by the interface's
/// symbol (`TypeTable::interface_symbol`), in slot order. Codegen lays the
/// vtables out from this and MIR reads its dispatch offsets from it, so the
/// two agree by construction.
pub fn interface_vtable_methods(types: &TypeTable) -> std::collections::HashMap<String, Vec<String>> {
    types
        .interfaces()
        .map(|(id, name)| (types.interface_symbol(name, Some(id)), object_compatible_methods_of(types, id)))
        .collect()
}

/// The methods of each interface that consume a box, keyed by the interface's
/// symbol as `interface_vtable_methods` is.
pub fn interface_take_self_methods(
    types: &TypeTable,
) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    types
        .interfaces()
        .map(|(id, name)| (types.interface_symbol(name, Some(id)), box_consumers(types, id)))
        .collect()
}

/// The `take self` methods of an interface, super-interfaces included, that an
/// `any` of it can call (TR2/TR3): a call to one through the box consumes it.
/// TR20 asks a `@resource` interface for at least one.
pub fn box_consumers(types: &TypeTable, id: TypeId) -> std::collections::HashSet<String> {
    let callable = object_compatible_methods_of(types, id);
    take_self_methods_of(types, id, &mut Vec::new())
        .into_iter()
        .filter(|m| callable.contains(m))
        .collect()
}

fn take_self_methods_of(
    types: &TypeTable,
    id: TypeId,
    seen: &mut Vec<TypeId>,
) -> std::collections::HashSet<String> {
    if seen.contains(&id) {
        return Default::default();
    }
    seen.push(id);
    let Some(TypeDef::Interface { methods, super_interfaces, .. }) = types.get(id) else {
        return Default::default();
    };
    let mut out: std::collections::HashSet<String> = methods
        .iter()
        .filter(|m| matches!(m.self_param, rask_types::SelfParam::Take))
        .map(|m| m.name.clone())
        .collect();
    for parent in super_interfaces {
        if let Some(pid) = types.parent_interface(id, parent) {
            out.extend(take_self_methods_of(types, pid, seen));
        }
    }
    out
}

/// `object_compatible_methods` for a declaration already identified. Parents
/// are named as the interface's own side reads them (#1329).
fn object_compatible_methods_of(types: &TypeTable, id: TypeId) -> Vec<String> {
    object_compatible_methods_of_seen(types, id, &mut Vec::new())
}

fn object_compatible_methods_of_seen(types: &TypeTable, id: TypeId, seen: &mut Vec<TypeId>) -> Vec<String> {
    if seen.contains(&id) {
        return Vec::new();
    }
    seen.push(id);
    let Some(def @ TypeDef::Interface { super_interfaces, .. }) = types.get(id) else {
        return Vec::new();
    };
    let mut names = def.object_compatible_method_names();
    for parent in super_interfaces {
        let Some(pid) = types.parent_interface(id, parent) else {
            continue;
        };
        for m in object_compatible_methods_of_seen(types, pid, seen) {
            if !names.contains(&m) {
                names.push(m);
            }
        }
    }
    names
}

/// `child` is `ancestor` or extends it, through any depth of parents.
fn extends_interface(types: &TypeTable, child: TypeId, ancestor: TypeId, seen: &mut Vec<TypeId>) -> bool {
    if child == ancestor {
        return true;
    }
    if seen.contains(&child) {
        return false;
    }
    seen.push(child);
    let Some(TypeDef::Interface { super_interfaces, .. }) = types.get(child) else {
        return false;
    };
    super_interfaces.iter().any(|parent| {
        types
            .parent_interface(child, parent)
            .is_some_and(|pid| extends_interface(types, pid, ancestor, seen))
    })
}

/// Every method of the interface, its parents' included, has a vtable slot
/// (TR2): none names `Self` and none takes type parameters of its own.
fn every_method_has_slot(types: &TypeTable, id: TypeId, seen: &mut Vec<TypeId>) -> bool {
    if seen.contains(&id) {
        return true;
    }
    seen.push(id);
    let Some(def @ TypeDef::Interface { methods, super_interfaces, .. }) = types.get(id) else {
        return false;
    };
    let slots = def.object_compatible_method_names();
    methods.iter().all(|m| slots.contains(&m.name))
        && super_interfaces.iter().all(|parent| {
            types
                .parent_interface(id, parent)
                .is_some_and(|pid| every_method_has_slot(types, pid, seen))
        })
}

/// The bound is written without arguments: `Reader`, not `Render<Html>`.
fn interface_has_no_type_args(written: &TypeExpr) -> bool {
    match written {
        TypeExpr::Named { args, .. } | TypeExpr::Declared { args, .. } => args.is_empty(),
        _ => true,
    }
}

pub fn implements_interface(
    types: &TypeTable,
    ty: &Type,
    interface_name: &str,
) -> bool {
    let mut checker = InterfaceChecker::new(types);
    checker.check_satisfies(ty, &TypeExpr::named(interface_name), Span::new(0, 0)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // CC1: `Ring<T> implements Show where T: Show` — the conformance holds for
    // Ring<Coin> (Coin: Show) and fails for Ring<Blob> (Blob not Show).
    #[test]
    fn conditional_conformance_checks_argument() {
        use rask_types::{MethodSig, SelfParam};
        use rask_types::GenericArg;
        use rask_ast::Span;

        let mut types = TypeTable::new(rask_ast::Target::LP64);
        let show = || MethodSig {
            param_names: Vec::new(),
            broadcast: Vec::new(),
            origin: rask_types::MethodOrigin::Declared,
            decl: None,
            effect: Default::default(),
            is_public: true,
            owner_patterns: Vec::new(),
            header_params: Vec::new(),
            owner_bounds: Vec::new(),
            lengths: Vec::new(),
            type_params: Vec::new(),
            name: "show".to_string(),
            self_param: SelfParam::Value,
            params: vec![],
            ret: Type::String,
            defaults: Vec::new(),
            doc: None,
        };

        types.register_type(TypeDef::Interface {
            type_params: Vec::new(),
            assoc_types: Vec::new(),
            name: "Show".to_string(),
            super_interfaces: vec![],
            methods: vec![show()],
            generic_methods: vec![],
            is_unsafe: false,
            is_duck: false,
            by_shape: false,
            local: false,
            resource: false,
        });
        let ring = types.register_type(TypeDef::Struct {
            name: "Ring".to_string(),
            type_params: vec!["T".to_string()],
            comptime_params: Vec::new(),
            fields: vec![],
            methods: vec![show()],
            is_resource: false,
            copies: false,
            is_binary: false,
            private_fields: vec![],
            undecodable_fields: vec![],
            is_transitive_resource: false,
            no_encode: false,
            no_decode: false,
            reads_as: None,
            temporary: None,
            doc: None,
            attrs: vec![],
            field_decls: vec![],
        });
        let coin = types.register_type(TypeDef::Struct {
            name: "Coin".to_string(),
            type_params: vec![],
            comptime_params: Vec::new(),
            fields: vec![],
            methods: vec![show()],
            is_resource: false,
            copies: false,
            is_binary: false,
            private_fields: vec![],
            undecodable_fields: vec![],
            is_transitive_resource: false,
            no_encode: false,
            no_decode: false,
            reads_as: None,
            temporary: None,
            doc: None,
            attrs: vec![],
            field_decls: vec![],
        });
        let blob = types.register_type(TypeDef::Struct {
            name: "Blob".to_string(),
            type_params: vec![],
            comptime_params: Vec::new(),
            fields: vec![],
            methods: vec![],
            is_resource: false,
            copies: false,
            is_binary: false,
            private_fields: vec![],
            undecodable_fields: vec![],
            is_transitive_resource: false,
            no_encode: false,
            no_decode: false,
            reads_as: None,
            temporary: None,
            doc: None,
            attrs: vec![],
            field_decls: vec![],
        });

        // Ring<T> implements Show where T: Show
        let show = TypeExpr::named("Show");
        types.record_conformance(ring, &show);
        types.record_conformance_condition(ring, &show, vec![("T".to_string(), vec![show.clone()])]);
        // Coin implements Show
        types.record_conformance(coin, &show);

        let ring_of = |arg: rask_types::TypeId| Type::Generic {
            base: ring,
            args: vec![GenericArg::Type(Box::new(Type::Named(arg)))],
        };

        let mut checker = InterfaceChecker::new(&types);
        assert!(checker.check_satisfies(&ring_of(coin), &show, Span::new(0, 0)).is_ok(),
            "Ring<Coin> should satisfy Show (Coin: Show)");
        assert!(checker.check_satisfies(&ring_of(blob), &show, Span::new(0, 0)).is_err(),
            "Ring<Blob> must NOT satisfy Show (Blob is not Show)");
    }
}

/// Rewrite a required signature under a conformance's substitution (GT2/AT6).
pub fn substitute_signature(m: &MethodSig, map: &HashMap<String, Type>) -> MethodSig {
    if map.is_empty() {
        return m.clone();
    }
    MethodSig {
        broadcast: m.broadcast.clone(),
        param_names: m.param_names.clone(),
        origin: m.origin,
        decl: m.decl,
        effect: m.effect,
        is_public: true,
        owner_patterns: m.owner_patterns.clone(),
        header_params: m.header_params.clone(),
        owner_bounds: m.owner_bounds.clone(),
        lengths: m.lengths.clone(),
        type_params: m.type_params.clone(),
        name: m.name.clone(),
        self_param: m.self_param,
        params: m
            .params
            .iter()
            .map(|(t, mode)| (substitute_type(t, map), *mode))
            .collect(),
        ret: substitute_type(&m.ret, map),
        defaults: m.defaults.clone(),
        doc: m.doc.clone(),
    }
}

/// Replace every written name the substitution covers. A name it doesn't cover
/// is left alone — an unbound `Rhs` or an unsupplied `Self.Out` is reported
/// where it was written, not silently turned into something else.
pub fn substitute_type(ty: &Type, map: &HashMap<String, Type>) -> Type {
    match ty {
        Type::UnresolvedNamed(name) => map.get(name).cloned().unwrap_or_else(|| ty.clone()),
        // AT3: `Self.Out`. The base is substituted first so a projection on a
        // interface parameter (`Rhs.Out`) follows the same path.
        Type::Assoc { base, name } => {
            let base = substitute_type(base, map);
            let key = format!("{}.{}", base, name);
            if let Some(t) = map.get(&key) {
                return t.clone();
            }
            Type::Assoc { base: Box::new(base), name: name.clone() }
        }
        Type::UnresolvedGeneric { name, args } => {
            let args: Vec<GenericArg> = args
                .iter()
                .map(|a| match a {
                    GenericArg::Type(t) => GenericArg::Type(Box::new(substitute_type(t, map))),
                })
                .collect();
            match map.get(name) {
                // `Vec` never stands in for a parameter, but a parameter used
                // bare with arguments would — keep the base if it's mapped.
                Some(Type::UnresolvedNamed(n)) => Type::UnresolvedGeneric { name: n.clone(), args },
                _ => Type::UnresolvedGeneric { name: name.clone(), args },
            }
        }
        Type::Generic { base, args } => Type::Generic {
            base: *base,
            args: args
                .iter()
                .map(|a| match a {
                    GenericArg::Type(t) => GenericArg::Type(Box::new(substitute_type(t, map))),
                })
                .collect(),
        },
        Type::Tuple(elems) => Type::Tuple(elems.iter().map(|e| substitute_type(e, map)).collect()),
        Type::Array { elem, len } => Type::Array {
            elem: Box::new(substitute_type(elem, map)),
            len: len.map(|t| substitute_type(t, map)),
        },
        Type::SimdVector { elem, lanes: len } => Type::SimdVector {
            elem: Box::new(substitute_type(elem, map)),
            lanes: len.map(|t| substitute_type(t, map)),
        },
        Type::Result { ok, err } => Type::Result {
            ok: Box::new(substitute_type(ok, map)),
            err: Box::new(substitute_type(err, map)),
        },
        Type::Union(parts) => Type::Union(parts.iter().map(|p| substitute_type(p, map)).collect()),
        Type::Fn { params, ret } => Type::Fn {
            params: params.iter().map(|p| p.map(|p| substitute_type(p, map))).collect(),
            ret: Box::new(substitute_type(ret, map)),
        },
        Type::RawPtr(inner) => Type::RawPtr(Box::new(substitute_type(inner, map))),
        Type::Heap(inner) => Type::Heap(Box::new(substitute_type(inner, map))),
        Type::ArrayView(inner) => Type::ArrayView(Box::new(substitute_type(inner, map))),
        t @ Type::InterfaceObject { .. } => t.map_interface_args(|a| substitute_type(a, map)),
        _ => ty.clone(),
    }
}
