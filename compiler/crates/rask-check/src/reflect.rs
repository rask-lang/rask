// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! What `std.reflect` answers, in one place.
//!
//! Every one of these is a compile-time constant once monomorphization has
//! picked `T` (std.reflect/R5), so neither backend should be *calling* anything
//! — each folds the call to a literal. The rules live here because the two
//! backends share nothing below the AST: native reads monomorphized layouts and
//! the interpreter reads AST declarations, and when each derived its own answers
//! they drifted. The interpreter returned `false` for `is_integer<i32>()` and
//! native failed to lower the call at all (#775).
//!
//! `Unsupported` is deliberate rather than a placeholder. `size_of` used to
//! answer 0 on the interpreter, which reads as "this type is empty" instead of
//! "nobody implemented this" — a wrong number is worse than a message.

use std::collections::HashMap;

use rask_ast::ty::TypeExpr;

use crate::checker::{resolve_type_expr, TypeTable};
use rask_types::TypeDef;
use rask_types::{GenericArg, Type, TypeId};

/// The value a reflect method folds to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReflectAnswer {
    Bool(bool),
    /// `usize` result — `size_of`, `align_of`.
    Int(u64),
    Str(String),
    /// The method exists in the spec but neither backend can answer it yet.
    /// Carries the reason, which goes straight into the diagnostic.
    Unsupported(&'static str),
    /// Not a reflect method at all.
    NoSuchMethod,
}

/// A type argument the table has no type for.
const NOT_A_TYPE: &str = "names no type this program declares";

/// A generic declaration named without its arguments. R5 says reflection sees
/// the monomorphized type, and the declaration alone isn't it.
const NEEDS_INSTANTIATION: &str =
    "is a generic declaration without its type arguments, and the walk would read \
     its type parameters rather than what an instantiation puts there";

/// A type as reflection spells it — `i64 or Shape`, the language's own
/// spelling (`TypeExpr::source`) — with the names the program declared,
/// never the symbols the compiler filed them under. A package's `Pos` is
/// merged as `Pos_geo` and a program type shadowing the stdlib's is
/// `ParseError#57`; `name_of`, `type_name` and `return_type_name` say `Pos`
/// and `ParseError`, as a printed value does.
pub fn type_label(types: &TypeTable, ty: &Type) -> TypeExpr {
    types.declared_type_names(ty).to_type_expr(&|id| types.written_name(&types.type_name(id)).to_string())
}

/// `type_label` for a type as written, which may still say `Pos_geo`. A
/// spelling that resolves to nothing (a template's bare `T`) is kept.
pub fn written_label(types: &TypeTable, ty: &TypeExpr) -> TypeExpr {
    resolve_type_expr(ty, types).map(|t| type_label(types, &t)).unwrap_or_else(|_| ty.clone())
}

/// A declared member type with an instantiation's arguments put in:
/// `Holder<Port>.x`, declared `T`, is a `Port`.
pub fn substituted(declared: &Type, subst: &[(String, Type)]) -> Type {
    if subst.is_empty() {
        return declared.clone();
    }
    let map: HashMap<String, Type> = subst.iter().cloned().collect();
    crate::substitute_type(declared, &map)
}

/// `substituted`, spelled.
pub fn substituted_label(types: &TypeTable, declared: &Type, subst: &[(String, Type)]) -> String {
    type_label(types, &substituted(declared, subst)).source()
}

/// The declaration's type parameters paired with what `ty` puts there:
/// `Ring<i64>` on `struct Ring<T>` gives `[("T", i64)]`. Empty when `ty`
/// isn't an instantiation or the counts disagree — a partial mapping would
/// report some members substituted and some not.
pub fn instance_subst(types: &TypeTable, ty: &Type) -> Vec<(String, Type)> {
    let Type::Generic { base, args } = ty else { return Vec::new() };
    let Some(def) = types.get(*base) else { return Vec::new() };
    let params = def.type_params();
    if params.len() != args.len() {
        return Vec::new();
    }
    params
        .iter()
        .cloned()
        .zip(args.iter().map(|a| match a {
            GenericArg::Type(t) => (**t).clone(),
        }))
        .collect()
}

/// What a value is when a format reads it off the wire: the part of the type
/// that decides how its text is checked and written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireKind {
    Text,
    Bool,
    F32,
    F64,
    I8,
    I16,
    I32,
    I64,
    Isize,
    U8,
    U16,
    U32,
    U64,
    Usize,
    /// Anything else: a struct, a list, a map, an enum. Written as JSON.
    Other,
}

impl WireKind {
    /// The variant of `reflect.WireKind` that says this.
    pub fn variant(self) -> &'static str {
        match self {
            WireKind::Text => "Text",
            WireKind::Bool => "Bool",
            WireKind::F32 => "F32",
            WireKind::F64 => "F64",
            WireKind::I8 => "I8",
            WireKind::I16 => "I16",
            WireKind::I32 => "I32",
            WireKind::I64 => "I64",
            WireKind::Isize => "Isize",
            WireKind::U8 => "U8",
            WireKind::U16 => "U16",
            WireKind::U32 => "U32",
            WireKind::U64 => "U64",
            WireKind::Usize => "Usize",
            WireKind::Other => "Other",
        }
    }

    fn of(ty: &Type) -> WireKind {
        match ty {
            Type::String => WireKind::Text,
            Type::Bool => WireKind::Bool,
            Type::F32 => WireKind::F32,
            Type::F64 => WireKind::F64,
            Type::I8 => WireKind::I8,
            Type::I16 => WireKind::I16,
            Type::I32 => WireKind::I32,
            Type::I64 => WireKind::I64,
            Type::Isize => WireKind::Isize,
            Type::U8 => WireKind::U8,
            Type::U16 => WireKind::U16,
            Type::U32 => WireKind::U32,
            Type::U64 => WireKind::U64,
            Type::Usize => WireKind::Usize,
            _ => WireKind::Other,
        }
    }
}

/// How a format reads and writes a field (std.encoding/E12b, E12d): what the
/// decoder reads it as, whether that is a `T?`, and whether its type writes
/// its own `decode` or `encode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireForm {
    pub kind: WireKind,
    pub optional: bool,
    /// The field's type has its own `decode` (`reflect.has_decode`).
    pub own_decode: bool,
    /// The field's type has its own `encode` (`reflect.has_encode`).
    pub own_encode: bool,
}

impl WireForm {
    fn of(wire: &Type, own: (bool, bool)) -> WireForm {
        let (own_decode, own_encode) = own;
        match optional_payload(wire) {
            Some(inner) => WireForm { kind: WireKind::of(inner), optional: true, own_decode, own_encode },
            None => WireForm { kind: WireKind::of(wire), optional: false, own_decode, own_encode },
        }
    }
}

/// The declaration a type names, by identity.
fn decl_id(types: &TypeTable, ty: &Type) -> Option<TypeId> {
    match ty {
        Type::Named(id) | Type::Generic { base: id, .. } => Some(*id),
        Type::UnresolvedNamed(name) => types.get_type_id(name),
        _ => None,
    }
}

/// Does the type write its own `decode`, and its own `encode`?
fn own_codec(types: &TypeTable, ty: &Type) -> (bool, bool) {
    match decl_id(types, ty) {
        Some(id) => (types.custom_decode(id).is_some(), types.custom_encode(id).is_some()),
        None => (false, false),
    }
}

/// How a format reads and writes a declared member type at an instantiation.
/// The wire kind is what a decoder reads it as: the type itself, unless it
/// decodes through its own `decode`, then what that takes, and so on down.
/// Looks through `T?`.
///
/// A member typed by a type parameter is asked about what the instance put
/// there: `Holder<Port>.x` is a `Port`, with a `Port`'s codec, not a bare `T`
/// that decodes as itself.
pub fn wire_form(types: &TypeTable, declared: &Type, subst: &[(String, Type)]) -> WireForm {
    let ty = substituted(declared, subst);
    WireForm::of(&wire_type(types, &ty), own_codec(types, &ty))
}

/// `reflect.DecodeWire<T>` and `reflect.EncodeWire<T>` (std.reflect): what `T`'s
/// own `decode` takes, or its own `encode` answers. One step, since a format
/// reads `W` the way it reads any type and asks again when `W` has a codec of
/// its own. A type with no `decode` (or `encode`) is read (written) as itself,
/// so the answer is `T`.
pub fn wire_step(types: &TypeTable, ty: &Type, decode: bool) -> Type {
    let wire = decl_id(types, ty).and_then(|id| {
        if decode {
            types.custom_decode(id).map(|c| &c.wire)
        } else {
            types.custom_encode(id).map(|c| &c.wire)
        }
    });
    wire.cloned().unwrap_or_else(|| ty.clone())
}

fn wire_type(types: &TypeTable, ty: &Type) -> Type {
    match ty {
        Type::Result { ok, err } if matches!(**err, Type::None) => {
            Type::Result { ok: Box::new(wire_type(types, ok)), err: err.clone() }
        }
        _ => match decl_id(types, ty).and_then(|id| types.custom_decode(id)) {
            Some(custom) => wire_type(types, &custom.wire),
            None => ty.clone(),
        },
    }
}

/// Fold `reflect.<method><T>()` to its constant.
///
/// `ty` is the checker's type for `T` at this call, with a generic body's
/// own parameters already replaced by the instance's arguments (std.reflect/R5),
/// so it's concrete — `Point` or `Vec<i32>`, never a bare type parameter.
/// Every answer reads the declaration `ty` names by id, so a program type
/// that shares a name with a stdlib one is still told apart.
pub fn answer(types: &TypeTable, method: &str, ty: &Type) -> ReflectAnswer {
    use ReflectAnswer::*;
    let ty = &named(types, ty.clone());
    let def = decl_id(types, ty).and_then(|id| types.get(id));
    let is_stdlib = |name: &str| decl_id(types, ty).is_some_and(|id| types.stdlib_type(name) == Some(id));
    match method {
        "name_of" => Str(type_label(types, ty).source()),
        "is_struct" => Bool(matches!(def, Some(TypeDef::Struct { .. }))),
        "is_enum" => Bool(matches!(def, Some(TypeDef::Enum { .. }))),
        "is_optional" => Bool(optional_payload(ty).is_some()),
        "is_vec" => Bool(is_stdlib("Vec")),
        "is_map" => Bool(is_stdlib("Map")),
        "is_integer" => Bool(is_integer(ty)),
        "is_float" => Bool(matches!(ty, Type::F32 | Type::F64)),

        // std.encoding/E12b, E12d: does the type write its own `decode` or
        // `encode`? A format library asks before it reads or writes a value
        // the way it would a struct.
        "has_decode" | "has_encode" => {
            let (decode, encode) = own_codec(types, ty);
            Bool(if method == "has_decode" { decode } else { encode })
        }

        // mem.resource-types: the annotation is the whole answer.
        "is_resource" => Bool(matches!(def, Some(TypeDef::Struct { is_resource: true, .. }))),
        // mem.relocatable/FL1-FL5.
        "is_flat" => match flatness(types, ty, &mut Vec::new()) {
            Flatness::Flat => Bool(true),
            Flatness::NotFlat => Bool(false),
            Flatness::Unknown => Unsupported(NEEDS_INSTANTIATION),
        },

        // One size model: the layout codegen lays values out with, which the
        // copy rule reads too (`crate::layout`). `T` is concrete here (R5).
        "size_of" | "align_of" | "is_copy" => {
            if matches!(ty, Type::UnresolvedNamed(_) | Type::UnresolvedGeneric { .. } | Type::Error) {
                return Unsupported(NOT_A_TYPE);
            }
            match method {
                "is_copy" => Bool(types.is_copy(ty)),
                _ => match types.size_align(ty, &rask_layout::no_params) {
                    Some((size, align)) => Int(if method == "size_of" { size } else { align } as u64),
                    None => Unsupported(NEEDS_INSTANTIATION),
                },
            }
        }

        _ => NoSuchMethod,
    }
}

/// The payload of `T?` (`T or none`).
///
/// Nesting doesn't matter here: `T??` is optional at the outer layer, which is
/// the layer every operator sees (type.optionals/OPT30).
fn optional_payload(ty: &Type) -> Option<&Type> {
    match ty {
        Type::Result { ok, err } if matches!(**err, Type::None) => Some(ok),
        _ => None,
    }
}

/// std.reflect: the integer primitives. `usize`/`isize` count — they're the
/// index and length type, and a format library asking "is this an integer"
/// wants yes for them.
fn is_integer(ty: &Type) -> bool {
    matches!(
        ty,
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128
            | Type::Usize | Type::Isize
    )
}

/// Three answers, because "I can't tell" is not the same as "no".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flatness {
    Flat,
    NotFlat,
    Unknown,
}

/// mem.relocatable/FL1: a type is flat when it contains no heap-backed field,
/// recursively.
///
/// FL2 makes the primitives flat, FL3 makes every reference into a container
/// not flat, and FL5 extends the walk to an enum's variant payloads. A resource
/// type is never flat, whatever it holds. Members are read with the
/// instantiation's arguments put in, so `Boxed<i32>` is as flat as an `i32`.
///
/// `seen` breaks the cycle a self-referential type makes. A struct that reaches
/// itself does so through a reference or an `Owned<Self>`; both terminate on
/// their own, but a type that reached itself some other way would not.
fn flatness(types: &TypeTable, ty: &Type, seen: &mut Vec<TypeId>) -> Flatness {
    // `T?` is flat exactly when its payload is: a tag byte holds no pointer.
    if let Some(inner) = optional_payload(ty) {
        return flatness(types, inner, seen);
    }
    match ty {
        Type::Unit | Type::Bool | Type::F32 | Type::F64 | Type::Char => return Flatness::Flat,
        t if is_integer(t) => return Flatness::Flat,
        _ => {}
    }
    // FL1: a string owns heap bytes; a raw pointer's bytes would survive an
    // mmap and mean nothing on the way back; an interface object and a
    // closure point at their parts. Anything else without a declaration — a
    // tuple, an array, a name nothing declares — isn't safe to call flat.
    let Some(id) = decl_id(types, ty) else { return Flatness::NotFlat };
    let Some(def) = types.get(id) else { return Flatness::NotFlat };
    // FL3: a runtime handle (a `Link`, a `Vec`, a `File`) is an address. A
    // resource is never flat.
    if types.is_handle(id) || matches!(def, TypeDef::Struct { is_resource: true, .. }) {
        return Flatness::NotFlat;
    }
    let members: Vec<&Type> = match def {
        TypeDef::Struct { fields, .. } | TypeDef::Union { fields, .. } => fields.iter().map(|(_, t)| t).collect(),
        TypeDef::Enum { variants, .. } => variants.iter().flat_map(|(_, payload)| payload.iter()).collect(),
        TypeDef::NominalAlias { underlying, .. } => vec![underlying],
        TypeDef::Interface { .. } | TypeDef::Primitive { .. } => return Flatness::NotFlat,
    };
    let subst = instance_subst(types, ty);
    // A generic declaration named bare: its members are written in
    // parameters nothing filled in.
    if subst.is_empty() && !def.type_params().is_empty() {
        return Flatness::Unknown;
    }
    if seen.contains(&id) {
        // Already on the stack — this arm contributes nothing new.
        return Flatness::Flat;
    }
    seen.push(id);
    let mut answer = Flatness::Flat;
    for member in members {
        match flatness(types, &named(types, substituted(member, &subst)), seen) {
            Flatness::Flat => {}
            Flatness::NotFlat => {
                answer = Flatness::NotFlat;
                break;
            }
            Flatness::Unknown => answer = Flatness::Unknown,
        }
    }
    seen.pop();
    answer
}

// ─── Questions the checker's type table answers ─────────────────────
//
// `fields` and `variants` describe storage, so they read layouts. The rest —
// which methods a type has, which interfaces it conforms to — are what the
// checker decided while checking the program, and both backends hold the same
// `TypeTable`. Each answer is computed here once, from that table, so neither
// backend has a version of its own to drift.

/// One method of a concrete type, as `reflect.methods<T>()` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodFact {
    /// The name a call writes: `mul`, not the `mul$f64` it's filed under.
    pub name: String,
    pub is_public: bool,
    /// Parameters a call passes in parentheses — `self` isn't one.
    pub param_count: usize,
    pub return_type_name: String,
}

/// `ty` as the table knows it: its declaration and the arguments this
/// instantiation gives the declaration's parameters.
struct Concrete<'t> {
    id: TypeId,
    def: &'t TypeDef,
    ty: Type,
    /// Declaration parameter → this instantiation's argument (R5).
    subst: HashMap<String, Type>,
}

fn concrete<'t>(types: &'t TypeTable, ty: &Type, method: &str) -> Result<Concrete<'t>, String> {
    let resolved = named(types, ty.clone());
    let label = type_label(types, &resolved).source();
    let not_declared = || {
        format!(
            "reflect.{method}<{label}>(): `{label}` has no declaration to read — this asks \
             about a struct, an enum or a nominal type"
        )
    };
    let id = types.conformance_target(&resolved).ok_or_else(not_declared)?;
    let def = types.get(id).ok_or_else(not_declared)?;
    if matches!(def, TypeDef::Interface { .. }) || matches!(resolved, Type::InterfaceObject { .. }) {
        return Err(format!("reflect.{method}<{label}>(): `{label}` is an interface, not a type"));
    }
    let args: Vec<Type> = match &resolved {
        Type::Generic { args, .. } => args
            .iter()
            .map(|a| match a {
                GenericArg::Type(t) => (**t).clone(),
            })
            .collect(),
        _ => Vec::new(),
    };
    let params = def.type_params();
    if params.len() != args.len() {
        return Err(format!(
            "reflect.{method}<{label}>(): `{}` takes {} type argument(s) — reflection describes \
             one instantiation, so write them (std.reflect/R5)",
            types.type_name(id),
            params.len()
        ));
    }
    let subst = params.iter().cloned().zip(args).collect();
    Ok(Concrete { id, def, ty: resolved, subst })
}

/// The declaration a type names, by identity. What a backend that lays the
/// type out asks: the layout is found by this id, never by a name read back
/// off it.
pub fn declared_type(types: &TypeTable, ty: &Type) -> Option<TypeId> {
    types.conformance_target(&named(types, ty.clone()))
}

fn named(types: &TypeTable, ty: Type) -> Type {
    match &ty {
        Type::UnresolvedNamed(n) => types.get_type_id(n).map(Type::Named).unwrap_or(ty),
        _ => ty,
    }
}

/// Does `ty` satisfy `iface`, by any route the checker accepts: a written
/// conformance, a derived one, or one the compiler answers by shape?
fn satisfies(types: &TypeTable, ty: &Type, iface: &TypeExpr) -> bool {
    crate::InterfaceChecker::new(types)
        .check_satisfies(ty, iface, rask_ast::Span::new(0, 0))
        .is_ok()
}

/// The type parameters `sig`'s `extend` block binds for an instance of `def`
/// whose declaration parameters are bound as `decl_subst` (and listed in
/// order as `args`), or `None` when the block's header doesn't fit it. A
/// block may name the parameters its own way, `extend Boxy<U> where U:
/// Equal`, so its `where` clause is read in its own names.
pub(crate) fn header_subst(
    types: &TypeTable,
    def: &TypeDef,
    decl_subst: &HashMap<String, Type>,
    args: &[GenericArg],
    sig: &rask_types::MethodSig,
) -> Option<HashMap<String, Type>> {
    let mut subst = decl_subst.clone();
    if !sig.owner_patterns.is_empty() {
        let bound = crate::bind_header_patterns(types, &sig.owner_patterns, args)?;
        // The matcher binds every leaf, a concrete one too: `extend
        // Vec<u8>` "binds" `u8` to whatever a `Vec<f64>` holds. A concrete
        // leaf has to *be* the argument.
        let fits = bound.iter().all(|(leaf, actual)| {
            sig.header_params.iter().any(|p| p == leaf)
                || def.type_params().iter().any(|p| p == leaf)
                || resolve_type_expr(&TypeExpr::named(leaf), types)
                    .is_ok_and(|t| named(types, t) == named(types, actual.clone()))
        });
        if !fits {
            return None;
        }
        subst.extend(bound);
    }
    Some(subst)
}

/// The methods an instance has, each with its type parameters bound: those
/// from an `extend` block whose header and `where` clause it meets. `extend
/// Bx<i64>` gives a `Bx<string>` nothing.
fn applicable<'t>(types: &TypeTable, c: &Concrete<'t>) -> Vec<(&'t rask_types::MethodSig, HashMap<String, Type>)> {
    let sigs: &[rask_types::MethodSig] = match c.def {
        TypeDef::Struct { methods, .. }
        | TypeDef::Enum { methods, .. }
        | TypeDef::NominalAlias { methods, .. }
        | TypeDef::Primitive { methods, .. } => methods,
        TypeDef::Union { .. } | TypeDef::Interface { .. } => &[],
    };
    let args: Vec<GenericArg> = c
        .def
        .type_params()
        .iter()
        .map(|p| GenericArg::Type(Box::new(c.subst[p].clone())))
        .collect();
    let mut out = Vec::new();
    for sig in sigs {
        let Some(mut subst) = header_subst(types, c.def, &c.subst, &args, sig) else {
            continue;
        };
        subst.insert("Self".to_string(), c.ty.clone());
        let meets_where = sig.owner_bounds.iter().all(|(param, bounds)| {
            subst.get(param).is_none_or(|t| bounds.iter().all(|b| satisfies(types, t, b)))
        });
        if !meets_where {
            continue;
        }
        out.push((sig, subst));
    }
    out
}

/// The method `name` a value of `ty` has, by the same reading as `methods`:
/// a block whose header or `where` clause this instance doesn't meet gives
/// it nothing. `None` for a type with no declaration.
pub fn instance_method<'t>(types: &'t TypeTable, ty: &Type, name: &str) -> Option<&'t rask_types::MethodSig> {
    let c = concrete(types, ty, "methods").ok()?;
    // `extend Bx<i64> { func clone }` and the derived `clone` both fit a
    // Bx<i64>; the one written for it is its own (#2464).
    let fitting = || {
        applicable(types, &c).into_iter().map(|(sig, _)| sig).filter(|sig| types.plain_method_name(c.id, &sig.name) == name)
    };
    fitting().find(|sig| sig.origin == rask_types::MethodOrigin::Declared).or_else(|| fitting().next())
}

/// `reflect.methods<T>()`: every method a `T` has — what `T.name(…)` or
/// `t.name(…)` can call. Declared, conformance and derived methods alike, in
/// the order the checker recorded them. A method from an `extend` block whose
/// header or `where` clause this instantiation doesn't meet isn't one of its
/// methods: `Vec<f64>` has no `sort`.
pub fn methods(types: &TypeTable, ty: &Type) -> Result<Vec<MethodFact>, String> {
    let c = concrete(types, ty, "methods")?;
    let mut out: Vec<MethodFact> = Vec::new();
    for (sig, subst) in applicable(types, &c) {
        let name = rask_stdlib::operators::method_display(types.plain_method_name(c.id, &sig.name)).to_string();
        let ret = crate::substitute_type(&sig.ret, &subst);
        let fact = MethodFact {
            is_public: types.method_is_public(c.id, &name),
            param_count: sig.params.len(),
            return_type_name: type_label(types, &ret).source(),
            name,
        };
        // The stdlib's declarations are read once as stubs and once with
        // bodies; the second sighting is the same method.
        if !out.contains(&fact) {
            out.push(fact);
        }
    }
    Ok(out)
}

/// `reflect.interfaces<T>()`: the conformances written for `T`, each as its
/// applied interface (`Mul<i64>`), in the order they were written. A derived
/// conformance isn't written anywhere and isn't listed — `implements` answers
/// for those. A conditional one is listed when this instantiation meets its
/// condition (R5).
pub fn interfaces(types: &TypeTable, ty: &Type) -> Result<Vec<String>, String> {
    let c = concrete(types, ty, "interfaces")?;
    let mut written = types.written_conformances(c.id);
    if let TypeDef::NominalAlias { with_interfaces, .. } = c.def {
        written.extend(with_interfaces.iter().cloned());
    }
    let mut out: Vec<String> = Vec::new();
    for iface in written {
        let name = written_label(types, &iface).source();
        if satisfies(types, &c.ty, &iface) && !out.contains(&name) {
            out.push(name);
        }
    }
    Ok(out)
}

/// `reflect.implements<T, I>()`: whether `T` satisfies `I` the way a generic
/// bound `T: I` would be checked. The checker records `I` as the interface
/// itself — its declaration and arguments — so a program interface that
/// shares a name with a stdlib one is still told apart.
pub fn implements(types: &TypeTable, ty: &Type, iface: &Type) -> Result<bool, String> {
    let Type::InterfaceObject { interface_name, decl, args } = iface else {
        let (t, i) = (type_label(types, ty).source(), type_label(types, iface).source());
        return Err(format!("reflect.implements<{t}, {i}>(): `{i}` isn't an interface"));
    };
    Ok(crate::interfaces::implements_interface_object(types, &named(types, ty.clone()), interface_name, *decl, args))
}

/// One parameter of a function type, as `reflect.params<F>()` reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamFact {
    /// Position in the parameter list. A function type has no parameter
    /// names (`func(mutate Pos, Vel)`), so this is how one is told apart.
    pub index: usize,
    /// The parameter's type, for `param.is<T>()`.
    pub ty: Type,
    pub type_name: String,
    /// Borrowed, `mutate` or `take` — part of the type (type.functions/FT1).
    pub mode: rask_ast::ty::ParamMode,
}

/// `reflect.params<F>()`: each parameter of the function type `F`, in order.
///
/// `F` reaches here as a function type: written out, or a type parameter a
/// caller filled by passing a named function (`run(drift)` makes `F` drift's
/// type). A function item can't be a type argument itself, and a closure's
/// type is a function type like any other, so it reflects the same way.
pub fn params(types: &TypeTable, ty: &Type) -> Result<Vec<ParamFact>, String> {
    let Type::Fn { params, .. } = ty else {
        let label = type_label(types, ty).source();
        return Err(format!(
            "reflect.params<{label}>(): `{label}` isn't a function type — this asks about `func(…)`"
        ));
    };
    Ok(params
        .iter()
        .enumerate()
        .map(|(index, p)| {
            let ty = named(types, p.ty.clone());
            ParamFact { index, type_name: type_label(types, &ty).source(), ty, mode: p.mode }
        })
        .collect())
}

/// `param.is<T>()`: whether the parameter's type is exactly `T`. The mode
/// isn't part of the question; `is_mutate` and `is_take` answer that.
///
/// Exact, not "satisfies": `is<Pos>()` on a `Pos?` parameter is false.
pub fn param_is(types: &TypeTable, param: &Type, candidate: &Type) -> bool {
    named(types, candidate.clone()) == *param
}

/// `reflect.has_field<T>(name)`: the struct's field names, in declaration
/// order. Anything that isn't a struct has none, so the answer is false rather
/// than an error — a predicate is how a caller finds out what it's holding.
pub fn field_names(types: &TypeTable, ty: &Type) -> Vec<String> {
    match concrete(types, ty, "has_field") {
        Ok(Concrete { def: TypeDef::Struct { fields, .. }, .. }) => {
            fields.iter().map(|(n, _)| n.clone()).collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(method: &str, ty: Type) -> ReflectAnswer {
        answer(&TypeTable::new(rask_ast::Target::LP64), method, &ty)
    }

    fn opt(t: Type) -> Type {
        Type::Result { ok: Box::new(t), err: Box::new(Type::None) }
    }

    #[test]
    fn primitive_predicates_answer_the_spec_table() {
        // The two the interpreter answered `false` for before #775.
        assert_eq!(ask("is_integer", Type::I32), ReflectAnswer::Bool(true));
        assert_eq!(ask("is_integer", Type::Usize), ReflectAnswer::Bool(true));
        assert_eq!(ask("is_integer", Type::F64), ReflectAnswer::Bool(false));
        assert_eq!(ask("is_float", Type::F64), ReflectAnswer::Bool(true));
        assert_eq!(ask("is_float", Type::I32), ReflectAnswer::Bool(false));
        assert_eq!(ask("is_struct", Type::I32), ReflectAnswer::Bool(false));
        assert_eq!(ask("is_resource", Type::I32), ReflectAnswer::Bool(false));
    }

    #[test]
    fn optional_is_t_or_none_and_nests() {
        assert_eq!(ask("is_optional", opt(Type::I32)), ReflectAnswer::Bool(true));
        assert_eq!(ask("is_optional", opt(opt(Type::I32))), ReflectAnswer::Bool(true));
        assert_eq!(ask("is_optional", Type::I32), ReflectAnswer::Bool(false));
        // `T or E` for a real E is a result, not an optional.
        let result = Type::Result { ok: Box::new(Type::I32), err: Box::new(Type::String) };
        assert_eq!(ask("is_optional", result), ReflectAnswer::Bool(false));
    }

    #[test]
    fn size_dependent_methods_read_the_layout() {
        assert_eq!(ask("size_of", Type::I32), ReflectAnswer::Int(4));
        assert_eq!(ask("align_of", Type::F64), ReflectAnswer::Int(8));
        assert_eq!(ask("size_of", opt(Type::I64)), ReflectAnswer::Int(16));
        assert_eq!(ask("is_copy", Type::String), ReflectAnswer::Bool(true));
        // A name nothing declares has no size, and says so rather than 0.
        let nowhere = Type::UnresolvedNamed("Nowhere".into());
        assert!(matches!(ask("size_of", nowhere), ReflectAnswer::Unsupported(_)));
    }

    #[test]
    fn flatness_of_primitives_and_heap_types() {
        assert_eq!(ask("is_flat", Type::I32), ReflectAnswer::Bool(true));
        assert_eq!(ask("is_flat", Type::Bool), ReflectAnswer::Bool(true));
        assert_eq!(ask("is_flat", Type::String), ReflectAnswer::Bool(false));
        assert_eq!(ask("is_flat", opt(Type::F64)), ReflectAnswer::Bool(true));
        assert_eq!(ask("is_flat", opt(Type::String)), ReflectAnswer::Bool(false));
    }

    #[test]
    fn an_unknown_name_is_not_a_reflect_method() {
        assert_eq!(ask("is_purple", Type::I32), ReflectAnswer::NoSuchMethod);
    }
}
