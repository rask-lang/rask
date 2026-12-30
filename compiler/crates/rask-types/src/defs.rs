// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! What a type declaration says, once its fields and signatures are `Type`s.

use rask_ast::attr::Attr;
use rask_ast::ty::ParamMode;

use crate::Type;

/// GT1/GT4/GT5: an interface's type parameter as declared.
#[derive(Debug, Clone, PartialEq)]
pub struct InterfaceTypeParam {
    pub name: String,
    /// GT5: what a conformance's argument must satisfy.
    pub bounds: Vec<rask_ast::ty::TypeExpr>,
    /// GT4: what the bare interface name means. `None` makes the argument required.
    pub default: Option<rask_ast::ty::TypeExpr>,
}

/// AT1/AT4/AT5: an associated type a conformance supplies.
#[derive(Debug, Clone, PartialEq)]
pub struct InterfaceAssocType {
    pub name: String,
    /// AT5: what the conformance's binding must satisfy.
    pub bounds: Vec<rask_ast::ty::TypeExpr>,
    /// AT4: what a conformance that omits the binding gets.
    pub default: Option<rask_ast::ty::TypeExpr>,
}

/// What a declaration says about one field beyond its type: a struct or union
/// field, or a variant's payload field. Layout and serialization read these.
#[derive(Debug, Clone)]
pub struct MemberDecl {
    pub attrs: Vec<Attr>,
    pub has_default: bool,
    pub is_public: bool,
    /// Part of the wire form (std.encoding/E13, E19).
    pub serialized: bool,
}

/// A member the compiler made: no annotations, on the wire.
impl Default for MemberDecl {
    fn default() -> Self {
        MemberDecl { attrs: Vec::new(), has_default: false, is_public: false, serialized: true }
    }
}

impl MemberDecl {
    pub fn of(field: &rask_ast::decl::Field) -> Self {
        MemberDecl {
            attrs: field.attrs.clone(),
            has_default: field.default.is_some(),
            is_public: field.visibility.is_pub(),
            serialized: field.serialized(),
        }
    }
}

/// What a declaration says about one enum variant beyond its payload types.
#[derive(Debug, Clone, Default)]
pub struct VariantDecl {
    pub attrs: Vec<Attr>,
    /// E15: the written discriminant, if any.
    pub discriminant: Option<i128>,
    /// The payload's field names, in order. Empty names for a positional one.
    pub field_names: Vec<String>,
    pub fields: Vec<MemberDecl>,
}

impl VariantDecl {
    /// A variant the compiler registers itself, with `arity` unnamed payload
    /// fields and nothing else written about it.
    pub fn synthesized(arity: usize) -> Self {
        VariantDecl {
            field_names: vec![String::new(); arity],
            fields: vec![MemberDecl::default(); arity],
            ..Default::default()
        }
    }

    pub fn of(variant: &rask_ast::decl::Variant) -> Self {
        VariantDecl {
            attrs: variant.attrs.clone(),
            discriminant: variant.discriminant.map(|d| d.value),
            field_names: variant.fields.iter().map(|f| f.name.clone()).collect(),
            fields: variant.fields.iter().map(MemberDecl::of).collect(),
        }
    }
}

/// Information about a user-defined type.
#[derive(Debug, Clone)]
pub enum TypeDef {
    Struct {
        name: String,
        type_params: Vec<String>,
        /// The ones of `type_params` declared `comptime` (`comptime N: usize`):
        /// numbers, bound to a `Type::Len`, never types with methods.
        comptime_params: Vec<String>,
        fields: Vec<(String, Type)>,
        methods: Vec<MethodSig>,
        is_resource: bool,
        /// Declared `@copies` (mem.value/CP1): its values copy where every
        /// field is plain data and the whole fits in 16 bytes.
        copies: bool,
        /// B1–G4: @binary struct for wire-format parsing/building
        is_binary: bool,
        /// V5: fields marked `private` — accessible only inside extend blocks
        private_fields: Vec<String>,
        /// E13a: fields the wire form leaves out — `private` or
        /// `@no_serialize` — that have no default to fill them from on decode.
        /// A type with any of these isn't auto-`Decode`; it can still be
        /// `Encode`, since encoding never needs a value for a field it omits.
        undecodable_fields: Vec<String>,
        /// ER42/L1 transitive linearity: true if `is_resource` is true OR any
        /// field type is itself transitively linear. Computed by a fixed-point
        /// pass after declaration collection.
        is_transitive_resource: bool,
        /// E16: marked `@no_encode` / `@no_decode`. The owner saying this
        /// type's data doesn't go on a wire, whatever its fields would allow.
        no_encode: bool,
        no_decode: bool,
        /// `@reads_as(field)`: methods the type doesn't declare are the
        /// field's read-only ones, called on the field (type.reads-as).
        reads_as: Option<String>,
        /// `@temporary(keep: [...])`: a value lives for the expression that
        /// makes it, and these methods are the ways to keep one
        /// (type.temporary). `None` for an ordinary type.
        temporary: Option<Vec<String>>,
        /// The declaration's doc comment. An error about the type quotes its
        /// opening paragraph to say what the type is (`doc_summary`).
        doc: Option<String>,
        /// The declaration's own attributes (`@layout(C)`, `@packed`, …).
        attrs: Vec<Attr>,
        /// What each field's declaration says beyond its type, in `fields`
        /// order.
        field_decls: Vec<MemberDecl>,
    },
    Enum {
        name: String,
        type_params: Vec<String>,
        /// The ones of `type_params` declared `comptime` (`comptime N: usize`):
        /// numbers, bound to a `Type::Len`, never types with methods.
        comptime_params: Vec<String>,
        variants: Vec<(String, Vec<Type>)>,
        methods: Vec<MethodSig>,
        /// ER42/L1 transitive linearity: true if any variant payload contains
        /// a transitively-linear type. Computed by a fixed-point pass after
        /// declaration collection.
        is_transitive_resource: bool,
        /// Declared `@copies` (mem.value/CP1). A payload-free enum copies
        /// without it (VS5a).
        copies: bool,
        /// E16: as on a struct. The spec writes the rule for structs, but an
        /// enum auto-derives the same way (E17) and a payload can be just as
        /// wrong to serialize, so the opt-out has to reach both.
        no_encode: bool,
        no_decode: bool,
        /// The declaration's own attributes (`tag(...)`, …).
        attrs: Vec<Attr>,
        /// The written backing type (`enum E: u8`), which sets the tag width.
        backing: Option<Type>,
        /// What each variant's declaration says beyond its payload types, in
        /// `variants` order.
        variant_decls: Vec<VariantDecl>,
    },
    Interface {
        name: String,
        /// GT1: `interface Scale<Rhs>` — bound by the conformance header.
        type_params: Vec<InterfaceTypeParam>,
        super_interfaces: Vec<rask_ast::ty::TypeExpr>,
        methods: Vec<MethodSig>,
        /// AT1: types a conformance supplies.
        assoc_types: Vec<InterfaceAssocType>,
        /// TR3: names of methods that declare their own type parameters.
        /// These can't be dispatched through `any` — no vtable slot.
        generic_methods: Vec<String>,
        is_unsafe: bool,
        /// G1: `duck interface` — satisfied by shape, no declaration needed.
        is_duck: bool,
        /// `@by_shape`: a stdlib interface a type has by having its methods,
        /// with no `implements` block (`Error`, `Displayable`).
        by_shape: bool,
        /// Declared `@local` (type.interfaces/TR17): `any I` of it may hold a
        /// task-bound value, and stays on its task itself.
        local: bool,
        /// Declared `@resource` (type.interfaces/TR20): `any I` of it is
        /// linear, consumed by one of its `take self` methods, and may hold a
        /// linear value.
        resource: bool,
    },
    Union {
        name: String,
        fields: Vec<(String, Type)>,
        /// In `fields` order.
        field_decls: Vec<MemberDecl>,
    },
    /// OR6: a primitive, so it has somewhere to carry conformances and the
    /// methods that come with them.
    ///
    /// `extend f64 { … }` — an inherent method on a primitive — stays illegal.
    /// What lands here is `f64 implements Mul<Meters>`: the conformance tables
    /// are keyed by `TypeId`, and without an entry a primitive had none to be
    /// keyed by, which is why the right-hand direction of every unit and vector
    /// operator was unwritable.
    ///
    /// Registered under its own name map, not `type_names` — `f64` in source
    /// still means `Type::F64`, never `Named(id)`.
    Primitive {
        name: String,
        methods: Vec<MethodSig>,
    },
    /// Nominal type alias: same layout as underlying, distinct identity.
    NominalAlias {
        name: String,
        /// `type Wrapping<T: Integer> = T`: the `T`. The underlying type is
        /// written in them.
        type_params: Vec<String>,
        underlying: Type,
        with_interfaces: Vec<rask_ast::ty::TypeExpr>,
        /// Methods from `extend` blocks. A nominal newtype has its own identity,
        /// so it carries its own methods like structs and enums.
        methods: Vec<MethodSig>,
    },
}

/// Method name without its type-parameter suffix: `convert<T>` → `convert`.
/// XC5: the symbol a conformance method gets where more than one package
/// declares it on the same type — `Doc_label` becomes `Doc_label~liba`.
///
/// One function so monomorphization, MIR and the checker can't drift: the name
/// the call emits has to be the name the body is emitted under.
///
/// `~` because nothing else in a generated name uses it. `_` is how a
/// dependency's declarations are qualified (`Doc` in `interfacepkg` is
/// `Doc_interfacepkg`), so `Doc_label_liba` is also what a method named `label_liba`
/// would produce; `$` is monomorphization's type-argument separator, so
/// `Doc_label$liba` reads as an instantiation; `<`, `>`, `.`, `?` and `,` all
/// appear in type spellings, and `@` means a symbol version to an ELF linker.
/// A Rask identifier can't contain `~`, so nothing a program declares collides
/// with it.
const CONFORMANCE_SEP: char = '~';

pub fn conformance_symbol(base: &str, package: &str) -> String {
    format!("{}{}{}", base, CONFORMANCE_SEP, package)
}

impl TypeDef {
    /// The attributes written on the declaration. Interfaces, primitives and
    /// newtypes carry none here.
    pub fn attrs(&self) -> &[Attr] {
        match self {
            TypeDef::Struct { attrs, .. } | TypeDef::Enum { attrs, .. } => attrs,
            _ => &[],
        }
    }

    pub fn name(&self) -> &str {
        match self {
            TypeDef::Struct { name, .. }
            | TypeDef::Enum { name, .. }
            | TypeDef::Interface { name, .. }
            | TypeDef::Union { name, .. }
            | TypeDef::Primitive { name, .. }
            | TypeDef::NominalAlias { name, .. } => name,
        }
    }

    /// Every type this one's layout is made of: a struct's or union's fields,
    /// each variant's payload, what a newtype wraps.
    pub fn held_types(&self) -> Vec<&Type> {
        match self {
            TypeDef::Struct { fields, .. } | TypeDef::Union { fields, .. } => fields.iter().map(|(_, t)| t).collect(),
            TypeDef::Enum { variants, .. } => variants.iter().flat_map(|(_, payload)| payload).collect(),
            TypeDef::NominalAlias { underlying, .. } => vec![underlying],
            TypeDef::Interface { .. } | TypeDef::Primitive { .. } => Vec::new(),
        }
    }

    /// The type's declared parameters: a generic struct's, enum's or
    /// newtype's. Empty for anything else.
    pub fn type_params(&self) -> &[String] {
        match self {
            TypeDef::Struct { type_params, .. }
            | TypeDef::Enum { type_params, .. }
            | TypeDef::NominalAlias { type_params, .. } => type_params,
            _ => &[],
        }
    }

    /// The type parameters declared `comptime`: numbers, not types.
    pub fn comptime_params(&self) -> &[String] {
        match self {
            TypeDef::Struct { comptime_params, .. } | TypeDef::Enum { comptime_params, .. } => comptime_params,
            _ => &[],
        }
    }

    /// TR3: true if `method` is a generic method of this interface (can't dispatch through `any`).
    /// Interface method names carry their type params (`convert<T>`); the call site does
    /// not, so compare on the base name.
    pub fn is_generic_interface_method(&self, method: &str) -> bool {
        matches!(self, TypeDef::Interface { generic_methods, .. }
            if generic_methods.iter().any(|m| m == method))
    }

    /// TR1–TR3: names of interface methods callable through `any`, in declaration order.
    /// Skips methods with `Self` in their signature (TR2) and generic (TR3) methods — these have no vtable slot,
    /// so the vtable layout and the MIR dispatch offset both index this list.
    pub fn object_compatible_method_names(&self) -> Vec<String> {
        match self {
            TypeDef::Interface { methods, generic_methods, .. } => methods
                .iter()
                .filter(|m| !m.mentions_self() && !generic_methods.iter().any(|g| g == &m.name))
                .map(|m| m.name.clone())
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// ER31a: the variant `try` wraps a propagated error in on its way out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorWrap {
    /// The boundary enum the enclosing function returns as its error.
    pub enum_ty: Type,
    /// Its name, which the interpreter files enum values under.
    pub enum_name: String,
    /// The variant that carries the source error as its only payload.
    pub variant: String,
}

/// A checked function's signature: each parameter's name and type, `self`
/// included, and what it returns. A generic function's mention its type
/// parameters; an instantiation substitutes its arguments in.
#[derive(Debug, Clone, PartialEq)]
pub struct FnSignature {
    pub params: Vec<(String, Type)>,
    pub ret: Type,
}

/// Method signature.
#[derive(Debug, Clone)]
pub struct MethodSig {
    pub name: String,
    pub self_param: SelfParam,
    pub params: Vec<(Type, ParamMode)>,
    /// Parameter names as declared, positionally matching `params`. What a
    /// named argument's label is checked against. Empty for a signature the
    /// checker supplied: it has no declaration to name its parameters.
    pub param_names: Vec<String>,
    pub ret: Type,
    /// Type parameters the method declares for itself, as (name, bounds) —
    /// e.g. the `E` in `func tag<E>(self, e: E) -> E`, or `T: Named`. Separate
    /// from the receiver type's own parameters: these get a fresh variable per
    /// *call*, not per receiver.
    pub type_params: Vec<(String, Vec<rask_ast::ty::TypeExpr>)>,
    /// The ones of `type_params` declared `comptime` (`comptime M: usize`):
    /// a call writes a number for them, not a type.
    pub lengths: Vec<String>,
    /// The extend header's target arguments as written, one per parameter the
    /// receiving type declares: `["(K, V)"]` for `extend Sequence<(K, V)>` on a
    /// `Sequence<T>`, `["K", "V"]` for `extend Map<K, V>`.
    ///
    /// Names inside these belong to the *receiver*, and a call binds them
    /// against the receiver's actual arguments — member-wise where one is
    /// nested. Dropping the header used to misfile them as the method's own:
    /// `to_map(self) -> Map<K, V>` in `extend Sequence<(K, V)>` looked like a
    /// method with two parameters of its own, and `probe_keys(self) -> Vec<K>`
    /// like one with a single unbindable parameter — so the return type stayed
    /// open however concrete the receiver was (#1046).
    ///
    /// Empty for a method with no generic receiver, and for the derived and
    /// interface-supplied signatures, which have no header to read.
    pub owner_patterns: Vec<rask_ast::ty::TypeExpr>,
    /// Which words in `owner_patterns` are the block's type parameters, as
    /// the block declares them: `["Inner"]` for `extend Holder<Inner>` on a
    /// `struct Holder<Inner>`, nothing for `extend Holder<i64>`. A leaf not
    /// listed is a concrete type the receiver's argument has to be.
    pub header_params: Vec<String>,
    /// The block's `where` clause, as (receiver parameter, bounds). It covers
    /// every method in the block (type.generics/CC3), so a call on a receiver
    /// whose argument doesn't meet it is an error: `sort` lives in
    /// `extend Vec<T> where T: Comparable`, and a `Vec<i64?>` can't call it.
    pub owner_bounds: Vec<(String, Vec<rask_ast::ty::TypeExpr>)>,
    /// Who wrote it, and whether it has a body.
    pub origin: MethodOrigin,
    /// The declaration a call to it runs. `None` for an interface's
    /// requirement and for a signature the checker supplied, which have no
    /// declaration of their own.
    pub decl: Option<rask_ast::NodeId>,
    /// What it does to its receiver's size, as declared (`@grows`, `@shrinks`).
    pub effect: rask_ast::decl::DeclaredEffects,
    /// Declared `public`. A checker-supplied signature has no declaration and
    /// is callable from anywhere, so it counts as public.
    pub is_public: bool,
    /// Each parameter's declared default, positionally matching `params`.
    /// Empty for a signature with no declaration behind it.
    pub defaults: Vec<Option<rask_ast::expr::Expr>>,
    /// The declaration's doc comment. An error that offers the method quotes
    /// its opening paragraph to say what calling it does (`doc_summary`). `None`
    /// for a signature with no declaration behind it.
    pub doc: Option<String>,
    /// The parameters, by position in `params`, that take a scalar where
    /// they are declared a vector, and fill every lane with it: the stdlib's
    /// `@broadcast("else")` on `Lanes.where` (type.simd/A3). Empty for any
    /// other method.
    pub broadcast: Vec<usize>,
}

/// A doc comment's first paragraph, as an error quotes it: everything up to
/// the first blank line, joined onto one line and single-spaced, without its
/// closing full stops. `None` when there is nothing to say.
///
/// A paragraph and not a line, because doc comments wrap: the first line of
/// one stops in the middle of a sentence. Single-spaced because a diagnostic
/// with a run of spaces in it is refused (`rask_diagnostics::check_prose`),
/// and a program's doc comment mustn't be able to trip that.
pub fn doc_summary(doc: Option<&str>) -> Option<String> {
    let words: Vec<&str> = doc?
        .lines()
        .map(str::trim)
        .skip_while(|l| l.is_empty())
        .take_while(|l| !l.is_empty())
        .flat_map(str::split_whitespace)
        .collect();
    let text = words.join(" ");
    let text = text.trim_end_matches('.').trim_end();
    text.chars().any(char::is_alphanumeric).then(|| text.to_string())
}

#[cfg(test)]
mod doc_summary_tests {
    use super::doc_summary;

    #[test]
    fn first_paragraph_on_one_line_single_spaced_no_full_stop() {
        assert_eq!(doc_summary(Some("\n  Copies  the bytes,\n which allocates.\n\nMore.")).as_deref(), Some("Copies the bytes, which allocates"));
        assert_eq!(doc_summary(Some("Goes on...")).as_deref(), Some("Goes on"));
        assert_eq!(doc_summary(Some(" \n .. ")), None);
        assert_eq!(doc_summary(None), None);
    }
}

/// Where a method came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodOrigin {
    /// Written in the program or the stdlib.
    Declared,
    /// The checker supplied it (EQ1, HA1, ORD1 and the rest) and the backends
    /// answer it structurally: there is no body behind it.
    Structural,
    /// The checker supplied it and wrote its body (`derive.rs`). Runs no code
    /// the program wrote beyond what its fields' own methods run.
    Derived,
}

impl MethodSig {
    /// Whether `Self` appears anywhere in the signature apart from the
    /// receiver: a parameter, the return type, or inside either. Such a method
    /// can't be called through `any` (type.interfaces/TR2): the box has erased
    /// the type `Self` names, so there's no type to return, and no way to know
    /// the argument is the same type as the boxed value.
    pub fn mentions_self(&self) -> bool {
        let is_self = |t: &Type| matches!(t, Type::UnresolvedNamed(n) if n == "Self");
        self.ret.contains(&is_self) || self.params.iter().any(|(t, _)| t.contains(&is_self))
    }
}

impl MethodOrigin {
    /// A call to it is a call: there is a body to run.
    pub fn has_body(self) -> bool {
        self != MethodOrigin::Structural
    }
}

/// How self is passed to a method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfParam {
    None,   // Static method
    Value,  // self (read-only, default)
    Mutate, // mutate self (mutable)
    Take,   // take self (consumed)
}

/// One type parameter and what a call site settled it to.
///
/// The name is the point. Monomorphization has to know which parameter an
/// argument belongs to before it can substitute anything, and a bare positional
/// list can't say: a method's own arguments and its extend header's arrive
/// through different routes and land in one list, so reading them back means
/// guessing where the seam is. Whoever resolved the argument knew the name —
/// carrying it costs a string and removes the guess.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TypeBinding {
    pub param: String,
    pub ty: Type,
}

impl TypeBinding {
    pub fn new(param: impl Into<String>, ty: Type) -> Self {
        Self { param: param.into(), ty }
    }
}

/// What the checker resolved a pattern to, filed under the pattern's id.
/// Later passes read this instead of resolving the pattern's spelling again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternTarget {
    /// A variant of the enum `enum_id`, by its declared name. The scrutinee is
    /// that enum, or a `T or E` with that enum as one branch.
    Variant { enum_id: crate::TypeId, variant: String },
    /// A bare name that binds the value it matches.
    Binding,
    /// A module constant: the arm matches a value equal to it and binds
    /// nothing (type.enums/PM9). The name is the pattern's own spelling.
    Constant,
    /// A type test on a `T or E`: whether the type it names is the error
    /// side (`true`) or the success side, and, when the error side is a
    /// union, which member it names. `member` indexes the union's members in
    /// their canonical order, the order the union type itself keeps.
    ///
    /// A success side that is itself a `T or E` (`f64 or Bad` coming back
    /// from a join as `(f64 or Bad) or JoinError`) holds the leaves of that
    /// result too. `inside` is the test one result down, and then `err` is
    /// `false`: the value has to be on the success side to be in there.
    Side { err: bool, member: Option<usize>, inside: Option<Box<PatternTarget>> },
}
