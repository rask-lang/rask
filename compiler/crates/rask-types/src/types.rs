// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Type definitions for the type system.

use std::fmt;

use rask_ast::ty::{ParamMode, TypeExpr};
use std::hash::Hash;

/// Unique identifier for user-defined types (structs, enums, interfaces).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TypeId(pub u32);

/// Unique identifier for type variables during inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TypeVarId(pub u32);

/// A generic argument (for const generics support).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GenericArg {
    /// A type argument (regular generic)
    Type(Box<Type>),
}

/// How long an array type is. A literal or a module `const` gives a number.
/// A `comptime N` parameter gives `N` itself, which a call binds the way it
/// binds a type parameter: by unifying `[T; N]` with the argument's array, or
/// from `f<3>()`. Monomorphization substitutes it, so past mono every length is
/// `Known`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ArrayLen {
    Known(usize),
    /// The length as a type: the parameter (`UnresolvedNamed("N")`), an
    /// inference variable standing for it at a call, or what substitution put
    /// there. Never `Len`; [`ArrayLen::of`] folds that to `Known`.
    Of(Box<Type>),
}

impl ArrayLen {
    /// `ty` as a length, folding a settled one to a number.
    pub fn of(ty: Type) -> Self {
        match ty {
            Type::Len(n) => ArrayLen::Known(n),
            other => ArrayLen::Of(Box::new(other)),
        }
    }

    /// The number, once there is one.
    pub fn known(&self) -> Option<usize> {
        match self {
            ArrayLen::Known(n) => Some(*n),
            ArrayLen::Of(_) => None,
        }
    }

    /// The length with `f` applied to the type it stands for, when it is one.
    pub fn map(&self, f: impl FnOnce(&Type) -> Type) -> Self {
        match self {
            ArrayLen::Known(n) => ArrayLen::Known(*n),
            ArrayLen::Of(t) => ArrayLen::of(f(t)),
        }
    }

    /// The same, for a fallible `f`.
    pub fn try_map<E>(&self, f: impl FnOnce(&Type) -> Result<Type, E>) -> Result<Self, E> {
        Ok(match self {
            ArrayLen::Known(n) => ArrayLen::Known(*n),
            ArrayLen::Of(t) => ArrayLen::of(f(t)?),
        })
    }

    /// The same, for an `f` that may have no answer.
    pub fn map_opt(&self, f: impl FnOnce(&Type) -> Option<Type>) -> Option<Self> {
        Some(match self {
            ArrayLen::Known(n) => ArrayLen::Known(*n),
            ArrayLen::Of(t) => ArrayLen::of(f(t)?),
        })
    }
}

impl From<usize> for ArrayLen {
    fn from(n: usize) -> Self {
        ArrayLen::Known(n)
    }
}

impl fmt::Display for ArrayLen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArrayLen::Known(n) => write!(f, "{n}"),
            ArrayLen::Of(t) => write!(f, "{t}"),
        }
    }
}

/// One parameter of a function type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FnParam {
    pub mode: ParamMode,
    pub ty: Type,
}

impl FnParam {
    pub fn borrowed(ty: Type) -> FnParam {
        FnParam { mode: ParamMode::Borrow, ty }
    }

    /// The same mode around a different type.
    pub fn map(&self, f: impl FnOnce(&Type) -> Type) -> FnParam {
        FnParam { mode: self.mode, ty: f(&self.ty) }
    }
}

impl fmt::Display for FnParam {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(kw) = self.mode.keyword() {
            write!(f, "{} ", kw)?;
        }
        write!(f, "{}", self.ty)
    }
}

/// A type in Rask.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Type {
    /// Unit type
    Unit,
    /// Boolean
    Bool,
    /// Signed integers
    I8,
    I16,
    I32,
    I64,
    I128,
    /// P2: pointer-sized. Its own type, not an alias for `i64` or `i32`: a
    /// program means the same thing on every target, and only layout and the
    /// backends learn the width (`at_target`).
    Isize,
    /// Unsigned integers
    U8,
    U16,
    U32,
    U64,
    U128,
    /// P2: pointer-sized, like `Isize`.
    Usize,
    /// Floating point
    F32,
    F64,
    /// Character
    Char,
    /// String
    String,
    /// Immutable refcounted bytes: a string's value without the UTF-8 rule
    Bytes,
    /// Named user-defined type (struct, enum, etc.)
    Named(TypeId),
    /// Unresolved named type (before type registration)
    UnresolvedNamed(std::string::String),
    /// Generic type with parameters
    Generic {
        base: TypeId,
        args: Vec<GenericArg>,
    },
    /// Unresolved generic (before type registration)
    UnresolvedGeneric {
        name: std::string::String,
        args: Vec<GenericArg>,
    },
    /// The compiler's `Heap<T>`: a block on the heap holding a `T`. It has
    /// no declaration, so it has no id; it is its own variant rather than a
    /// generic spelled `Heap`, which a program's own `enum Heap` also is.
    Heap(Box<Type>),
    /// Function type. Each parameter's mode is part of it (type.functions/FT1):
    /// `func(take Vec<i64>)` and `func(Vec<i64>)` are different types.
    Fn {
        params: Vec<FnParam>,
        ret: Box<Type>,
    },
    /// Tuple type
    Tuple(Vec<Type>),
    /// Array type with fixed size
    Array {
        elem: Box<Type>,
        len: ArrayLen,
    },
    /// Result type — also represents `T?` when err = Type::None.
    Result {
        ok: Box<Type>,
        err: Box<Type>,
    },
    /// Union type (error position only): `IoError | ParseError`
    /// Canonical form: sorted alphabetically, deduplicated.
    Union(Vec<Type>),
    /// AT3: a projection — `Self.Out`, `T.Out`. Resolved by reading the
    /// associated type off `base`'s conformance, never by solving for it.
    Assoc {
        base: Box<Type>,
        name: std::string::String,
    },
    /// Type variable (for inference)
    Var(TypeVarId),
    /// Raw pointer type (*T)
    RawPtr(Box<Type>),
    /// `[T]`: a pointer to a run of elements someone else owns, and their
    /// count (type.arrays/AR3).
    ArrayView(Box<Type>),
    /// A length standing where a type argument goes: what `comptime N: usize`
    /// is bound to at a call. `total([1, 2, 3])` binds `N` to `Len(3)`, and
    /// `[i64; N]` read at that binding is `[i64; 3]`.
    Len(usize),
    /// SIMD vector type: Lanes<T, N> with shorthand aliases (f32x8, i32x4, etc.).
    /// The lane count is a number, or a `comptime N` inside a generic body.
    SimdVector {
        elem: Box<Type>,
        lanes: ArrayLen,
    },
    /// Interface object: `any InterfaceName` — heap-boxed, vtable-dispatched.
    InterfaceObject {
        /// As written, for messages.
        interface_name: std::string::String,
        /// Which interface: its declaration. A program's `interface Writer`
        /// and the stdlib's are two interfaces with one name (#1426). `None`
        /// for one the compiler provides without a declaration.
        decl: Option<TypeId>,
        /// A generic interface's arguments: `any Render<Html>` and
        /// `any Render<Text>` are two types, each boxing a different
        /// conformance. Empty for an interface without parameters.
        args: Vec<Type>,
    },
    /// Never type (for return, panic, etc.)
    Never,
    /// Absent sentinel: zero-field type with one inhabitant.
    /// The absent variant of `T?` (sugar for `T or none`).
    None,
    /// Error placeholder for recovery
    Error,
}

impl Type {
    /// The name at the head of a named type: `Vec` for `Vec<i64>`, `Point` for
    /// `Point`. A resolved type carries its id, so `names` says what it's
    /// called. `None` for anything structural — an optional, a result, a tuple.
    pub fn head_name<'a>(&'a self, names: &'a std::collections::HashMap<TypeId, String>) -> Option<&'a str> {
        match self {
            Type::Named(id) | Type::Generic { base: id, .. } => names.get(id).map(String::as_str),
            Type::UnresolvedNamed(name) | Type::UnresolvedGeneric { name, .. } => Some(name),
            _ => None,
        }
    }

    /// A function type whose parameters are all taken: a variant
    /// constructor, which stores what it is given.
    pub fn fn_taking(params: Vec<Type>, ret: Type) -> Type {
        Type::Fn {
            params: params.into_iter().map(|ty| FnParam { mode: ParamMode::Take, ty }).collect(),
            ret: Box::new(ret),
        }
    }

    /// A function type whose parameters are all borrowed: a compiler-made
    /// callback, a stub with no modes.
    pub fn fn_borrowing(params: Vec<Type>, ret: Type) -> Type {
        Type::Fn {
            params: params.into_iter().map(FnParam::borrowed).collect(),
            ret: Box::new(ret),
        }
    }
}

impl Type {
    /// `any I<args>` rebuilt with each argument mapped; `None` when `f`
    /// refuses one. Any other type comes back as it is.
    pub fn try_map_interface_args(&self, mut f: impl FnMut(&Type) -> Option<Type>) -> Option<Type> {
        match self {
            Type::InterfaceObject { interface_name, decl, args } => Some(Type::InterfaceObject {
                interface_name: interface_name.clone(),
                decl: *decl,
                args: args.iter().map(&mut f).collect::<Option<_>>()?,
            }),
            other => Some(other.clone()),
        }
    }

    /// `any I<args>` rebuilt with each argument mapped.
    pub fn map_interface_args(&self, mut f: impl FnMut(&Type) -> Type) -> Type {
        match self {
            Type::InterfaceObject { interface_name, decl, args } => Type::InterfaceObject {
                interface_name: interface_name.clone(),
                decl: *decl,
                args: args.iter().map(&mut f).collect(),
            },
            other => other.clone(),
        }
    }

    /// `T`, if this is a `Heap<T>`.
    ///
    /// HP5 says `Heap<T>` behaves as `T` wherever one is expected. Every place
    /// that has to honour that asks this, rather than the wrapper being thrown
    /// away at parse: thrown away, nothing downstream can tell a block from the
    /// value in it, and `func() -> Heap<i64>` is checked as `func() -> i64`
    /// (#1256).
    pub fn heap_payload(&self) -> Option<&Type> {
        match self {
            Type::Heap(inner) => Some(inner),
            _ => None,
        }
    }

    /// This type with every outer `Heap<…>` peeled off.
    pub fn peel_heap(&self) -> &Type {
        let mut cur = self;
        while let Some(inner) = cur.heap_payload() {
            cur = inner;
        }
        cur
    }

    /// Does this type still contain an inference variable anywhere inside it?
    ///
    /// An answer that does is present and useless: it converts to a plausible
    /// 8-byte scalar and nothing downstream can tell it from a real type. Three
    /// passes ask this — the checker reporting a binding it couldn't infer, its
    /// open-node census, and MIR deciding whether a recorded type can become a
    /// layout — and they each had their own copy of the match. They agreed, but
    /// only until someone added a `Type` variant and updated one of them.
    pub fn has_unsolved_var(&self) -> bool {
        self.contains(&|t| matches!(t, Type::Var(_)))
    }

    /// Whether this type, or any type inside it, satisfies `pred`.
    pub fn contains(&self, pred: &impl Fn(&Type) -> bool) -> bool {
        if pred(self) {
            return true;
        }
        match self {
            Type::Result { ok, err } => ok.contains(pred) || err.contains(pred),
            Type::RawPtr(inner) | Type::Heap(inner) | Type::ArrayView(inner) => inner.contains(pred),
            Type::Array { elem, len } => {
                elem.contains(pred) || matches!(len, ArrayLen::Of(t) if t.contains(pred))
            }
            Type::Tuple(elems) | Type::Union(elems) => elems.iter().any(|t| t.contains(pred)),
            Type::Fn { params, ret } => params.iter().any(|p| p.ty.contains(pred)) || ret.contains(pred),
            Type::SimdVector { elem, lanes } => {
                elem.contains(pred) || matches!(lanes, ArrayLen::Of(t) if t.contains(pred))
            }
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args
                .iter()
                .any(|a| matches!(a, GenericArg::Type(t) if t.contains(pred))),
            _ => false,
        }
    }

    /// How many bytes a scalar of this type occupies, or `None` if it isn't a
    /// scalar.
    ///
    /// The one place the widths are written down. `rask_mono`'s layout pass and
    /// the atomic-payload check both read them here, so a struct's size and the
    /// rule about what fits a machine word can't drift apart (#1083).
    ///
    /// Each is its real size (type.primitives/P5: a `char` is 4 bytes). A value
    /// is never padded out to a word to make it easier to move. `usize` and
    /// `isize` have none here: their width is the target's.
    pub fn scalar_bytes(&self) -> Option<u32> {
        Some(match self {
            Type::Bool | Type::I8 | Type::U8 => 1,
            Type::I16 | Type::U16 => 2,
            Type::I32 | Type::U32 | Type::F32 | Type::Char => 4,
            Type::I64 | Type::U64 | Type::F64 => 8,
            Type::I128 | Type::U128 => 16,
            _ => return None,
        })
    }

    /// type.simd/T2: a type a `Lanes<T, N>` lane can hold. The spellings are
    /// `rask_ast::primitives::SIMD_ELEMS`.
    pub fn is_simd_lane(&self) -> bool {
        matches!(
            self,
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::F32 | Type::F64 | Type::Bool
        )
    }

    /// The fixed-width integer `usize` or `isize` is with `bits`-wide pointers.
    /// Anything else is itself. For layout and the backends; the checker never
    /// asks, so a program type-checks the same for every target.
    pub fn at_target(&self, target: rask_ast::Target) -> Type {
        match (self, target.pointer_bits()) {
            (Type::Usize, 32) => Type::U32,
            (Type::Usize, _) => Type::U64,
            (Type::Isize, 32) => Type::I32,
            (Type::Isize, _) => Type::I64,
            (other, _) => other.clone(),
        }
    }

    /// Set the display name for Named types (used for readable error messages).
    /// Returns a new type with the name resolved if applicable.
    pub fn with_name(self, name: std::string::String) -> Type {
        match self {
            Type::Named(_) => Type::UnresolvedNamed(name),
            other => other,
        }
    }

    /// Build a canonical union type: sorted by Display name, deduplicated.
    /// Single-element unions collapse to the inner type.
    /// Nested unions are flattened.
    pub fn union(types: Vec<Type>) -> Type {
        let mut flat = Vec::new();
        for ty in types {
            match ty {
                Type::Union(inner) => flat.extend(inner),
                other => flat.push(other),
            }
        }
        canonicalize_union_members(&mut flat, |_| None);
        match flat.len() {
            0 => Type::Unit,
            1 => flat.into_iter().next().unwrap(),
            _ => Type::Union(flat),
        }
    }

    /// `union`, with the declared name of a resolved member available.
    ///
    /// The order of a union's members is not decoration: MIR stores the member
    /// that is present as an index into it, so the frame that writes one and
    /// the frame that reads it have to agree. Sorting by `Display` didn't give
    /// that — a member is `UnresolvedNamed("AErr")` before resolution and
    /// `Named(id)` after, and those print differently, so a union built from a
    /// signature string and one built from resolved types could order the same
    /// two members opposite ways. The reader then read `AErr`'s slot as `BErr`
    /// (#1103).
    pub fn union_named(types: Vec<Type>, name_of: impl Fn(TypeId) -> Option<String>) -> Type {
        let mut flat = Vec::new();
        for ty in types {
            match ty {
                Type::Union(inner) => flat.extend(inner),
                other => flat.push(other),
            }
        }
        canonicalize_union_members(&mut flat, name_of);
        match flat.len() {
            0 => Type::Unit,
            1 => flat.into_iter().next().unwrap(),
            _ => Type::Union(flat),
        }
    }

    /// Construct `T?` = `T or none`.
    pub fn option(inner: Type) -> Type {
        Type::Result { ok: Box::new(inner), err: Box::new(Type::None) }
    }

    /// True if this is the optional shape (`T or none`).
    pub fn is_option(&self) -> bool {
        matches!(self, Type::Result { err, .. } if **err == Type::None)
    }

    /// Does this type mention a name `is_param` says is a type parameter?
    /// A closure capturing such a value is judged per instantiation.
    pub fn mentions_type_param(&self, is_param: &dyn Fn(&str) -> bool) -> bool {
        let arg = |a: &GenericArg| matches!(a, GenericArg::Type(t) if t.mentions_type_param(is_param));
        match self {
            Type::UnresolvedNamed(n) => is_param(n),
            Type::Generic { args, .. } => args.iter().any(arg),
            Type::UnresolvedGeneric { args, .. } => args.iter().any(arg),
            Type::Heap(inner) => inner.mentions_type_param(is_param),
            Type::Tuple(elems) | Type::Union(elems) => {
                elems.iter().any(|t| t.mentions_type_param(is_param))
            }
            Type::Array { elem, len } | Type::SimdVector { elem, lanes: len } => {
                elem.mentions_type_param(is_param)
                    || matches!(len, ArrayLen::Of(t) if t.mentions_type_param(is_param))
            }
            Type::Result { ok, err } => {
                ok.mentions_type_param(is_param) || err.mentions_type_param(is_param)
            }
            Type::ArrayView(elem) => elem.mentions_type_param(is_param),
            _ => false,
        }
    }

    /// Unwrap the inner type if this is an optional (`T or none`).
    pub fn as_option(&self) -> Option<&Type> {
        if let Type::Result { ok, err } = self {
            if **err == Type::None { return Some(ok); }
        }
        None
    }

    /// Check if this type is a subset of another union type.
    pub fn is_subset_of(&self, other: &Type) -> bool {
        let self_types = match self {
            Type::Union(types) => types.as_slice(),
            other => std::slice::from_ref(other),
        };
        let other_types = match other {
            Type::Union(types) => types.as_slice(),
            other => std::slice::from_ref(other),
        };
        self_types.iter().all(|t| other_types.contains(t))
    }
}

impl fmt::Display for GenericArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GenericArg::Type(ty) => write!(f, "{}", ty),
        }
    }
}

impl Type {
    /// The type written back out as source, for a pass that puts checked
    /// types into code the checker reads again (a template copy, a derived
    /// method). A declared type or interface is written by its id
    /// (`TypeExpr::Declared`), so reading it back finds that declaration
    /// whatever else shares its name; `name_of` only labels it for messages.
    /// A part with no written form (an inference variable) keeps its
    /// `Display` spelling.
    pub fn to_type_expr(&self, name_of: &dyn Fn(TypeId) -> std::string::String) -> TypeExpr {
        let w = |t: &Type| t.to_type_expr(name_of);
        let arg = |a: &GenericArg| match a {
            GenericArg::Type(t) => w(t),
        };
        match self {
            Type::Unit => TypeExpr::Unit,
            Type::None => TypeExpr::NoneType,
            Type::UnresolvedNamed(name) => TypeExpr::named(name.clone()),
            Type::Named(id) => TypeExpr::Declared { id: id.0, name: name_of(*id), args: Vec::new() },
            Type::Generic { base, args } => TypeExpr::Declared {
                id: base.0,
                name: name_of(*base),
                args: args.iter().map(arg).collect(),
            },
            Type::UnresolvedGeneric { name, args } => {
                TypeExpr::generic(name.clone(), args.iter().map(arg).collect())
            }
            // Qualified, so the copy names the compiler's `Heap` even beside
            // a program's own `enum Heap`.
            Type::Heap(inner) => TypeExpr::Named {
                path: vec!["memory".to_string(), "Heap".to_string()],
                args: vec![w(inner)],
                at: rask_ast::WrittenAt::NONE,
            },
            Type::Fn { params, ret } => TypeExpr::Func {
                params: params
                    .iter()
                    .map(|p| rask_ast::ty::FuncParam { mode: p.mode, ty: w(&p.ty) })
                    .collect(),
                ret: Box::new(w(ret)),
            },
            Type::Tuple(elems) => TypeExpr::Tuple(elems.iter().map(w).collect()),
            Type::Array { elem, len } => TypeExpr::Array {
                elem: Box::new(w(elem)),
                len: len.to_string(),
            },
            Type::Len(n) => TypeExpr::Int(n.to_string()),
            Type::Result { ok, err } if **err == Type::None => {
                TypeExpr::Optional(Box::new(w(ok)))
            }
            Type::Result { ok, err } => TypeExpr::Result {
                ok: Box::new(w(ok)),
                err: Box::new(w(err)),
            },
            Type::Union(members) => TypeExpr::Union(members.iter().map(w).collect()),
            Type::RawPtr(inner) => TypeExpr::RawPtr(Box::new(w(inner))),
            Type::ArrayView(elem) => TypeExpr::ArrayView(Box::new(w(elem))),
            Type::InterfaceObject { decl: Some(id), args, .. } => TypeExpr::Any(Box::new(TypeExpr::Declared {
                id: id.0,
                name: name_of(*id),
                args: args.iter().map(w).collect(),
            })),
            // One the compiler provides has no declaration to point at.
            Type::InterfaceObject { interface_name, decl: None, args } => TypeExpr::Any(Box::new(TypeExpr::Named {
                path: vec![interface_name.clone()],
                args: args.iter().map(w).collect(), at: rask_ast::WrittenAt::NONE
            })),
            Type::Never => TypeExpr::NoReturn,
            other => TypeExpr::named(other.to_string()),
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Unit => write!(f, "void"),
            Type::Bool => write!(f, "bool"),
            Type::I8 => write!(f, "i8"),
            Type::I16 => write!(f, "i16"),
            Type::I32 => write!(f, "i32"),
            Type::I64 => write!(f, "i64"),
            Type::I128 => write!(f, "i128"),
            Type::Isize => write!(f, "isize"),
            Type::U8 => write!(f, "u8"),
            Type::U16 => write!(f, "u16"),
            Type::U32 => write!(f, "u32"),
            Type::U64 => write!(f, "u64"),
            Type::U128 => write!(f, "u128"),
            Type::Usize => write!(f, "usize"),
            Type::F32 => write!(f, "f32"),
            Type::F64 => write!(f, "f64"),
            Type::Char => write!(f, "char"),
            Type::String => write!(f, "string"),
            Type::Bytes => write!(f, "bytes"),
            Type::Named(id) => write!(f, "<type#{}>", id.0),
            Type::UnresolvedNamed(name) => write!(f, "{}", name),
            Type::Generic { base, args } => {
                write!(f, "<type#{}>", base.0)?;
                write!(f, "<")?;
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "{}", arg)?;
                }
                write!(f, ">")
            }
            Type::Heap(inner) => write!(f, "Heap<{inner}>"),
            Type::UnresolvedGeneric { name, args } => {
                write!(f, "{}<", name)?;
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "{}", arg)?;
                }
                write!(f, ">")
            }
            Type::Fn { params, ret } => {
                write!(f, "func(")?;
                for (i, p) in params.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "{}", p)?;
                }
                write!(f, ") -> {}", ret)
            }
            Type::Tuple(elems) => {
                write!(f, "(")?;
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 { write!(f, ", ")?; }
                    write!(f, "{}", e)?;
                }
                write!(f, ")")
            }
            Type::Array { elem, len } => write!(f, "[{}; {}]", elem, len),
            Type::Len(n) => write!(f, "{n}"),
            // `(T or E)?`: unbracketed it reads as `T or (E?)`.
            Type::Result { ok, err } if **err == Type::None => match &**ok {
                Type::Result { err: e, .. } if !matches!(**e, Type::None | Type::Never) => write!(f, "({})?", ok),
                Type::Union(_) => write!(f, "({})?", ok),
                _ => write!(f, "{}?", ok),
            },
            // An error side that can't happen: the call can't fail, and is a `T`.
            Type::Result { ok, err } if **err == Type::Never => write!(f, "{}", ok),
            // `|` binds looser than `or` would read: `T or (A | B)`.
            Type::Result { ok, err } if matches!(**err, Type::Union(_)) => write!(f, "{} or ({})", ok, err),
            Type::Result { ok, err } => write!(f, "{} or {}", ok, err),
            Type::Union(types) => {
                for (i, ty) in types.iter().enumerate() {
                    if i > 0 { write!(f, " | ")?; }
                    write!(f, "{}", ty)?;
                }
                Ok(())
            }
            // `*(u8?)`: written bare, the `?` would be the pointer's.
            Type::RawPtr(inner) if matches!(**inner, Type::Result { .. }) => write!(f, "*({})", inner),
            Type::RawPtr(inner) => write!(f, "*{}", inner),
            Type::ArrayView(elem) => write!(f, "[{}]", elem),
            Type::SimdVector { elem, lanes: ArrayLen::Known(n) } if elem.is_simd_lane() => write!(f, "{}x{}", elem, n),
            Type::SimdVector { elem, lanes } => write!(f, "Lanes<{}, {}>", elem, lanes),
            Type::InterfaceObject { interface_name, args, .. } => {
                write!(f, "any {}", interface_name)?;
                if !args.is_empty() {
                    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
                    write!(f, "<{}>", args.join(", "))?;
                }
                Ok(())
            }
            Type::Assoc { base, name } => write!(f, "{}.{}", base, name),
            Type::Var(_) => write!(f, "_"),
            Type::Never => write!(f, "noreturn"),
            Type::None => write!(f, "none"),
            Type::Error => write!(f, "<error>"),
        }
    }
}


/// One order for a union's members, whatever stage built it.
///
/// The key is the member's declared name where there is one, so a member
/// written as a name and the same member after resolution sort together.
fn canonicalize_union_members(flat: &mut Vec<Type>, name_of: impl Fn(TypeId) -> Option<String>) {
    let key = |ty: &Type| -> String {
        match ty {
            Type::Named(id) => name_of(*id).unwrap_or_else(|| format!("{}", ty)),
            Type::Generic { base, .. } => name_of(*base).unwrap_or_else(|| format!("{}", ty)),
            other => format!("{}", other),
        }
    };
    flat.sort_by(|a, b| key(a).cmp(&key(b)));
    flat.dedup();
}
