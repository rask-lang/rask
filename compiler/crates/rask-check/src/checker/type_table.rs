// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Central type registry.

use std::collections::{HashMap, HashSet};

use rask_ast::{NodeId, Span};
use rask_ast::ty::TypeExpr;

use rask_types::{MethodSig, SelfParam, TypeDef};
use super::errors::{KeyFix, TypeError};

use rask_types::{ArrayLen, GenericArg, Type, TypeId, TypeVarId};
use rask_resolve::{PackageId, SymbolId};

/// What keeps a value on its task. See `TypeTable::task_bound`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskBound {
    LocalBox,
    Link,
    /// Only ever answered by `side_bound` and `holds_rack`.
    Rack,
    /// Only ever answered by `holds_view`.
    View,
    /// A struct, enum or interface declared `@local` (mem.resources/RL1,
    /// type.interfaces/TR17).
    Marked(TypeId),
}

/// Which question `task_bound_inner` answers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundMode {
    /// May it go to another task: links and `Local` boxes, not racks.
    Task,
    /// May a borrowing task and the code beside it both name it: racks too.
    Side,
    /// Does storing it record a link with a rack.
    Store,
    /// Does it hold a rack.
    Racks,
    /// Does it hold a rack, or an `any` box whose value may.
    Cut,
    /// Does it hold a `Local` box.
    LocalBoxes,
    /// Does it hold a `[T]`.
    Views,
    /// Can it hold something that points into a frame: a closure, a
    /// sequence, a link, an `any` box, or a type not known here.
    Frames,
}

/// MN3/XC3: an `T implements Interface` block, as the conformance table remembers
/// it. Auto-derive records no site at all, so having one means it was written.
///
/// `from_stdlib` is what XC3 turns on. It has to be the *first* registration's,
/// not the pass currently running: a program overriding a stdlib type's
/// `Displayable` was reported as a same-package duplicate when the guard read
/// the current pass's mode instead.
#[derive(Debug, Clone)]
pub(super) struct ConformanceSite {
    pub span: Span,
    pub decl: NodeId,
    pub from_stdlib: bool,
    /// XC4: the package whose source this block is in. `None` for the stdlib,
    /// for a single-file program, and for anything the compiler generated —
    /// all cases where there is no package to compare.
    pub package: Option<String>,
}

/// std.encoding/E12b: a type that decodes through its own `decode`. The
/// decoders read the wire type, decode that the normal way, and hand the result
/// to the type's `decode`; a rejection becomes a decode error.
#[derive(Debug, Clone)]
pub struct CustomDecode {
    /// What `decode` takes: the type the input is read as first. Itself
    /// `Decode`, possibly a custom one.
    pub wire: Type,
    /// What it rejects with. Any `Error`, so a rejection has a message.
    pub err: Type,
    /// The `decode` method's declaration.
    pub decl: NodeId,
}

/// std.encoding/E12b: a type that writes itself out through its own `encode`.
/// An encoder calls it for the value and writes what comes back, `wire`, the
/// normal way (which may be another type's own `encode`).
#[derive(Debug, Clone)]
pub struct CustomEncode {
    /// What `encode` returns: the type that is written in its place.
    pub wire: Type,
    /// The `encode` method's declaration.
    pub decl: NodeId,
}

/// Which of a type's two wire methods a rule is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireHook {
    Decode,
    Encode,
}

impl WireHook {
    pub fn method(self) -> &'static str {
        match self {
            WireHook::Decode => "decode",
            WireHook::Encode => "encode",
        }
    }
}

/// Which interface a conformance is to.
///
/// A name isn't enough: a program's `interface Writer` and the stdlib's are two
/// interfaces, and `Buffer implements Writer` is a claim about the stdlib's
/// only (#1329). An interface the compiler provides without a declaration has
/// nothing but its name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum InterfaceIdent {
    Declared(TypeId),
    Builtin(String),
}

/// GT2/GT3: what a conformance is filed under — the interface, and how its
/// parameters were applied (`Mul<f64>` and `Mul<Meters>` are two).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConformanceKey {
    pub iface: InterfaceIdent,
    /// Defaults filled in and `Self` replaced by the conforming type's name.
    pub applied: TypeExpr,
}

/// XC1: who a type belongs to.
///
/// The rule is "only the package that declares `T` may declare these six
/// conformances for it", and a builtin has a declarer too — the standard
/// library. Treating "no package" as "nothing to check" is what let a plain
/// program give `Vec<i64>` its own `Hashable` and have every `Map` and `Set`
/// keyed on it start missing entries, which is the exact hazard the rule
/// exists to stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TypeOwner {
    /// The standard library, including every builtin.
    Stdlib,
    /// A package in this build.
    Package(String),
    /// The program itself, where there is no package to name — a single file.
    Program,
}

impl TypeOwner {
    /// How an error names it: "package `geo`".
    pub(super) fn describe(&self) -> String {
        match self {
            TypeOwner::Stdlib => "the standard library".to_string(),
            TypeOwner::Package(p) => format!("package `{p}`"),
            TypeOwner::Program => "this program".to_string(),
        }
    }
}

/// GT7: one method of one conformance to a generic interface.
#[derive(Debug, Clone)]
pub struct ConformanceMethod {
    /// The conformance's interface arguments as the header writes them
    /// (defaults and `Self` filled in).
    pub written: Vec<TypeExpr>,
    /// The same, resolved once every type is registered, in terms of the
    /// type's own parameters: `[T]` for `Boxed<T> implements Render<T>`.
    pub args: Vec<Type>,
    /// The method's parameter types, which is what a direct call picks by.
    pub params: Vec<Type>,
    /// The `implements` block.
    pub decl: rask_ast::NodeId,
    /// The name it's filed under, when the type has more than one
    /// conformance of the interface supplying this method.
    pub filed: Option<String>,
}

/// Whose aliases a reader sees: a stdlib file's (its private ones, then the
/// stdlib's public ones), or a package's.
#[derive(Clone, Copy)]
enum AliasReader {
    Stdlib(Option<u16>),
    Package(Option<PackageId>),
}

/// A transparent alias: what it stands for, and the type parameters that is
/// written in when it is generic.
#[derive(Debug, Clone)]
pub struct Alias {
    pub params: Vec<String>,
    pub target: TypeExpr,
    /// The declaration's symbol, so a use can name which alias it wrote.
    pub symbol: SymbolId,
}

/// What `TypeTable::inherited_clone` found: the box's interface `own`, its
/// box as declared (`any Sub<U>`), the `parent` that declares the `clone`,
/// and what that `clone` returns.
#[derive(Debug, Clone, PartialEq)]
pub struct InheritedClone {
    pub own: String,
    pub own_box: String,
    pub parent: String,
    pub returns: String,
    /// The inherited `clone` returns `Self`, which a box has erased (TR2).
    pub returns_self: bool,
}

/// What a written type name named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WrittenType {
    /// A declared struct, enum, union or interface.
    Decl(TypeId),
    /// A `type` alias, by its symbol: aliases have no `TypeId`.
    Alias(SymbolId),
}

/// `TypeTable::written_at`'s store: written to through `&TypeTable`, since
/// type resolution only borrows the table, and shared across threads with it.
#[derive(Debug, Default)]
struct WrittenLog(std::sync::Mutex<HashMap<Span, WrittenType>>);

impl Clone for WrittenLog {
    fn clone(&self) -> Self {
        WrittenLog(std::sync::Mutex::new(self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()))
    }
}

/// Central registry of all types in the program.
#[derive(Debug, Default, Clone)]
pub struct TypeTable {
    /// The machine this compilation is for. Every later stage reads it from
    /// here: layout's pointer width, the C scalar names, what `usize` holds.
    target: rask_ast::Target,
    /// Each interface's methods that come with a body (TD2). Desugar copies
    /// those into every conformer, so by the time a type declares the
    /// interface it has them; a type that doesn't declare it never needs them.
    pub(super) interface_defaults: HashMap<TypeId, std::collections::HashSet<String>>,
    /// A method name that two `extend` blocks with different headers both
    /// declare on one type → the names the later blocks' methods are filed
    /// under (`extend Sequence<string>` and `extend Sequence<StringSlice>`
    /// each have a `join`).
    pub(super) filed_methods: HashMap<(TypeId, String), Vec<String>>,
    /// GT7: each method a conformance to a generic interface supplies, by
    /// (type, method as written), in declaration order. A type with two of
    /// one interface gets each filed under a name of its own.
    pub conformance_methods: HashMap<(TypeId, String), Vec<ConformanceMethod>>,
    /// User-defined types indexed by TypeId.
    pub(super) types: Vec<TypeDef>,
    /// Name to TypeId mapping, as seen from program code.
    pub(super) type_names: HashMap<String, TypeId>,
    /// Name to TypeId mapping, as seen from stdlib code.
    ///
    /// A program may declare `struct Headers` over the stdlib's, and its own
    /// type wins — but only for *its* references. The stdlib's body still has
    /// to mean the stdlib's `Headers`. One flat map can't say that: the second
    /// registration overwrites the first, and the name then resolves to
    /// whichever declaration happened to come last (#515).
    ///
    /// Both types exist either way; this is only about which one a name means
    /// where. `type_method_decls` already binds methods by TypeId for the same
    /// reason.
    pub(super) stdlib_type_names: HashMap<String, TypeId>,
    /// Every type the stdlib declares, by identity.
    stdlib_decls: HashSet<TypeId>,
    /// The stdlib file being read, by file id, while `stdlib_mode` is on.
    pub(crate) stdlib_file: Option<u16>,
    /// Each stdlib file's private type names, known before any is
    /// registered, and the names more than one stdlib file declares.
    stdlib_private: HashMap<u16, HashSet<String>>,
    stdlib_repeated: HashSet<String>,
    /// Each stdlib file's private types by name. Its own code reads these
    /// first, so http.rk's private `Target` is not build.rk's public one
    /// (#2944).
    stdlib_file_types: HashMap<u16, HashMap<String, TypeId>>,
    /// The stdlib file each stdlib type was declared in.
    stdlib_type_file: HashMap<TypeId, u16>,
    /// What each written type name named, by where it is written: the
    /// navigation tools' (tool.navigate) only way from a type's spelling back
    /// to its declaration, since a `TypeExpr` has no node id.
    written_at: WrittenLog,
    /// Types whose name another type in the build already has: a second
    /// program type of a name, or one sharing a stdlib type's.
    ///
    /// The declaration keeps the name the source wrote. Symbols and the
    /// name-keyed tables after the checker go by `type_name`, which for these
    /// is the name plus the id (`ParseError#57`; `#` is in no identifier), so
    /// two types called `ParseError` don't share one `ParseError_message`
    /// (#1333).
    pub(super) own_symbols: HashSet<TypeId>,
    /// Whether registrations and lookups are on behalf of stdlib code.
    /// Mirrors the resolver's flag of the same name.
    pub(crate) stdlib_mode: bool,
    /// The package whose code registrations and lookups are on behalf of,
    /// when not the stdlib's. `None` outside a package build, and between
    /// declarations: then a name means what `type_names` says.
    pub(crate) package: Option<PackageId>,
    /// Each package's own types, by the names it declared them with. Two
    /// packages may each declare a `Cat`; this is where each finds its own.
    package_types: HashMap<PackageId, HashMap<String, TypeId>>,
    /// The package that declared each program type, in a package build.
    type_package: HashMap<TypeId, PackageId>,
    /// What each package's imports bind (`ResolvedProgram::package_imports`):
    /// how `Cat` under `import libpkg.Cat`, and `libpkg.Cat`, find the
    /// dependency's type.
    package_imports: HashMap<PackageId, rask_resolve::PackageImports>,
    /// Each source file's package (`ResolvedProgram::file_packages`): a
    /// written name is read the way the code in that file reads it.
    file_packages: HashMap<u16, PackageId>,
    /// Each annotation's type (type.annotations/AN6), against the
    /// declaration that registered it: what `Attr::declared` names.
    annotations: HashMap<TypeId, NodeId>,
    /// How the root's imports spell each dependency, for messages
    /// (`ResolvedProgram::dependency_paths`).
    dependency_paths: HashMap<PackageId, String>,
    /// Each package's transparent aliases, its imports' and the stdlib's,
    /// by name. A package with none of its own reads `stdlib_aliases`.
    package_aliases: HashMap<PackageId, HashMap<String, Alias>>,
    /// Built-in type names mapped to Type.
    pub(super) builtins: HashMap<String, Type>,
    /// Aliases that were rejected as part of a cycle (E0395). The name still
    /// exists as far as the program can tell, so a use of it is `Error`
    /// rather than an unknown type: the cycle is the one thing to report.
    cyclic_aliases: HashSet<String>,
    /// Type alias name → target, as program code reads them: the program's
    /// own aliases and imports, then the stdlib's.
    type_aliases: HashMap<String, Alias>,
    /// The stdlib's aliases alone, which is all stdlib code sees. A program's
    /// `import time.Duration as Span` is not the prelude's `Span` (#1479).
    stdlib_aliases: HashMap<String, Alias>,
    /// Each stdlib file's private aliases. Only that file's code reads
    /// them: hex.rk's private `Port` is no type of base64.rk's or of a
    /// program's (#2944).
    stdlib_file_aliases: HashMap<u16, HashMap<String, Alias>>,
    /// Each stdlib file's private integer consts, by name, for array
    /// lengths read in that file.
    stdlib_file_const_ints: HashMap<(u16, String), i128>,
    /// Type parameters in scope right now, outermost first: the enclosing
    /// type's or `extend` block's, then the function's own.
    ///
    /// A parameter has to win over a type of the same name, or
    /// `struct Holder<Output>` silently means the stdlib's `os.Output` and
    /// every use of the field is a mismatch against a type nobody wrote (#915).
    /// Scoped rather than global: `Output` is a parameter inside that
    /// declaration and the stdlib type everywhere else. A stack, because a
    /// method sees its owner's parameters as well as its own; replacing them
    /// dropped `Output` out of `Holder`'s own methods (#1487).
    pub(super) type_param_scope: Vec<ScopedTypeParam>,
    /// Module-level `const` names whose value folds to an integer (`const W
    /// = 4`, `const TWICE = W * 2`, `const NEG = -1`), mapped to that value.
    /// Array lengths read it before any declared type is parsed (#906);
    /// vector lane indexes read it to catch an out-of-range one. By the
    /// package that declares it (`None` for the stdlib's), since two
    /// packages' `LIMIT` are two consts; and by declaration, for code that
    /// knows which one it reads.
    pub(super) const_ints: HashMap<(Option<PackageId>, String), i128>,
    pub(super) const_ints_by_decl: HashMap<NodeId, i128>,
    /// TypeId for the builtin Option<T> enum.
    pub(super) option_type_id: Option<TypeId>,
    /// TypeId for the builtin Result<T, E> enum.
    pub(super) result_type_id: Option<TypeId>,
    /// The declarations the compiler needs by identity, filed as they register.
    lang: HashMap<rask_types::LangItem, TypeId>,
    /// Every stdlib module the program imports, by the name it was bound
    /// to: `time` → `time`, and for `import time as tm`, `tm` → `time`.
    module_imports: HashMap<String, String>,
    /// Field names of a struct-shaped enum variant, keyed by
    /// `(enum TypeId, variant name)` and in declaration order.
    ///
    /// `TypeDef::Enum` keeps payload types positionally, which is all a tuple
    /// variant needs. A struct variant's pattern names its fields
    /// (`Outer.Named { code, kind }`), so matching them to types needs the names
    /// too — without them the checker gave every field a fresh variable and
    /// `let x: i64 = kind` type-checked (#809).
    /// AST declarations contributing methods to each type: the `struct`/`enum`
    /// itself plus every `extend` block bound to it.
    ///
    /// Two types can share a name — a program type shadows a stdlib one — and
    /// then `type_names` only remembers the winner. Monomorphization needs the
    /// loser's methods too, and a mangled `Type_method` string can't tell them
    /// apart. Binding happens here, where the TypeId is still known.
    pub(super) type_method_decls: HashMap<TypeId, Vec<NodeId>>,
    /// V1, V2, V5: methods a caller may not see from everywhere, by the name
    /// they're filed under. A public method, or one in a conformance block,
    /// has no entry.
    pub(super) method_access: HashMap<(TypeId, String), super::visibility::MethodAccess>,
    /// G1: declared/derived interface conformances (nominal). TypeId → the interfaces
    /// the type conforms to, from `T implements Interface` and auto-derive.
    pub(super) conformances: HashMap<TypeId, std::collections::HashSet<ConformanceKey>>,
    /// std.encoding/E12b: the types that write their own `Decode`, each with
    /// what its `decode` reads and what it can reject with.
    pub(super) custom_decodes: HashMap<TypeId, CustomDecode>,
    /// The same for writing out: the types with their own `encode`.
    pub(super) custom_encodes: HashMap<TypeId, CustomEncode>,
    /// AT2/AT8: `(type, applied interface) → associated type → what it answers with`.
    pub(super) assoc_bindings: HashMap<(TypeId, ConformanceKey), HashMap<String, Type>>,
    /// MN3/XC3: where each conformance was written, so a collision between two
    /// of them is reported once, on the later one.
    pub(super) conformance_spans: HashMap<(TypeId, ConformanceKey), Vec<ConformanceSite>>,
    /// CC1/CC2: conditional-conformance conditions. (TypeId, interface) → the
    /// `where` bounds (type-param name → required interface names) that must hold
    /// for the conformance, checked per instantiation.
    pub(super) conformance_conditions: HashMap<(TypeId, InterfaceIdent), Vec<(String, Vec<TypeExpr>)>>,
    /// The header a conformance was declared on, when it names a concrete
    /// argument: `Pair<string> implements Marker` holds for `Pair<string>`
    /// only. (patterns as written, the header's own parameter names.)
    pub(super) conformance_headers: HashMap<(TypeId, ConformanceKey), Vec<(Vec<TypeExpr>, Vec<String>)>>,
    /// XC4/XC5: which package's `extend` block each method on a type came from,
    /// and which block that was. `(TypeId, method name) → [(package, impl decl)]`.
    ///
    /// One type can end up holding two `label`s, from two packages, and they are
    /// indistinguishable by signature — that is the whole point of the
    /// collision. This says which is which, so a call from `liba` reaches
    /// `liba`'s body and monomorphization emits both instead of one winning.
    pub(super) impl_method_packages:
        HashMap<(TypeId, String), Vec<(String, NodeId)>>,
    /// XC3: `(type, applied interface)` pairs with more than one written
    /// declaration. Empty in every program that doesn't have a collision, which
    /// is nearly all of them — the use-site check reads this first and does
    /// nothing when it's empty.
    pub(super) ambiguous_conformances: std::collections::HashSet<(TypeId, ConformanceKey)>,
    /// MN2 across the stdlib boundary: each method a stdlib block gives a
    /// type, with the interface the block conforms to (`None` for a plain
    /// `extend`). A program conformance writing one of these is E0806.
    pub(super) stdlib_block_methods: HashMap<(TypeId, String), Option<InterfaceIdent>>,
    /// XC1: who declares each type. Anything unrecorded is a builtin, and
    /// builtins are the stdlib's.
    pub(super) declared_by: HashMap<TypeId, TypeOwner>,
    /// XC1: where each type was declared. The span's file id says which package
    /// wrote it, which is how a conformance block knows whether it owns the
    /// type it's extending.
    pub(super) declared_at: HashMap<TypeId, Span>,
    /// Each struct, enum and union that has a layout (`sizes.rs`). Sizes come
    /// from the layout, so the copy rule, `reflect.size_of` and codegen read
    /// one number.
    pub(crate) layout_types: std::collections::HashSet<TypeId>,
    /// The type each struct, enum, union and nominal type declaration
    /// registered. What a later pass holding the declaration reads, so it
    /// never has to find the type again by its name.
    declared_types: HashMap<NodeId, TypeId>,
    /// Stdlib generics declared empty because the runtime holds the value.
    pub(crate) layout_stand_ins: std::collections::HashSet<TypeId>,
    /// Types rejected for holding themselves inline (E0890). No size
    /// satisfies them, so layout answers a placeholder word instead of
    /// walking fields that never settle (#1973).
    pub(crate) sizeless: std::collections::HashSet<TypeId>,
    /// Whether every declared type is in and every recursive one marked
    /// `sizeless`. Until then a size is a guess at a half-built table, so the
    /// value size check on a written type waits (`too_large`).
    pub(crate) declarations_settled: bool,
    /// The bounds a generic struct or enum declares on its parameters, in
    /// declaration order: `struct Holder<T: Named>` → `[("T", [Named])]`.
    /// Every method of the type may assume them (#1364).
    pub(super) declared_param_bounds: HashMap<TypeId, Vec<(String, Vec<rask_ast::ty::TypeExpr>)>>,
    /// OR1: the conformances, read the other way round — applied interface
    /// (`Mul<Duration>`) → the types that answer it.
    ///
    /// `3 * duration` asks "which type forms this pair with `Duration`", which
    /// the by-`Self` table can only answer by walking every entry. One insert
    /// here on the way in makes it a lookup.
    pub(super) conformers_by_pair: HashMap<ConformanceKey, Vec<TypeId>>,
    /// OR12: conformance methods declared `@builtin` — the pair's types are
    /// written in the stdlib and the arithmetic is the compiler's, so there is
    /// no body to call. Keyed `(type, filed method name)`.
    pub(super) builtin_methods: std::collections::HashSet<(TypeId, String)>,
    /// OR6: the `TypeDef::Primitive` standing in for each primitive, so a
    /// conformance written against one has a `TypeId` to be filed under.
    ///
    /// Deliberately not `type_names`: a name that resolves there becomes
    /// `Type::Named(id)` in a signature, and `f64` has to stay `Type::F64`.
    pub(super) primitive_ids: HashMap<String, TypeId>,
    /// type.simd/R1: the stand-in the stdlib's `extend Lanes<T, N>` blocks
    /// file their methods under. A vector's type is `Type::SimdVector`, never
    /// a `Named`, so this is reached only through `lanes_methods`. Kept out of
    /// `primitive_ids` so a program's own `extend Lanes` isn't taken by it.
    lanes_id: Option<TypeId>,
    /// OC1: the types whose written `eq` cancelled a derived `hash` or
    /// `compare`, so a use of the missing one can say why (OC2).
    pub(super) eq_cancels: HashMap<TypeId, EqCancels>,
}

/// OC1: what a type's written `eq` took away. An entry exists only where the
/// fields would have given the type that method.
#[derive(Debug, Clone)]
pub struct EqCancels {
    /// The written `eq`.
    pub eq_at: rask_ast::Span,
    /// Each cancelled method, with the stdlib interface that requires it.
    /// A use of any method that interface declares (`<` reads `lt`, which
    /// Comparable declares over `compare`) was cancelled with it.
    pub cancelled: Vec<(TypeId, &'static str)>,
}

impl TypeTable {
    pub fn new(target: rask_ast::Target) -> Self {
        let mut table = Self {
            target,
            types: Vec::new(),
            type_names: HashMap::new(),
            stdlib_type_names: HashMap::new(),
            stdlib_decls: HashSet::new(),
            stdlib_file: None,
            stdlib_private: HashMap::new(),
            stdlib_repeated: HashSet::new(),
            stdlib_file_types: HashMap::new(),
            stdlib_type_file: HashMap::new(),
            written_at: Default::default(),
            own_symbols: HashSet::new(),
            stdlib_mode: false,
            package: None,
            package_types: HashMap::new(),
            type_package: HashMap::new(),
            package_imports: HashMap::new(),
            file_packages: HashMap::new(),
            annotations: HashMap::new(),
            dependency_paths: HashMap::new(),
            package_aliases: HashMap::new(),
            builtins: HashMap::new(),
            cyclic_aliases: HashSet::new(),
            type_aliases: HashMap::new(),
            stdlib_aliases: HashMap::new(),
            stdlib_file_aliases: HashMap::new(),
            stdlib_file_const_ints: HashMap::new(),
            type_param_scope: Vec::new(),
            const_ints: HashMap::new(),
            const_ints_by_decl: HashMap::new(),
            option_type_id: None,
            result_type_id: None,
            lang: HashMap::new(),
            module_imports: HashMap::new(),
            type_method_decls: HashMap::new(),
            method_access: HashMap::new(),
            conformances: HashMap::new(),
            custom_decodes: HashMap::new(),
            custom_encodes: HashMap::new(),
            assoc_bindings: HashMap::new(),
            conformance_spans: HashMap::new(),
            conformance_conditions: HashMap::new(),
            conformance_headers: HashMap::new(),
            declared_at: HashMap::new(),
            layout_types: std::collections::HashSet::new(),
            declared_types: HashMap::new(),
            layout_stand_ins: std::collections::HashSet::new(),
            sizeless: std::collections::HashSet::new(),
            declarations_settled: false,
            declared_param_bounds: HashMap::new(),
            declared_by: HashMap::new(),
            ambiguous_conformances: std::collections::HashSet::new(),
            stdlib_block_methods: HashMap::new(),
            impl_method_packages: HashMap::new(),
            primitive_ids: HashMap::new(),
            lanes_id: None,
            filed_methods: HashMap::new(),
            interface_defaults: HashMap::new(),
            conformance_methods: HashMap::new(),
            builtin_methods: std::collections::HashSet::new(),
            conformers_by_pair: HashMap::new(),
            eq_cancels: HashMap::new(),
        };
        table.register_builtins();
        table
    }

    fn register_builtins(&mut self) {
        self.builtins.insert("i8".to_string(), Type::I8);
        self.builtins.insert("i16".to_string(), Type::I16);
        self.builtins.insert("i32".to_string(), Type::I32);
        self.builtins.insert("i64".to_string(), Type::I64);
        self.builtins.insert("u8".to_string(), Type::U8);
        self.builtins.insert("u16".to_string(), Type::U16);
        self.builtins.insert("u32".to_string(), Type::U32);
        self.builtins.insert("u64".to_string(), Type::U64);
        self.builtins.insert("i128".to_string(), Type::I128);
        self.builtins.insert("u128".to_string(), Type::U128);
        self.builtins.insert("f32".to_string(), Type::F32);
        self.builtins.insert("f64".to_string(), Type::F64);
        self.builtins.insert("bool".to_string(), Type::Bool);
        self.builtins.insert("char".to_string(), Type::Char);
        self.builtins.insert("string".to_string(), Type::String);
        self.builtins.insert("bytes".to_string(), Type::Bytes);
        self.builtins.insert("()".to_string(), Type::Unit);
        self.builtins.insert("void".to_string(), Type::Unit);
        self.builtins.insert("none".to_string(), Type::None);
        self.builtins.insert("isize".to_string(), Type::Isize);
        self.builtins.insert("usize".to_string(), Type::Usize);

        // The C scalar names an `import c` header translates to. Until these
        // were here none of them was a type, so `*i64` passed for a `const int
        // *` and the C side read a 64-bit buffer as 32-bit ints (#947).
        for name in rask_ast::target::C_SCALARS {
            let spelling = self.target.c_type_spelling(name)
                .expect("C_SCALARS and c_type_spelling must agree");
            let ty = self
                .builtins
                .get(spelling)
                .cloned()
                .expect("a c_* type resolves to a primitive spelling");
            self.builtins.insert((*name).to_string(), ty);
        }

        // OR6: one entry per primitive, so a conformance written against one
        // has a `TypeId` to be filed under and the methods it brings have
        // somewhere to live.
        for name in PRIMITIVE_CONFORMANCE_TARGETS {
            // Straight into the table, deliberately skipping `register_type`:
            // the name maps are what turn a spelling into `Type::Named`, and
            // `string` going through them made `string.from_utf8(…)` resolve
            // against an entry with no methods on it.
            let id = TypeId(self.types.len() as u32);
            self.types.push(TypeDef::Primitive {
                name: (*name).to_string(),
                methods: Vec::new(),
            });
            self.primitive_ids.insert((*name).to_string(), id);
        }
        let id = TypeId(self.types.len() as u32);
        self.types.push(TypeDef::Primitive { name: LANES.to_string(), methods: Vec::new() });
        self.lanes_id = Some(id);

        let option_id = self.register_type(TypeDef::Enum {
            name: "Option".to_string(),
            type_params: vec!["T".to_string()],
            comptime_params: Vec::new(),
            variants: vec![
                ("Some".to_string(), vec![Type::Var(TypeVarId(0))]),
                ("None".to_string(), vec![]),
            ],
            methods: vec![],
            is_transitive_resource: false,
            copies: false,
            no_encode: false,
            no_decode: false,
            attrs: Vec::new(),
            backing: None,
            variant_decls: vec![rask_types::VariantDecl::synthesized(1), rask_types::VariantDecl::synthesized(0)],
        });
        self.option_type_id = Some(option_id);

        let result_id = self.register_type(TypeDef::Enum {
            name: "Result".to_string(),
            type_params: vec!["T".to_string(), "E".to_string()],
            comptime_params: Vec::new(),
            variants: vec![
                ("Ok".to_string(), vec![Type::Var(TypeVarId(0))]),
                ("Err".to_string(), vec![Type::Var(TypeVarId(1))]),
            ],
            methods: vec![],
            is_transitive_resource: false,
            copies: false,
            no_encode: false,
            no_decode: false,
            attrs: Vec::new(),
            backing: None,
            variant_decls: vec![rask_types::VariantDecl::synthesized(1), rask_types::VariantDecl::synthesized(1)],
        });
        self.result_type_id = Some(result_id);

        // Comparison result (ORD1) plus atomic memory orderings share one enum,
        // matching the resolver and interpreter registrations. Without a real
        // TypeDef entry, a user-written `Ordering` annotation is rejected as an
        // unknown type even though the name resolves.
        let ordering = self.register_type(TypeDef::Enum {
            name: "Ordering".to_string(),
            type_params: vec![],
            comptime_params: Vec::new(),
            variants: rask_stdlib::ORDERING_VARIANTS
                .iter()
                .map(|v| (v.to_string(), vec![]))
                .collect(),
            methods: vec![],
            is_transitive_resource: false,
            copies: false,
            no_encode: false,
            no_decode: false,
            attrs: Vec::new(),
            backing: None,
            variant_decls: rask_stdlib::ORDERING_VARIANTS.iter().map(|_| rask_types::VariantDecl::synthesized(0)).collect(),
        });
        self.layout_types.insert(ordering);
        self.lang.insert(rask_types::LangItem::Ordering, ordering);
    }

    /// Register a user-defined type.
    ///
    /// If the type is `Option` or `Result` (already registered as builtins),
    /// merge methods into the existing builtin entry instead of creating a
    /// duplicate. This keeps `T?` / `T or E` sugar unifying cleanly with
    /// explicit `Option<T>` / `Result<T, E>` from stdlib source.
    pub fn register_type(&mut self, def: TypeDef) -> TypeId {
        let name = match &def {
            TypeDef::Struct { name, .. } => name.clone(),
            TypeDef::Enum { name, .. } => name.clone(),
            TypeDef::Interface { name, .. } => name.clone(),
            TypeDef::Union { name, .. } => name.clone(),
            TypeDef::NominalAlias { name, .. } => name.clone(),
            TypeDef::Primitive { name, .. } => name.clone(),
        };

        // Option/Result have fixed builtin TypeIds. Redeclaration from stdlib
        // (e.g., `enum Option<T> { ... }` in option.rk) must merge methods
        // into the existing entry rather than duplicating it, so `T?` sugar
        // and `Option<T>` resolve to the same TypeId.
        //
        // Match on the base name (strip generic params) since the parser
        // stores names with their generic signature (e.g. "Option<T>").
        let base_name = name.as_str();
        let builtin_id = match base_name {
            "Option" => self.option_type_id,
            "Result" => self.result_type_id,
            _ => None,
        };
        if let Some(existing_id) = builtin_id {
            if let TypeDef::Enum { methods: new_methods, .. } = def {
                if let Some(TypeDef::Enum { methods, .. }) = self.types.get_mut(existing_id.0 as usize) {
                    methods.extend(new_methods);
                }
            }
            return existing_id;
        }

        let id = TypeId(self.types.len() as u32);
        if self.stdlib_mode {
            // `@lang(…)`: one of the declarations the compiler relies on.
            if def.attrs().iter().any(|a| a.is("lang")) {
                let item = def
                    .lang_item()
                    .unwrap_or_else(|| panic!("`@lang` on `{name}` names no lang item"));
                let previous = self.lang.insert(item, id);
                assert!(previous.is_none(), "two stdlib declarations claim {item:?}");
            }
            self.stdlib_decls.insert(id);
            let file = self.stdlib_file;
            if let Some(file) = file {
                self.stdlib_type_file.insert(id, file);
            }
            let private = file.is_some_and(|f| self.stdlib_private.get(&f).is_some_and(|names| names.contains(&name)));
            if private {
                // Its own file reads it by name. Elsewhere it goes by its
                // symbol when another stdlib file declares the name too.
                self.stdlib_file_types.entry(file.unwrap()).or_default().insert(name.clone(), id);
                if self.stdlib_repeated.contains(&name) {
                    self.own_symbols.insert(id);
                    let symbol = Self::symbol_of(&name, id);
                    self.stdlib_type_names.insert(symbol.clone(), id);
                    self.type_names.insert(symbol, id);
                    self.types.push(def);
                    return id;
                }
            }
            // Stdlib code always means this one.
            self.stdlib_type_names.insert(name.clone(), id);
            // Program code means it too, unless the program declares its
            // own. Registering stdlib first and not overwriting later is
            // what makes a program type shadow rather than collide.
            self.type_names.entry(name).or_insert(id);
        } else if let Some(pkg) = self.package {
            // A package's code reaches it by what it wrote, through
            // `package_types`. Anything minted from the table names it by its
            // def name, which has to be unique across the build: a second
            // program type of the name, or one sharing a stdlib type's, gets
            // its symbol (`Cat#57`). The first program type of a name also
            // answers to it between declarations, unless the name is a stdlib
            // type's or the built-in `Heap`: the root program reads this
            // table, and found a dependency's `struct Heap<T>` for its own
            // `Heap<i64>` (#2945).
            let other_program = self.type_names.get(&name).is_some_and(|o| !self.stdlib_decls.contains(o));
            let shadows = self.shadows_stdlib_type(&name, &def);
            if other_program || shadows {
                self.own_symbols.insert(id);
                self.type_names.insert(Self::symbol_of(&name, id), id);
            }
            if !other_program && !shadows {
                self.type_names.insert(name.clone(), id);
            }
            self.package_types.entry(pkg).or_default().insert(name, id);
            self.type_package.insert(id, pkg);
        } else {
            // Program code reaches it by what it wrote; anything minted from
            // the table names it by its symbol.
            self.type_names.insert(name.clone(), id);
            if self.shadows_stdlib_type(&name, &def) {
                self.own_symbols.insert(id);
                self.type_names.insert(Self::symbol_of(&name, id), id);
            }
        }
        self.types.push(def);
        id
    }

    /// Take in which type names each stdlib file keeps private, before
    /// the stdlib's declarations are registered.
    pub(super) fn set_stdlib_visibility(&mut self, private: HashMap<u16, HashSet<String>>, repeated: HashSet<String>) {
        self.stdlib_private = private;
        self.stdlib_repeated = repeated;
    }

    /// Does a program declaration of `name` share it with a stdlib type?
    ///
    /// The built-in `Heap` counts: it has no declaration, and every pass
    /// after the checker knows it by the name alone (`Type::heap_payload`).
    /// A package's `struct Heap<T>` left holding the name was what those
    /// passes found for the program's own `Heap<i64>` (#2945).
    fn shadows_stdlib_type(&self, name: &str, def: &TypeDef) -> bool {
        !matches!(def, TypeDef::Primitive { .. })
            && (self.stdlib_type_names.contains_key(name) || name == "Heap")
    }

    /// Hand each written name back to the stdlib once checking is done
    /// (`TypedProgram::attach_derived`). From there on `ParseError` is the
    /// stdlib's to every pass, the same as inside the stdlib's bodies, and
    /// the program's type is `ParseError#57`.
    pub(super) fn release_written_names(&mut self) {
        for id in &self.own_symbols {
            let written = self.written_type_name(*id);
            match self.stdlib_type_names.get(&written) {
                Some(std) => {
                    self.type_names.insert(written, *std);
                }
                None if written == "Heap" => {
                    self.type_names.remove(&written);
                }
                None => {}
            }
        }
    }

    /// Written name → symbol, for each type whose name another type in the
    /// build already has. The playground interpreter keys types by name and
    /// rewrites its copy of the program with this (#2344).
    pub fn shadowing_symbols(&self) -> HashMap<String, String> {
        self.own_symbols.iter().map(|id| (self.written_type_name(*id), self.type_name(*id))).collect()
    }

    /// `name` with the id that tells it apart from another type of the name.
    fn symbol_of(name: &str, id: TypeId) -> String {
        format!("{name}#{}", id.0)
    }

    /// `time.Duration`: the type a stdlib module exports under `name`.
    /// `module` is the spelling the program used, so `tm.Duration` under
    /// `import time as tm` is the same type.
    ///
    /// The module says whose declaration is meant, so this never answers with
    /// the program's type. Dropping the module and looking the bare name up
    /// did, whenever the program declared a `Duration` of its own (#1470).
    pub fn module_type_id(&self, module: &str, name: &str) -> Option<TypeId> {
        let module = self.module_named(module)?;
        if !rask_stdlib::modules::exports_type(module, name) {
            return None;
        }
        self.stdlib_type_names.get(name).copied()
    }

    /// The stdlib module a spelling names: the module's own name, or what an
    /// `import m as alias` bound. A package the code imports under the name
    /// is that package, not the module: a dependency called `csv` hides the
    /// stdlib's `csv` from the code that imports it (#2889).
    pub fn module_named<'a>(&'a self, spelled: &'a str) -> Option<&'a str> {
        if self.names_package(spelled) {
            return None;
        }
        if rask_stdlib::modules::is_module(spelled) {
            return Some(spelled);
        }
        self.module_imports.get(spelled).map(String::as_str)
    }

    /// `name` without the stdlib module it is qualified by: `http.Response`
    /// is `Response`. A head that isn't a module here (a package, an enum's
    /// `Shape.Circle`) stays.
    pub fn strip_module<'a>(&self, name: &'a str) -> &'a str {
        match name.split_once('.') {
            Some((head, tail)) if self.module_named(head).is_some() => tail,
            _ => name,
        }
    }

    /// The stdlib module the program imported under `bound`.
    pub fn imported_module(&self, bound: &str) -> Option<&str> {
        self.module_imports.get(bound).map(String::as_str)
    }

    /// Record `import m`, or `import m as alias`.
    pub(super) fn register_module_import(&mut self, bound: String, module: String) {
        self.module_imports.insert(bound, module);
    }

    /// `io.IoError` where the program imports `io`. A module it doesn't
    /// import names nothing here, even one the stdlib has.
    fn imported_module_type_id(&self, bound: &str, name: &str) -> Option<TypeId> {
        let module = self.imported_module(bound)?;
        if !rask_stdlib::modules::exports_type(module, name) {
            return None;
        }
        self.stdlib_type_names.get(name).copied()
    }

    /// The stdlib's type of this name, when the program declares its own.
    fn shadowed_stdlib_type(&self, name: &str) -> Option<TypeId> {
        let std = *self.stdlib_type_names.get(name)?;
        (self.type_names.get(name) != Some(&std)).then_some(std)
    }

    /// The name map to consult first, given who's asking.
    fn primary_names(&self) -> &HashMap<String, TypeId> {
        if self.stdlib_mode { &self.stdlib_type_names } else { &self.type_names }
    }

    /// The other one, for names the primary doesn't know.
    fn fallback_names(&self) -> &HashMap<String, TypeId> {
        if self.stdlib_mode { &self.type_names } else { &self.stdlib_type_names }
    }

    /// The stdlib file that declared `id`, for a stdlib type.
    pub(crate) fn stdlib_file_of(&self, id: TypeId) -> Option<u16> {
        self.stdlib_type_file.get(&id).copied()
    }

    /// A private type of stdlib file `file` called `name`.
    fn stdlib_file_type(&self, file: Option<u16>, name: &str) -> Option<TypeId> {
        self.stdlib_file_types.get(&file?)?.get(name).copied()
    }

    /// A name as the code that declared `owner` reads it.
    ///
    /// A stdlib interface's `: Writer` means the stdlib's `Writer` even while
    /// a program one shadows it, and the program's checks reach stdlib
    /// interfaces through their parents too (#1329).
    pub fn resolve_name_as_declared_by(&self, owner: TypeId, name: &str) -> Option<TypeId> {
        if self.declared_by_stdlib(owner) {
            let file = self.stdlib_type_file.get(&owner).copied();
            return self
                .stdlib_file_type(file, name)
                .or_else(|| self.stdlib_type_names.get(name).or_else(|| self.type_names.get(name)).copied());
        }
        match self.type_package.get(&owner) {
            Some(&pkg) => self.resolve_in_package(pkg, name),
            None => self.type_names.get(name).or_else(|| self.stdlib_type_names.get(name)).copied(),
        }
    }

    /// `written` with each name of a package's type or interface replaced by
    /// that declaration (`TypeExpr::Declared`), as the code being checked
    /// means it, so a reader in another package means the same one.
    /// `params` are the type parameters in scope, which stay names.
    pub(super) fn pin_declared(&self, written: &TypeExpr, params: &[String]) -> TypeExpr {
        written.replace_named(&|path, args| {
            let written = path.join(".");
            if params.contains(&written) {
                return None;
            }
            let id = self.resolve_name(&written).filter(|id| self.type_package.contains_key(id))?;
            let name = self.get(id)?.name().to_string();
            Some(TypeExpr::Declared { id: id.0, name, args: args.to_vec() })
        })
    }

    /// A declaration as a conformance key's argument: a package's type by
    /// id, as `pin_declared` writes it, anything else by name.
    pub(super) fn key_arg(&self, id: TypeId) -> TypeExpr {
        match self.get(id) {
            Some(def) if self.type_package.contains_key(&id) || self.own_symbols.contains(&id) => {
                TypeExpr::Declared { id: id.0, name: def.name().to_string(), args: Vec::new() }
            }
            _ => TypeExpr::named(self.type_name(id)),
        }
    }

    /// A conformance argument's name as its header wrote it, which is what a
    /// conformance's methods are filed under: `mul$Meters`, and `add$Duration`
    /// for a program `Duration` the table calls `Duration#57` (`key_arg`
    /// writes that one as its declaration).
    pub(super) fn written_arg_name(&self, arg: &TypeExpr) -> Option<String> {
        match arg {
            TypeExpr::Declared { name, .. } => Some(name.clone()),
            t => t.name(),
        }
    }

    /// `pkg.Name`: the type package `pkg` declares under that name.
    pub fn package_type(&self, pkg: PackageId, name: &str) -> Option<TypeId> {
        self.package_types.get(&pkg).and_then(|t| t.get(name)).copied()
    }

    /// The type a def name (`type_name`) names, wherever it was declared:
    /// for a name the table minted, read back, never for one source wrote.
    pub(crate) fn by_def_name(&self, name: &str) -> Option<TypeId> {
        self.type_names.get(name).copied()
    }

    /// Resolve a type name from the current scope.
    pub(crate) fn resolve_name(&self, name: &str) -> Option<TypeId> {
        if let (false, Some(pkg)) = (self.stdlib_mode, self.package) {
            return self.resolve_in_package(pkg, name);
        }
        if self.stdlib_mode {
            if let Some(id) = self.stdlib_file_type(self.stdlib_file, name) {
                return Some(id);
            }
        }
        self.primary_names()
            .get(name)
            .or_else(|| self.fallback_names().get(name))
            .copied()
    }

    /// A type name as `pkg`'s code reads it: its own types, then what its
    /// imports bind (`Cat` under `import libpkg.Cat`, `libpkg.Cat` under
    /// `import libpkg`), then the stdlib's, then the compiler's own
    /// (`Ordering`, registered before any package). A symbol (`Cat#57`) names
    /// its type from anywhere: the table mints them, never source.
    fn resolve_in_package(&self, pkg: PackageId, name: &str) -> Option<TypeId> {
        if let Some(&id) = self.package_types.get(&pkg).and_then(|t| t.get(name)) {
            return Some(id);
        }
        if let Some((from, declared)) = self.imported_name(pkg, name) {
            return self.package_types.get(&from).and_then(|t| t.get(declared)).copied();
        }
        if let Some(&id) = self.stdlib_type_names.get(name) {
            return Some(id);
        }
        let id = *self.type_names.get(name)?;
        (name.contains('#') || !self.type_package.contains_key(&id)).then_some(id)
    }

    /// Whether `name` is a package the code being checked imports.
    pub(super) fn names_package(&self, name: &str) -> bool {
        self.package
            .and_then(|pkg| self.package_imports.get(&pkg))
            .is_some_and(|imports| imports.packages.contains_key(name))
    }

    /// What `name` names through `pkg`'s imports: the package that declares
    /// it and the name it declares it under.
    fn imported_name<'a>(&'a self, pkg: PackageId, name: &'a str) -> Option<(PackageId, &'a str)> {
        let imports = self.package_imports.get(&pkg)?;
        if let Some((from, declared)) = imports.names.get(name) {
            return Some((*from, declared.as_str()));
        }
        let (binding, member) = name.split_once('.')?;
        let from = *imports.packages.get(binding)?;
        Some((from, member))
    }

    /// Take in what each package's imports bind, and how the root spells
    /// each dependency.
    pub(super) fn set_packages(
        &mut self,
        imports: HashMap<PackageId, rask_resolve::PackageImports>,
        dependency_paths: HashMap<PackageId, String>,
        file_packages: HashMap<u16, PackageId>,
    ) {
        self.package_imports = imports;
        self.dependency_paths = dependency_paths;
        self.file_packages = file_packages;
    }

    /// Record that the annotation declaration `decl` registered the type `id`.
    pub(super) fn record_annotation(&mut self, id: TypeId, decl: NodeId) {
        self.annotations.insert(id, decl);
    }

    /// The annotation declaration that registered `id`, if one did.
    pub fn annotation_decl(&self, id: TypeId) -> Option<NodeId> {
        self.annotations.get(&id).copied()
    }

    /// The annotation a written type argument names (`has<validate>`,
    /// `get<liba.validate>`), read from the code at `at`: its type and its
    /// declaration. `None` when it names no annotation.
    ///
    /// By the span rather than the current package: a template copy is
    /// expanded outside the checker, and its spans still say where it was
    /// written.
    pub fn annotation_at(&self, ty: &TypeExpr, at: Span) -> Option<(TypeId, NodeId)> {
        let TypeExpr::Named { path, args, .. } = ty else { return None };
        if !args.is_empty() {
            return None;
        }
        self.annotation_named(&path.join("."), at)
    }

    /// The annotation a written name (`validate`, `liba.validate`) reaches
    /// from the code at `at`.
    pub fn annotation_named(&self, name: &str, at: Span) -> Option<(TypeId, NodeId)> {
        let id = match self.file_packages.get(&at.file_id) {
            Some(&pkg) => self.resolve_in_package(pkg, name)?,
            None => *self.type_names.get(name)?,
        };
        Some((id, self.annotation_decl(id)?))
    }

    /// The package binding at `at` whose package declares an annotation
    /// `name` that the bare name doesn't reach: `import annpkg` binds the
    /// package, not `validate`.
    pub(super) fn annotation_behind_binding(&self, name: &str, at: Span) -> Option<String> {
        let pkg = self.file_packages.get(&at.file_id)?;
        let imports = self.package_imports.get(pkg)?;
        let mut bindings: Vec<&String> = imports
            .packages
            .iter()
            .filter(|(_, from)| {
                self.package_types
                    .get(from)
                    .and_then(|t| t.get(name))
                    .is_some_and(|id| self.annotations.contains_key(id))
            })
            .map(|(b, _)| b)
            .collect();
        bindings.sort();
        bindings.first().map(|b| (*b).clone())
    }

    /// The package that declared a program type, in a package build.
    pub fn type_package(&self, id: TypeId) -> Option<PackageId> {
        self.type_package.get(&id).copied()
    }

    /// Record that the declaration `decl` registered the type `id`.
    pub(super) fn record_declared_type(&mut self, decl: NodeId, id: TypeId) {
        self.declared_types.insert(decl, id);
    }

    /// The type a struct, enum, union, interface or nominal type declaration
    /// registered.
    pub fn declared_type(&self, decl: NodeId) -> Option<TypeId> {
        self.declared_types.get(&decl).copied()
    }

    /// The signature filed on `id` for the method declaration `decl`.
    pub(super) fn method_by_decl_mut(&mut self, id: TypeId, decl: NodeId) -> Option<&mut rask_types::MethodSig> {
        match self.get_mut(id)? {
            TypeDef::Struct { methods, .. }
            | TypeDef::Enum { methods, .. }
            | TypeDef::NominalAlias { methods, .. }
            | TypeDef::Primitive { methods, .. } => methods.iter_mut().find(|m| m.decl == Some(decl)),
            _ => None,
        }
    }

    /// Note that `decl` declares methods on `id`.
    pub fn record_method_decl(&mut self, id: TypeId, decl: NodeId) {
        let decls = self.type_method_decls.entry(id).or_default();
        if !decls.contains(&decl) {
            decls.push(decl);
        }
    }

    /// Note who may call a method that isn't public.
    pub(super) fn record_method_access(
        &mut self,
        id: TypeId,
        method: &str,
        access: super::visibility::MethodAccess,
    ) {
        self.method_access.insert((id, method.to_string()), access);
    }

    /// Who may call this method, when not everyone may.
    pub(super) fn method_access(
        &self,
        id: TypeId,
        method: &str,
    ) -> Option<&super::visibility::MethodAccess> {
        self.method_access.get(&(id, method.to_string()))
    }

    /// Callable from everywhere: declared `public`, in a conformance block
    /// (TV1), or supplied by the checker. `method` is the declared name.
    pub fn method_is_public(&self, id: TypeId, method: &str) -> bool {
        !self.method_access.contains_key(&(id, method.to_string()))
    }

    /// The conformances source wrote for this type (`T implements I`), each
    /// as its applied interface, in the order they were written. Derived ones
    /// (`Equal`, `Debug`, …) have no block behind them and aren't here.
    pub fn written_conformances(&self, type_id: TypeId) -> Vec<TypeExpr> {
        let mut found: Vec<((u16, usize), TypeExpr)> = self
            .conformance_spans
            .iter()
            .filter(|((id, _), _)| *id == type_id)
            .filter_map(|((_, key), sites)| {
                let first = sites.iter().map(|s| (s.span.file_id, s.span.start)).min()?;
                Some((first, key.applied.clone()))
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found.into_iter().map(|(_, t)| t).collect()
    }

    /// Every type that declares methods, paired with the declarations carrying them.
    pub fn types_with_methods(&self) -> impl Iterator<Item = (TypeId, &[NodeId])> {
        self.type_method_decls.iter().map(|(id, decls)| (*id, decls.as_slice()))
    }

    /// Register a transparent type alias. `params` are a generic alias's
    /// type parameters, which its target is written in.
    ///
    /// Scoped like a declared type: a stdlib alias is the stdlib's and, unless
    /// the program takes the name, the program's too; a program alias is the
    /// program's only.
    /// Record an alias rejected for closing a cycle, so its uses read as
    /// already reported.
    pub fn register_cyclic_alias(&mut self, name: String) {
        self.cyclic_aliases.insert(name);
    }

    /// An alias refused for reaching itself: declared, and already reported.
    pub fn is_cyclic_alias(&self, name: &str) -> bool {
        self.cyclic_aliases.contains(name)
    }

    pub fn register_alias(&mut self, name: String, params: Vec<String>, target: TypeExpr, symbol: SymbolId) {
        let alias = Alias { params, target, symbol };
        if let Some(file) = self.stdlib_mode.then_some(self.stdlib_file).flatten().filter(|&f| self.stdlib_private_in(f, &name)) {
            self.stdlib_file_aliases.entry(file).or_default().insert(name, alias);
        } else if self.stdlib_mode {
            self.stdlib_aliases.insert(name.clone(), alias.clone());
            self.type_aliases.entry(name).or_insert(alias);
        } else if let Some(pkg) = self.package {
            let stdlib = &self.stdlib_aliases;
            self.package_aliases.entry(pkg).or_insert_with(|| stdlib.clone()).insert(name, alias);
        } else {
            self.type_aliases.insert(name, alias);
        }
    }

    /// The alias `name` names where `self.package` reads.
    pub(super) fn alias(&self, name: &str) -> Option<&Alias> {
        self.alias_in(self.alias_reader(), name)
    }

    /// Whose aliases the code being checked right now reads.
    fn alias_reader(&self) -> AliasReader {
        if self.stdlib_mode { AliasReader::Stdlib(self.stdlib_file) } else { AliasReader::Package(self.package) }
    }

    /// Whose aliases the code written at `at` reads, for readers past the
    /// checker, where nothing is current.
    fn alias_reader_at(&self, at: Span) -> AliasReader {
        if rask_stdlib::is_stdlib_span(at) {
            AliasReader::Stdlib(Some(at.file_id))
        } else {
            AliasReader::Package(self.file_packages.get(&at.file_id).copied().or(self.package))
        }
    }

    /// Is `name` declared private in stdlib file `file`?
    fn stdlib_private_in(&self, file: u16, name: &str) -> bool {
        self.stdlib_private.get(&file).is_some_and(|names| names.contains(name))
    }

    /// The alias `name` names in `package`. Declarations no package wrote
    /// (a translated C header's) sit in the global table and are seen from
    /// every package, as the resolver's global scope does for their names.
    fn alias_in(&self, reader: AliasReader, name: &str) -> Option<&Alias> {
        let package = match reader {
            AliasReader::Stdlib(file) => {
                let own = file.and_then(|f| self.stdlib_file_aliases.get(&f)).and_then(|a| a.get(name));
                return own.or_else(|| self.stdlib_aliases.get(name));
            }
            AliasReader::Package(package) => package,
        };
        match package {
            Some(pkg) => match self.package_aliases.get(&pkg) {
                Some(own) => own.get(name),
                None => self.stdlib_aliases.get(name),
            }
            .or_else(|| self.type_aliases.get(name)),
            None => self.type_aliases.get(name),
        }
    }

    /// Every alias name `self.package` can read, for suggestions.
    pub(super) fn alias_names(&self) -> Vec<&String> {
        if self.stdlib_mode {
            let own = self.stdlib_file.and_then(|f| self.stdlib_file_aliases.get(&f));
            return self.stdlib_aliases.keys().chain(own.into_iter().flat_map(|a| a.keys())).collect();
        }
        let own = match self.package {
            Some(pkg) => self.package_aliases.get(&pkg).unwrap_or(&self.stdlib_aliases),
            None => &self.type_aliases,
        };
        let global = self.package.map(|_| &self.type_aliases);
        own.keys().chain(global.into_iter().flat_map(|g| g.keys())).collect()
    }

    /// Settle each package's aliases once every type is in: an alias's
    /// target is written in its own package's names, and a reader in
    /// another package must not read them as its own. Each target's named
    /// types become `TypeExpr::Declared`, then every alias another package
    /// imports is copied into that package's table, under the name the
    /// import binds.
    pub(super) fn settle_package_aliases(&mut self) {
        let outer = self.package;
        let pkgs: Vec<PackageId> = self.package_aliases.keys().copied().collect();
        for pkg in pkgs {
            self.package = Some(pkg);
            let names: Vec<String> = self.package_aliases[&pkg].keys().cloned().collect();
            for name in names {
                let alias = &self.package_aliases[&pkg][&name];
                let params = alias.params.clone();
                let expanded = self.expand_aliases(&alias.target);
                let pinned = self.pin_declared(&expanded, &params);
                self.package_aliases.get_mut(&pkg).unwrap().get_mut(&name).unwrap().target = pinned;
            }
        }
        self.package = outer;
        let mut copies: Vec<(PackageId, String, Alias)> = Vec::new();
        for (&importer, imports) in &self.package_imports {
            for (bound, (from, declared)) in &imports.names {
                if let Some(alias) = self.package_aliases.get(from).and_then(|a| a.get(declared)) {
                    copies.push((importer, bound.clone(), alias.clone()));
                }
            }
            for (binding, from) in &imports.packages {
                for (declared, alias) in self.package_aliases.get(from).into_iter().flatten() {
                    if !self.stdlib_aliases.contains_key(declared) {
                        copies.push((importer, format!("{binding}.{declared}"), alias.clone()));
                    }
                }
            }
        }
        for (importer, bound, alias) in copies {
            let stdlib = &self.stdlib_aliases;
            self.package_aliases.entry(importer).or_insert_with(|| stdlib.clone()).insert(bound, alias);
        }
    }

    /// A generic alias written with arguments, `GH<i64>` under
    /// `type alias GH<T> = Holder<T>`: its target with the arguments in.
    /// `None` when `name` isn't a generic alias or the count is wrong.
    pub fn alias_at(&self, name: &str, args: &[TypeExpr]) -> Option<TypeExpr> {
        let alias = self.alias(name)?;
        if alias.params.is_empty() || alias.params.len() != args.len() {
            return None;
        }
        Some(alias.target.substitute(&|p| {
            alias.params.iter().position(|q| q == p).map(|i| args[i].clone())
        }))
    }

    /// The type `name` is an alias for, following a chain of aliases that name
    /// other aliases. `None` if it isn't an alias.
    ///
    /// Public because a name used as a *namespace* — `Span.from_millis(1)` — is
    /// matched against the stub registry by its spelling, and an alias isn't in
    /// there under its own name.
    pub fn alias_target(&self, name: &str) -> Option<&TypeExpr> {
        self.alias_target_in(self.alias_reader(), name)
    }

    fn alias_target_in(&self, reader: AliasReader, name: &str) -> Option<&TypeExpr> {
        let mut target = &self.alias_in(reader, name)?.target;
        let mut seen = vec![name];
        // A cycle was rejected at registration; `seen` only keeps a bad table
        // from looping.
        while let Some(next) = target.bare_name().and_then(|n| self.alias_in(reader, n)).map(|a| &a.target) {
            let n = target.bare_name().unwrap_or_default();
            if seen.contains(&n) {
                return None;
            }
            seen.push(n);
            target = next;
        }
        Some(target)
    }

    /// `ty` with every transparent alias in it replaced by what it stands for,
    /// at any depth: `Names?` with `Names = Vec<string>` is `Vec<string>?`.
    pub fn expand_aliases(&self, ty: &TypeExpr) -> TypeExpr {
        // `alias_target` follows bare-name chains; a target that holds another
        // alias deeper in (`Vec<Names>`) is expanded by the recursion. Cycles
        // were refused at registration, so the recursion ends.
        self.expand_aliases_in(self.alias_reader(), ty)
    }

    /// `expand_aliases` for a type written at `at`, in that file's package.
    /// For readers past the checker, where no package is current.
    pub fn expand_aliases_at(&self, ty: &TypeExpr, at: Span) -> TypeExpr {
        self.expand_aliases_in(self.alias_reader_at(at), ty)
    }

    fn expand_aliases_in(&self, reader: AliasReader, ty: &TypeExpr) -> TypeExpr {
        ty.substitute(&|name| self.alias_target_in(reader, name).map(|t| self.expand_aliases_in(reader, t)))
    }

    /// The name an alias stands for, when its target is a plain named type.
    /// The declaration an alias without arguments names, when it is pinned to
    /// one (`import time.Duration as Span`).
    pub fn alias_target_id(&self, name: &str) -> Option<TypeId> {
        match self.alias_target(name)? {
            TypeExpr::Declared { id, args, .. } if args.is_empty() => Some(TypeId(*id)),
            _ => None,
        }
    }

    pub fn alias_target_name(&self, name: &str) -> Option<String> {
        self.alias_target(name).and_then(Self::plain_type_name)
    }

    /// A target with no arguments, by its name. A package build pins an
    /// alias's target to its declaration (`settle_package_aliases`), which
    /// keeps the name it was written with.
    fn plain_type_name(target: &TypeExpr) -> Option<String> {
        match target {
            TypeExpr::Declared { name, args, .. } if args.is_empty() => Some(name.clone()),
            t if t.args().is_empty() => t.name(),
            _ => None,
        }
    }

    /// The declaration an alias's target is spelled with, whatever its
    /// arguments and through any chain of aliases: `Bag` for `Sack<T> =
    /// Bag<T>`, `IntBag = Bag<i64>` and `Tote<T> = Sack<T>` alike. A static
    /// call through an alias is a call on that declaration (IM3).
    pub fn alias_head_name_at(&self, name: &str, at: Span) -> Option<String> {
        self.alias_head_in(self.alias_reader_at(at), name)
    }

    pub fn alias_head(&self, name: &str) -> Option<String> {
        self.alias_head_in(self.alias_reader(), name)
    }

    fn alias_head_in(&self, reader: AliasReader, name: &str) -> Option<String> {
        let mut head = Self::head_name(&self.alias_in(reader, name)?.target)?;
        let mut seen = vec![name.to_string()];
        // A cycle was rejected at registration; `seen` only keeps a bad table
        // from looping.
        while let Some(next) = self.alias_in(reader, &head) {
            if seen.contains(&head) {
                return None;
            }
            seen.push(std::mem::replace(&mut head, Self::head_name(&next.target)?));
        }
        Some(head)
    }

    fn head_name(target: &TypeExpr) -> Option<String> {
        match target {
            TypeExpr::Declared { name, .. } => Some(name.clone()),
            t => t.name(),
        }
    }

    /// What alias `name` stands for with `args` written on it, through any
    /// chain of aliases and with aliases inside expanded: `Sack<string>`
    /// under `type alias Sack<T> = Bag<T>` is `Bag<string>`, `IntBag` is
    /// `Bag<i64>`, `Tote<string>` under `Tote<T> = Sack<T>` is `Bag<string>`.
    /// `None` when `name` isn't an alias or a count is wrong.
    pub fn alias_applied(&self, name: &str, args: &[TypeExpr]) -> Option<TypeExpr> {
        let mut applied = self.alias_once(name, args)?;
        let mut seen = vec![name.to_string()];
        while let Some(head) = Self::head_name(&applied).filter(|h| self.alias(h).is_some()) {
            if seen.contains(&head) {
                return None;
            }
            applied = self.alias_once(&head, &applied.args().to_vec())?;
            seen.push(head);
        }
        Some(self.expand_aliases(&applied))
    }

    fn alias_once(&self, name: &str, args: &[TypeExpr]) -> Option<TypeExpr> {
        let alias = self.alias(name)?;
        match alias.params.is_empty() {
            true if args.is_empty() => Some(alias.target.clone()),
            true => None,
            false => self.alias_at(name, args),
        }
    }

    /// Whether generic alias `name` hands its parameters to its target
    /// unchanged and in order, `Sack<T> = Bag<T>`, down a chain of aliases:
    /// then a bare `Sack` is `Bag` with its arguments left to inference.
    pub fn alias_renames(&self, name: &str) -> bool {
        let Some(alias) = self.alias(name) else { return false };
        let args = alias.target.args();
        !alias.params.is_empty()
            && args.len() == alias.params.len()
            && args.iter().zip(&alias.params).all(|(a, p)| a.bare_name() == Some(p.as_str()))
            && Self::head_name(&alias.target)
                .filter(|h| h != name && self.alias(h).is_some())
                .is_none_or(|h| self.alias_renames(&h))
    }

    /// `alias_target_name` for a name written at `at`, in that file's
    /// package. For readers past the checker, where no package is current.
    pub fn alias_target_name_at(&self, name: &str, at: Span) -> Option<String> {
        self.alias_target_in(self.alias_reader_at(at), name).and_then(Self::plain_type_name)
    }

    /// The alias chain by which registering `name -> target` would reach
    /// `name` again, as `["Tree", "Forest", "Tree"]`. An alias is replaced by
    /// what it stands for wherever it appears, so a mention anywhere counts:
    /// `type alias Pair = (i64, Pair)` and `type alias Items = Vec<Items>`
    /// both expand forever.
    pub fn check_alias_cycle(&self, name: &str, target: &TypeExpr) -> Option<Vec<String>> {
        let mut path = vec![name.to_string()];
        let mut seen = HashSet::new();
        self.alias_reaches(name, target, &mut path, &mut seen).then_some(path)
    }

    fn alias_reaches(
        &self,
        name: &str,
        target: &TypeExpr,
        path: &mut Vec<String>,
        seen: &mut HashSet<String>,
    ) -> bool {
        let mentioned = std::cell::RefCell::new(Vec::new());
        target.mentions(&|n| {
            mentioned.borrow_mut().push(n.to_string());
            false
        });
        for next in mentioned.into_inner() {
            if next == name {
                path.push(next);
                return true;
            }
            if !seen.insert(next.clone()) {
                continue;
            }
            let Some(alias) = self.alias(&next) else { continue };
            path.push(next);
            if self.alias_reaches(name, &alias.target, path, seen) {
                return true;
            }
            path.pop();
        }
        false
    }

    /// Note what the type name written at `at` named. A spelling the parser
    /// didn't place (`WrittenAt::NONE`) isn't noted.
    pub(super) fn note_written(&self, at: rask_ast::WrittenAt, what: WrittenType) {
        if at.0.end > at.0.start {
            self.written_at.0.lock().unwrap_or_else(|e| e.into_inner()).insert(at.0, what);
        }
    }

    /// Every written type name the checker resolved to a declaration or an
    /// alias, by where it is written.
    pub fn written_types(&self) -> HashMap<Span, WrittenType> {
        self.written_at.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Look up a type by name.
    pub fn lookup(&self, name: &str) -> Option<Type> {
        if let Some(ty) = self.builtins.get(name) {
            return Some(ty.clone());
        }
        if self.cyclic_aliases.contains(name) {
            return Some(Type::Error);
        }
        if let Some(target) = self.alias_target(name) {
            return super::parse_type::resolve_type_expr(target, self).ok();
        }
        self.resolve_name(name).map(Type::Named).or_else(|| {
            // type.simd: `f32x4` is `Lanes<f32, 4>`. Whether the program
            // imported it is the resolver's question.
            let (elem, lanes) = rask_ast::primitives::simd_alias(name)?;
            Some(Type::SimdVector { elem: Box::new(self.builtins.get(elem)?.clone()), lanes: lanes.into() })
        })
    }

    /// The payload field names of `variant` of the enum `enum_id`, as declared.
    /// The parser spells a positional field `_0`, `_1`, ….
    pub fn variant_field_names(&self, enum_id: TypeId, variant: &str) -> Option<&[String]> {
        let TypeDef::Enum { variants, variant_decls, .. } = self.get(enum_id)? else { return None };
        let at = variants.iter().position(|(v, _)| v == variant)?;
        variant_decls.get(at).map(|d| d.field_names.as_slice())
    }

    /// The `(field name, type)` pairs of a struct-shaped variant of
    /// `enum_id`, in declaration order. `None` for anything else — a plain
    /// struct, a tuple variant, an unknown name.
    pub fn struct_variant_fields(&self, enum_id: TypeId, variant: &str) -> Option<Vec<(String, Type)>> {
        let names = self.variant_field_names(enum_id, variant)?.to_vec();
        let TypeDef::Enum { variants, .. } = self.get(enum_id)? else { return None };
        let (_, types) = variants.iter().find(|(v, _)| v == variant)?;
        if names.len() != types.len() {
            return None;
        }
        Some(names.iter().cloned().zip(types.iter().cloned()).collect())
    }

    /// Get a type definition by ID.
    /// The machine this compilation is for.
    pub fn target(&self) -> rask_ast::Target {
        self.target
    }

    pub fn get(&self, id: TypeId) -> Option<&TypeDef> {
        self.types.get(id.0 as usize)
    }

    /// The name of an opaque C struct (`extern "C" struct Name`) that `ty`
    /// holds by value, if any. Such a type has no size or fields Rask knows,
    /// so only a pointer to it can exist (c-interop CI2). A pointer stops the
    /// search, except a function pointer, whose parameters and result are
    /// still values.
    pub fn opaque_by_value(&self, ty: &Type) -> Option<String> {
        let args = |args: &[GenericArg]| args.iter().find_map(|GenericArg::Type(t)| self.opaque_by_value(t));
        match ty {
            Type::Named(id) => self.get(*id).filter(|d| d.attrs().iter().any(|a| a.is(rask_ast::attr::OPAQUE))).map(|d| d.name().to_string()),
            Type::Generic { args: a, .. } => args(a),
            Type::RawPtr(inner) => match &**inner {
                f @ Type::Fn { .. } => self.opaque_by_value(f),
                _ => None,
            },
            Type::Fn { params, ret } => params.iter().find_map(|p| self.opaque_by_value(&p.ty)).or_else(|| self.opaque_by_value(ret)),
            Type::Tuple(ts) | Type::Union(ts) => ts.iter().find_map(|t| self.opaque_by_value(t)),
            Type::Array { elem, .. } | Type::ArrayView(elem) | Type::SimdVector { elem, .. } => self.opaque_by_value(elem),
            Type::Result { ok, err } => self.opaque_by_value(ok).or_else(|| self.opaque_by_value(err)),
            _ => None,
        }
    }

    /// Is the `i`th generic argument of `base` a length rather than a type?
    /// It is where `base` declares that parameter `comptime N: usize`, so
    /// the `N` in `Buf<N>` is a length when `Buf` is `Buf<comptime N: usize>`.
    pub fn arg_is_length(&self, base: TypeId, i: usize) -> bool {
        match self.get(base) {
            Some(TypeDef::Struct { type_params, comptime_params, .. })
            | Some(TypeDef::Enum { type_params, comptime_params, .. }) => {
                type_params.get(i).is_some_and(|p| comptime_params.contains(p))
            }
            _ => false,
        }
    }

    /// Get a mutable type definition by ID.
    pub fn get_mut(&mut self, id: TypeId) -> Option<&mut TypeDef> {
        self.types.get_mut(id.0 as usize)
    }

    /// The name of the interface a reference means, for keys and messages:
    /// the declaration's own name, however the reference spelled it. `Mul<f64>`
    /// is `Mul`, and `io.Writer` and `i.Writer` under `import io as i` are both
    /// `Writer` (#1482). An interface the compiler provides by name only, or
    /// one nothing declares, is its written name without the module.
    pub fn interface_name(&self, written: &TypeExpr) -> String {
        match self.interface_decl(written) {
            Some(id) => self.type_name(id),
            None => self.written_member_name(written),
        }
    }

    /// An interface reference for a message: the interface by the name the
    /// program reaches it by (`libpkg.Show`), with its arguments as written.
    pub(crate) fn shown_interface(&self, written: &TypeExpr) -> String {
        let Some(id) = self.interface_decl(written) else { return written.to_string() };
        let args = written.args();
        let shown = self.shown_name(id);
        if args.is_empty() {
            return shown;
        }
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        format!("{shown}<{}>", args.join(", "))
    }

    /// `Writer` for `io.Writer` and for `i.Writer` under `import io as i`: the
    /// reference without the module it was written through.
    fn written_member_name(&self, written: &TypeExpr) -> String {
        if let TypeExpr::Declared { id, .. } = written {
            return self.type_name(rask_types::TypeId(*id));
        }
        if let TypeExpr::Named { path, .. } = written {
            if let [module, rest @ ..] = path.as_slice() {
                if !rest.is_empty() && self.module_named(module).is_some() {
                    return rest.join(".");
                }
            }
        }
        written.name().unwrap_or_default()
    }

    /// The interface declaration a written reference names. A module-qualified
    /// one is the module's: `io.Writer` is the stdlib's `Writer` even where the
    /// program declares its own, in a bound, a conformance header and `any`
    /// alike (#1467). Dropping the module and looking the bare name up found
    /// the program's. Anything else is the name as the code being checked
    /// means it. `None` for an interface the compiler provides by name only.
    /// Whether the interface `written` names, or one it extends, gives
    /// `method` a default body.
    pub fn interface_has_default(&self, written: &TypeExpr, method: &str) -> bool {
        let mut seen = std::collections::HashSet::new();
        let mut work = vec![written.clone()];
        while let Some(t) = work.pop() {
            let Some(id) = self.interface_decl(&t) else { continue };
            if !seen.insert(id) {
                continue;
            }
            if self.interface_defaults.get(&id).is_some_and(|d| d.contains(method)) {
                return true;
            }
            if let Some(TypeDef::Interface { super_interfaces, .. }) = self.get(id) {
                work.extend(super_interfaces.iter().cloned());
            }
        }
        false
    }

    pub fn interface_decl(&self, written: &TypeExpr) -> Option<TypeId> {
        let is_interface = |id: &TypeId| matches!(self.get(*id), Some(TypeDef::Interface { .. }));
        if let TypeExpr::Declared { id, .. } = written {
            return Some(TypeId(*id)).filter(is_interface);
        }
        if let Some(id) = self.module_interface(written) {
            return Some(id);
        }
        self.get_type_id(&self.written_member_name(written)).filter(is_interface)
    }

    /// `io.Writer`: the interface a stdlib module declares, when the reference
    /// is written through one (an `import io as i` alias counts). Never the
    /// program's interface of the same name, the way `module_type_id` never
    /// answers with the program's type.
    pub fn module_interface(&self, written: &TypeExpr) -> Option<TypeId> {
        let TypeExpr::Named { path, .. } = written else { return None };
        let [module, member] = path.as_slice() else { return None };
        let module = self.module_named(module)?;
        if !rask_stdlib::modules::exports_interface(module, member) {
            return None;
        }
        self.stdlib_type_names
            .get(member)
            .copied()
            .filter(|id| matches!(self.get(*id), Some(TypeDef::Interface { .. })))
    }

    /// A parent `interface`'s declaration lists, as that declaration's own side
    /// reads it: a stdlib interface's parents are the stdlib's.
    pub fn parent_interface(&self, interface: TypeId, parent: &TypeExpr) -> Option<TypeId> {
        self.module_interface(parent)
            .or_else(|| self.resolve_name_as_declared_by(interface, &self.written_member_name(parent)))
    }

    /// `interface_decl`, or the compiler-provided interface of that name.
    pub fn written_interface_ident(&self, written: &TypeExpr) -> InterfaceIdent {
        self.interface_decl(written)
            .map_or_else(|| InterfaceIdent::Builtin(self.written_member_name(written)), InterfaceIdent::Declared)
    }

    /// GT2/GT3: the key a conformance is filed under — the interface *with its
    /// arguments*, so `Mul<f64>` and `Mul<Meters>` on one type stay apart.
    ///
    /// Written-out defaults are filled in and `Self` becomes the conforming
    /// type's name, so `Meters implements Mul` and `Meters implements
    /// Mul<Meters>` land on the same key when `Rhs` defaults to `Self`.
    /// An interface with no parameters keys on its bare name.
    ///
    /// The interface is the one the code being checked means by the name.
    pub fn applied_conformance_key(&self, interface: &TypeExpr, self_name: &str) -> ConformanceKey {
        let iface = self.written_interface_ident(interface);
        self.applied_key_for(iface, interface, self_name)
    }

    /// type.generics/GT7: the applied arguments of a conformance to a generic
    /// interface, defaults and `Self` filled in. `None` for an interface with
    /// no type parameters, and for the operators, which file their own way
    /// (`type.operator-resolution/OR4`).
    pub fn generic_conformance_args(&self, interface: &TypeExpr, self_name: &str) -> Option<Vec<TypeExpr>> {
        // A stdlib interface written bare (`FromLiteral<f64>`) has no program
        // declaration to find; its arguments live on the stdlib's.
        let iface = match self.written_interface_ident(interface) {
            InterfaceIdent::Builtin(name) => self.stdlib_interface_ident(&name),
            declared => declared,
        };
        let key = self.applied_key_for(iface, interface, self_name);
        let base = self.interface_name(interface);
        if rask_stdlib::operators::operator_interface_method(&base).is_some() || key.applied.args().is_empty() {
            return None;
        }
        Some(key.applied.args().to_vec())
    }

    /// GT7: the filed method a call through a bound reaches. `recv` is the
    /// concrete receiver and `bound_args` the bound's interface arguments,
    /// concrete too: `Report` and `[Html]` for `T: Render<Html>`. `None` when
    /// the receiver's method isn't filed, and the plain name is the answer.
    pub fn conformance_method_for(&self, recv: &Type, method: &str, bound_args: &[Type]) -> Option<String> {
        let (id, recv_args): (TypeId, &[rask_types::GenericArg]) = match recv {
            Type::Named(id) => (*id, &[]),
            Type::Generic { base, args } => (*base, args),
            _ => return None,
        };
        let entries = self.conformance_methods.get(&(id, method.to_string()))?;
        let params = self.get(id).map(|d| d.type_params().to_vec()).unwrap_or_default();
        let subst: HashMap<&str, Type> = params
            .iter()
            .map(String::as_str)
            .zip(recv_args.iter().filter_map(|a| match a {
                rask_types::GenericArg::Type(t) => Some((**t).clone()),
            }))
            .collect();
        entries.iter().find_map(|e| {
            let filed = e.filed.as_ref()?;
            let args: Vec<Type> = e.args.iter().map(|a| super::TypeChecker::substitute_type_params(a, &subst)).collect();
            (args.as_slice() == bound_args).then(|| filed.clone())
        })
    }

    /// `applied_conformance_key` for an interface already identified.
    pub fn applied_key_for(
        &self,
        iface: InterfaceIdent,
        interface: &TypeExpr,
        self_name: &str,
    ) -> ConformanceKey {
        let base = match &iface {
            InterfaceIdent::Declared(id) => self.type_name(*id),
            InterfaceIdent::Builtin(name) => name.clone(),
        };
        let bare = |iface| ConformanceKey { iface, applied: TypeExpr::named(base.clone()) };
        let type_params = match &iface {
            InterfaceIdent::Declared(id) => match self.get(*id) {
                Some(TypeDef::Interface { type_params, .. }) => type_params,
                _ => return bare(iface),
            },
            InterfaceIdent::Builtin(_) => return bare(iface),
        };
        if type_params.is_empty() {
            return bare(iface);
        }
        let written = interface.args();
        // A package's types are keyed by declaration, so a header's
        // `Mul<Meters>` and a bound pinned to the same `Meters` agree.
        let in_scope = self.type_params_in_scope();
        let mut args = Vec::new();
        for (i, p) in type_params.iter().enumerate() {
            let arg = match written.get(i).or(p.default.as_ref()) {
                Some(a) => a,
                // GT4: no argument and no default. The arity error is
                // reported at the header; key on what was written so the
                // conformance still exists for everything else.
                None => return bare(iface),
            };
            let arg = if arg.is_name("Self") { TypeExpr::named(self_name) } else { arg.clone() };
            args.push(self.pin_declared(&arg, &in_scope));
        }
        ConformanceKey { iface, applied: TypeExpr::generic(base, args) }
    }

    /// `any name`, as the code being checked means it: the interface it
    /// declares or imports under that name, or one the compiler provides.
    pub fn interface_object(&self, name: &str) -> Type {
        let decl = self.interface_named(name);
        let interface_name = decl.map_or_else(|| name.to_string(), |id| self.type_name(id));
        Type::InterfaceObject { interface_name, decl, args: Vec::new() }
    }

    fn interface_named(&self, name: &str) -> Option<TypeId> {
        self.get_type_id(name).filter(|id| matches!(self.get(*id), Some(TypeDef::Interface { .. })))
    }

    /// `any I` for the interface reference as written. A module-qualified
    /// spelling names the module's interface: `io.Writer` is the stdlib's
    /// `Writer` even where the program declares one of its own, the same way
    /// a stdlib signature's `any Writer` is (#1426). Otherwise the name is
    /// looked up as the table holds it — `io$Writer` when a package folded the
    /// module prefix into the key. Anything the table doesn't know keeps the
    /// spelling it was written with, so "no interface named `io.Writer`" still
    /// names what the author typed.
    /// `args` are the written arguments, already resolved.
    pub fn interface_object_written(&self, written: &TypeExpr, mut args: Vec<Type>) -> Type {
        let pinned = match written {
            TypeExpr::Declared { id, .. } => Some(TypeId(*id)),
            _ => self.module_interface(written),
        };
        let (interface_name, decl) = match pinned {
            Some(id) => (self.type_name(id), Some(id)),
            None => {
                let name = self.interface_name_written(written);
                match self.interface_named(&name) {
                    Some(id) => (self.type_name(id), Some(id)),
                    None => (name, None),
                }
            }
        };
        // GT4: an argument left off is the parameter's default. Without it
        // `any Render` with `F = Html` kept `F` open, and `render(5)` was
        // accepted and crashed (#1759).
        if let Some(TypeDef::Interface { type_params, .. }) = decl.and_then(|id| self.get(id)) {
            for p in type_params.iter().skip(args.len()) {
                let Some(t) = p.default.as_ref().and_then(|d| super::parse_type::resolve_type_expr(d, self).ok()) else { break };
                args.push(t);
            }
        }
        Type::InterfaceObject { interface_name, decl, args }
    }

    fn interface_name_written(&self, written: &TypeExpr) -> String {
        let path: Vec<String> = match written {
            TypeExpr::Named { path, .. } => path.clone(),
            other => vec![other.to_string()],
        };
        let joined = path.join(".");
        match path.as_slice() {
            _ if self.get_type_id(&joined).is_some() => joined,
            [head, rest @ ..] if !rest.is_empty() => {
                let tail = rest.join(".");
                let prefixed = format!("{head}${tail}");
                if self.get_type_id(&tail).is_some() {
                    tail
                } else if self.get_type_id(&prefixed).is_some() {
                    prefixed
                } else {
                    joined
                }
            }
            _ => joined,
        }
    }

    /// A stdlib signature's types as the stdlib reads them. Stub signatures are
    /// read before any declaration is registered, so their `any I` carries no
    /// declaration yet; it is the stdlib's `I`, even where a program declares
    /// its own (#1426).
    /// The type a stub signature's name means: the stdlib's declaration of
    /// it. A name the stdlib doesn't declare (a stub's single-letter
    /// wildcard, a compiler-provided `Heap`) stays a name.
    fn stdlib_reads(&self, name: &str) -> Option<TypeId> {
        self.shadowed_stdlib_type(name).or_else(|| self.stdlib_type_names.get(name).copied())
    }

    pub fn as_stdlib_reads(&self, ty: &Type) -> Type {
        let each = |args: &[GenericArg]| -> Vec<GenericArg> {
            args.iter()
                .map(|a| match a {
                    GenericArg::Type(t) => GenericArg::Type(Box::new(self.as_stdlib_reads(t))),
                })
                .collect()
        };
        match ty {
            Type::InterfaceObject { interface_name, decl: None, args } => {
                let args = args.iter().map(|a| self.as_stdlib_reads(a)).collect();
                let decl = self
                    .stdlib_type_names
                    .get(interface_name)
                    .copied()
                    .filter(|id| matches!(self.get(*id), Some(TypeDef::Interface { .. })));
                Type::InterfaceObject { interface_name: interface_name.clone(), decl, args }
            }
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(self.as_stdlib_reads(ok)),
                err: Box::new(self.as_stdlib_reads(err)),
            },
            // A name the program has taken for a type of its own still means
            // the stdlib's here: `parse` fails with the stdlib's `ParseError`
            // whatever the program calls its enum (#1333).
            //
            // And a stdlib type the program never imported is still the type:
            // `fs.current_dir()` returns the stdlib's `Path` whether or not the
            // program can write `Path`. Left a bare name, nothing downstream
            // could size it.
            Type::UnresolvedNamed(name) => match self.stdlib_reads(name) {
                Some(id) => Type::Named(id),
                None => ty.clone(),
            },
            Type::Generic { base, args } => Type::Generic { base: *base, args: each(args) },
            Type::UnresolvedGeneric { name, args } => match self.stdlib_reads(name) {
                Some(base) => Type::Generic { base, args: each(args) },
                None => Type::UnresolvedGeneric { name: name.clone(), args: each(args) },
            },
            Type::Heap(inner) => Type::Heap(Box::new(self.as_stdlib_reads(inner))),
            Type::Union(members) => Type::Union(members.iter().map(|m| self.as_stdlib_reads(m)).collect()),
            Type::Tuple(elems) => Type::Tuple(elems.iter().map(|e| self.as_stdlib_reads(e)).collect()),
            Type::Fn { params, ret } => Type::Fn {
                params: params.iter().map(|p| p.map(|p| self.as_stdlib_reads(p))).collect(),
                ret: Box::new(self.as_stdlib_reads(ret)),
            },
            other => other.clone(),
        }
    }

    /// The name an interface goes by after checking, in the backends' tables
    /// and in vtable symbols: one per declaration.
    ///
    /// Its `type_name`: a program interface named like a stdlib one has its
    /// `TypeId` attached, so `any Writer` in the program and `any Writer` in
    /// `io.copy`'s signature reach different method lists and different
    /// vtables (#1426).
    pub fn interface_symbol(&self, name: &str, decl: Option<TypeId>) -> String {
        match decl {
            Some(id) => self.type_name(id),
            None => name.to_string(),
        }
    }

    /// Is this interface declared `@local` (type.interfaces/TR17)?
    pub fn interface_is_local(&self, id: TypeId) -> bool {
        matches!(self.get(id), Some(TypeDef::Interface { local: true, .. }))
    }

    /// Every declared interface with its id.
    pub fn interfaces(&self) -> impl Iterator<Item = (TypeId, &str)> {
        self.types.iter().enumerate().filter_map(|(i, def)| match def {
            TypeDef::Interface { name, .. } => Some((TypeId(i as u32), name.as_str())),
            _ => None,
        })
    }

    /// The interface a name means to the code being checked.
    pub fn interface_ident(&self, name: &str) -> InterfaceIdent {
        self.get_type_id(name)
            .filter(|id| matches!(self.get(*id), Some(TypeDef::Interface { .. })))
            .map_or_else(|| InterfaceIdent::Builtin(name.to_string()), InterfaceIdent::Declared)
    }

    /// The stdlib's interface of this name, whatever the program declares.
    ///
    /// Operators resolve against `stdlib/ops.rk` (`type.operator-resolution`)
    /// and auto-derive provides the stdlib's `Equal` and `Debug`; a program's
    /// own `interface Sub` is neither (#1329).
    ///
    /// A check run without the stdlib loaded falls back to the program's.
    /// The stdlib's interface called `name`, whatever the program declares.
    pub fn stdlib_interface(&self, name: &str) -> Option<TypeId> {
        self.stdlib_type_names
            .get(name)
            .copied()
            .filter(|id| matches!(self.get(*id), Some(TypeDef::Interface { .. })))
    }

    /// The stdlib's type called `name`, whatever the program declares: what
    /// `reflect.is_vec` compares a type's declaration against.
    pub fn stdlib_type(&self, name: &str) -> Option<TypeId> {
        self.stdlib_type_names.get(name).copied()
    }

    /// Whether `name`, as the code being checked spells it, is a type that
    /// code's own package declares or imports, in place of the stdlib's or a
    /// compiler-provided one of that name. Asked of the build-wide name
    /// table, a dependency's `struct Heap` turned the program's
    /// `import memory.Heap` into that struct, and the program's own `Heap`
    /// did the same to a dependency's.
    pub fn program_declares(&self, name: &str) -> bool {
        self.resolve_name(name).is_some_and(|id| self.stdlib_type(name) != Some(id))
    }

    /// The name of the stdlib or compiler-provided generic `ty` instantiates:
    /// `Some("Rack")` for a `Rack<Node>`, `None` for an instance of a
    /// program's own `struct Rack<T>`. Asking `type_name(base) == "Rack"`
    /// took the program's type for the stdlib's (#2872).
    pub fn builtin_generic_name(&self, ty: &Type) -> Option<String> {
        match ty {
            // By declaration: which package's code asks doesn't change what
            // the type is.
            Type::Generic { base, .. } => {
                (self.declared_by(*base) == TypeOwner::Stdlib).then(|| self.type_name(*base))
            }
            Type::UnresolvedGeneric { name, .. } => (!self.program_declares(name)).then(|| name.clone()),
            _ => None,
        }
    }

    pub fn stdlib_interface_ident(&self, name: &str) -> InterfaceIdent {
        self.stdlib_type_names
            .get(name)
            .or_else(|| self.type_names.get(name))
            .copied()
            .filter(|id| matches!(self.get(*id), Some(TypeDef::Interface { .. })))
            .map_or_else(|| InterfaceIdent::Builtin(name.to_string()), InterfaceIdent::Declared)
    }

    /// G1: record that a type conforms to an interface (declared or auto-derived).
    pub fn record_conformance(&mut self, type_id: TypeId, interface: &TypeExpr) {
        let key = self.applied_conformance_key(interface, &self.type_name(type_id));
        self.record_conformance_key(type_id, key);
    }

    /// G1: record an auto-derived conformance — always to the stdlib's interface.
    pub fn record_derived_conformance(&mut self, type_id: TypeId, interface: &str) {
        let iface = self.stdlib_interface_ident(interface);
        let key = self.applied_key_for(iface, &TypeExpr::named(interface), &self.type_name(type_id));
        self.record_conformance_key(type_id, key);
    }

    fn record_conformance_key(&mut self, type_id: TypeId, key: ConformanceKey) {
        let conformers = self.conformers_by_pair.entry(key.clone()).or_default();
        if !conformers.contains(&type_id) {
            conformers.push(type_id);
        }
        self.conformances.entry(type_id).or_default().insert(key);
    }

    /// OR1: every type that conforms to this applied interface, in declaration
    /// order. `Mul<Duration>` answers with the `i64` the stdlib wrote.
    pub fn conformers_of(&self, applied: &ConformanceKey) -> &[TypeId] {
        self.conformers_by_pair.get(applied).map_or(&[], |v| v.as_slice())
    }

    /// AT2/AT8: record `type Out = Meters` for one conformance.
    pub fn record_assoc_binding(
        &mut self,
        type_id: TypeId,
        interface: &TypeExpr,
        assoc: &str,
        ty: Type,
    ) {
        let key = self.applied_conformance_key(interface, &self.type_name(type_id));
        self.assoc_bindings
            .entry((type_id, key))
            .or_default()
            .insert(assoc.to_string(), ty);
    }

    /// AT10: a binding read off a generic type's conformance names the type's
    /// parameters in the declaration's spelling (`type Out = T` on `Cell1<T>`).
    /// On the instance `Cell1<i32>` that's `i32`.
    pub fn instantiate_assoc(&self, base: &Type, binding: &Type) -> Type {
        let Type::Generic { base: id, args } = base else {
            return binding.clone();
        };
        let Some(params) = self.get(*id).map(TypeDef::type_params) else {
            return binding.clone();
        };
        let map: HashMap<String, Type> = params
            .iter()
            .zip(args)
            .filter_map(|(p, a)| match a {
                GenericArg::Type(t) => Some((p.clone(), (**t).clone())),
            })
            .collect();
        crate::interfaces::substitute_type(binding, &map)
    }

    /// AT6/AT8: `base.assoc` projected through the applied interface `bound`:
    /// the binding `base`'s conformance to exactly that interface gives, on
    /// this instance. `None` when the conformance doesn't exist or says nothing.
    pub fn project(&self, base: &Type, bound: &TypeExpr, assoc: &str) -> Option<Type> {
        let id = self.conformance_target(base)?;
        let binding = self.assoc_binding(id, bound, assoc)?;
        Some(self.instantiate_assoc(base, binding))
    }

    /// Which of a parameter's bounds a projection `T.assoc` goes through: the
    /// one bound whose interface declares `assoc`. `None` if no bound does, or
    /// if two do — then the projection has no single meaning.
    pub fn projection_bound<'a>(&self, bounds: &'a [TypeExpr], assoc: &str) -> Option<&'a TypeExpr> {
        let mut through = bounds.iter().filter(|b| {
            matches!(
                self.interface_decl(b).and_then(|id| self.get(id)),
                Some(TypeDef::Interface { assoc_types, .. }) if assoc_types.iter().any(|a| a.name == assoc)
            )
        });
        let first = through.next()?;
        through.next().is_none().then_some(first)
    }

    /// AT6: read an associated type off a conformance. A lookup, never a search.
    pub fn assoc_binding(&self, type_id: TypeId, interface: &TypeExpr, assoc: &str) -> Option<&Type> {
        let iface = self.written_interface_ident(interface);
        self.assoc_binding_to(type_id, iface, interface, assoc)
    }

    /// `assoc_binding` for an interface already identified.
    pub fn assoc_binding_to(
        &self,
        type_id: TypeId,
        iface: InterfaceIdent,
        interface: &TypeExpr,
        assoc: &str,
    ) -> Option<&Type> {
        let key = self.applied_key_for(iface.clone(), interface, &self.type_name(type_id));
        if let Some(t) = self.assoc_bindings.get(&(type_id, key)).and_then(|m| m.get(assoc)) {
            return Some(t);
        }
        // A bare `Mul` asking about a type with exactly one `Mul<...>`
        // conformance still has one answer. Two of them is the caller's
        // problem to disambiguate, and it gets nothing here.
        if !interface.args().is_empty() {
            return None;
        }
        let mut found = None;
        for ((id, key), m) in &self.assoc_bindings {
            if *id != type_id || key.iface != iface {
                continue;
            }
            if let Some(t) = m.get(assoc) {
                if found.is_some() {
                    return None;
                }
                found = Some(t);
            }
        }
        found
    }

    /// MN3: remember where a conformance was declared.
    ///
    /// XC3: returns the earlier block's span when this pair already has one and
    /// both blocks are the program's own — the same-package clash, reported at
    /// the second declaration. A program block landing on a stdlib one is an
    /// override across a package boundary, legal for every non-core interface by
    /// XC2, and it *takes the slot* so a second program block is blamed on the
    /// program's first rather than on the stdlib's.
    ///
    /// Re-registering the same block is never a duplicate: the stdlib's
    /// declarations are collected once as stubs and again as bodies.
    pub fn record_conformance_span(
        &mut self,
        type_id: TypeId,
        interface: &TypeExpr,
        decl: NodeId,
        span: Span,
        package: Option<String>,
    ) -> Option<Span> {
        let key = self.applied_conformance_key(interface, &self.type_name(type_id));
        let from_stdlib = self.stdlib_mode;
        let mine = ConformanceSite { span, decl, from_stdlib, package: package.clone() };
        let sites = self.conformance_spans.entry((type_id, key.clone())).or_default();
        if sites.iter().any(|s| s.decl == decl) {
            return None;
        }
        if !from_stdlib {
            // The same package saying it twice. Reported here, at the second
            // block, because one author owns both. Two *packages* is XC3's
            // other half and belongs at the use site, so it just gets recorded.
            if let Some(first) = sites
                .iter()
                .find(|s| !s.from_stdlib && s.package == package)
            {
                return Some(first.span);
            }
            // A program block landing on the stdlib's is an override across a
            // package boundary, legal for every non-core interface by XC2, and it
            // takes the slot — so a second program block is blamed on the
            // program's first rather than on the stdlib's.
            sites.retain(|s| !s.from_stdlib);
        }
        let already = sites.iter().any(|s| !s.from_stdlib);
        sites.push(mine);
        if already && !from_stdlib {
            self.ambiguous_conformances.insert((type_id, key));
        }
        None
    }

    /// XC5: remember that `package`'s block on someone else's type declares
    /// `method` with the body `decl`.
    pub(super) fn record_impl_method_package(
        &mut self,
        type_id: TypeId,
        method: &str,
        package: &str,
        decl: NodeId,
    ) {
        let sites = self
            .impl_method_packages
            .entry((type_id, method.to_string()))
            .or_default();
        if !sites.iter().any(|(_, d)| *d == decl) {
            sites.push((package.to_string(), decl));
        }
    }

    /// The declaration a call of `method` on `recv` runs: the receiver's own
    /// method of that name, the one `package`'s block supplies when the
    /// call's package wrote one (XC5). `None` when nothing declared has a body
    /// for it: a primitive's operation, a native, a type parameter.
    ///
    /// Rendering (`to_string`, and `__fmt` that `{x}` desugars to) runs
    /// `to_string`, or `message` for an error type that is displayable
    /// through it (std.fmt/D5).
    pub fn method_body(&self, recv: &Type, method: &str, package: Option<&str>) -> Option<NodeId> {
        let id = self.conformance_target(recv)?;
        let methods: &[MethodSig] = match self.get(id)? {
            TypeDef::Struct { methods, .. }
            | TypeDef::Enum { methods, .. }
            | TypeDef::NominalAlias { methods, .. }
            | TypeDef::Primitive { methods, .. } => methods,
            _ => return None,
        };
        let body_of = |name: &str| -> Option<NodeId> {
            if let Some(pkg) = package {
                let sites = self.impl_method_packages.get(&(id, name.to_string()));
                if let Some((_, decl)) = sites.into_iter().flatten().find(|(p, _)| p == pkg) {
                    return Some(*decl);
                }
            }
            self.fitting_method(id, methods, recv, name).and_then(|m| m.decl)
        };
        let own = match method {
            "to_string" | "__fmt" => body_of("to_string").or_else(|| body_of("message")),
            _ => body_of(method),
        };
        own.or_else(|| self.inherited_body(id, method))
    }

    /// `method_body` for a box: where `recv` conforms to a generic interface
    /// more than once, the body whose parameters are the interface's at the
    /// box's arguments. `Report` implementing `Render<Html>` and
    /// `Render<Text>` has two `render`s, and a box of `any Render<Text>`
    /// runs the one taking `Text` (#1759).
    pub fn boxed_method_body(&self, recv: &Type, method: &str, boxed: &super::type_defs::BoxedAs) -> Option<NodeId> {
        let fallback = || self.method_body(recv, method, boxed.package.as_deref());
        let Some(interface) = boxed.decl.filter(|_| !boxed.args.is_empty()) else { return fallback() };
        let iface_params = self.interface_arg_map(interface, &boxed.args);
        let checker = crate::interfaces::InterfaceChecker::new(self);
        let Some(required) = checker
            .interface_object_methods(&self.type_name(interface), Some(interface))
            .into_iter()
            .find(|m| m.name == method)
        else {
            return fallback();
        };
        let required: Vec<Type> = required
            .params
            .iter()
            .map(|(t, _)| crate::interfaces::substitute_type(t, &iface_params))
            .collect();
        let Some(id) = self.conformance_target(recv) else { return fallback() };
        let methods: &[MethodSig] = match self.get(id) {
            Some(
                TypeDef::Struct { methods, .. }
                | TypeDef::Enum { methods, .. }
                | TypeDef::NominalAlias { methods, .. }
                | TypeDef::Primitive { methods, .. },
            ) => methods,
            _ => return fallback(),
        };
        let args: &[GenericArg] = match recv {
            Type::Generic { args, .. } => args,
            _ => &[],
        };
        let filed = self.filed_methods.get(&(id, method.to_string()));
        methods
            .iter()
            .filter(|m| m.decl.is_some())
            .filter(|m| m.name == method || filed.is_some_and(|f| f.contains(&m.name)))
            .find(|m| {
                let names = self.header_names(&m.owner_patterns, &m.header_params, id, args);
                m.params.len() == required.len()
                    && m.params
                        .iter()
                        .zip(&required)
                        .all(|((t, _), r)| crate::interfaces::substitute_type(t, &names) == *r)
            })
            .and_then(|m| m.decl)
            .or_else(fallback)
    }

    /// An interface's parameters mapped to the arguments an `any I<args>`
    /// gave: `F` to `Html` for `any Render<Html>`.
    pub fn interface_arg_map(&self, interface: TypeId, args: &[Type]) -> HashMap<String, Type> {
        match self.get(interface) {
            Some(TypeDef::Interface { type_params, .. }) => {
                type_params.iter().map(|p| p.name.clone()).zip(args.iter().cloned()).collect()
            }
            _ => HashMap::new(),
        }
    }

    /// `recv`'s own type parameters mapped to its arguments: `T` to `i32`
    /// for a `Boxed<i32>`.
    fn own_arg_map(&self, recv: &Type, type_id: TypeId) -> HashMap<String, Type> {
        let params = self.get(type_id).map(|d| d.type_params()).unwrap_or(&[]);
        match recv {
            Type::Generic { args, .. } if args.len() == params.len() => params
                .iter()
                .zip(args)
                .map(|(p, GenericArg::Type(t))| (p.clone(), (**t).clone()))
                .collect(),
            _ => HashMap::new(),
        }
    }

    /// Does some `extend` block on `id`, for whichever instances, declare
    /// `method`?
    pub fn declares_method_in_any_block(&self, id: TypeId, method: &str) -> bool {
        match self.get(id) {
            Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. } | TypeDef::NominalAlias { methods, .. }) => {
                methods
                .iter()
                .any(|m| rask_stdlib::operators::method_display(self.written_method_name(id, &m.name)) == method)
            }
            _ => false,
        }
    }

    /// Is `method` declared in a block whose header names a concrete argument
    /// (`extend Pair<string>`)? Then which instances have it depends on their
    /// arguments, and an instance whose arguments are still open has no answer.
    pub fn declares_method_per_instance(&self, id: TypeId, method: &str) -> bool {
        let Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. } | TypeDef::NominalAlias { methods, .. }) =
            self.get(id)
        else {
            return false;
        };
        let params = self.get(id).map(|d| d.type_params().to_vec()).unwrap_or_default();
        methods.iter().any(|m| {
            rask_stdlib::operators::method_display(self.written_method_name(id, &m.name)) == method
                && m.owner_patterns.iter().any(|p| {
                    !p.bare_name().is_some_and(|n| m.header_params.iter().any(|h| h == n) || params.iter().any(|q| q == n))
                })
        })
    }

    /// The name a method was written under, when it's one a later block's
    /// clashing declaration was filed under (`to_string__…` → `to_string`). Anything else comes back as it is.
    pub fn written_method_name<'n>(&'n self, id: TypeId, name: &'n str) -> &'n str {
        self.filed_methods
            .iter()
            .find(|((t, _), filed)| *t == id && filed.iter().any(|f| f == name))
            .map_or(name, |((_, plain), _)| plain.as_str())
    }

    /// The method named `name` on `recv` whose block's header the receiver
    /// fits. Two blocks with different headers can each declare `name`; the
    /// later one is filed under a name of its own, and a call picks by header
    /// (`resolve_method`). Rendering reaches a method by its plain name and
    /// used to run the first block's body for every receiver (#1777).
    ///
    /// A receiver still carrying a type parameter (`Pair<T>` in a generic
    /// body) fits no concrete header. With one block that's the block; with
    /// several there's no answer yet, and `None` leaves the pick to each
    /// instantiation.
    fn fitting_method<'m>(&self, id: TypeId, methods: &'m [MethodSig], recv: &Type, name: &str) -> Option<&'m MethodSig> {
        let filed = self.filed_methods.get(&(id, name.to_string()));
        let candidates: Vec<&MethodSig> = methods
            .iter()
            .filter(|m| m.name == name || filed.is_some_and(|f| f.contains(&m.name)))
            .filter(|m| m.decl.is_some())
            .collect();
        let args = match recv {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args.as_slice(),
            _ => &[],
        };
        // A lone block used to be taken without asking its header, so
        // `Box2<bool>` rendered through `extend Box2<string>`'s `to_string`
        // and `{p:debug}` on a `Pair<i64>` ran `Pair<string>`'s `debug`: the
        // string body read an integer. A settled instance takes only a block
        // it fits; an open one (a type parameter, a variable) can't be asked
        // yet and keeps the lone block, as each instantiation asks again.
        if candidates.len() < 2 && !Self::settled_args(args) {
            return candidates.first().copied();
        }
        // The block's `where` clause is part of what it fits: a Pair<Big>
        // took `extend Pair<U> where U: Copy` and copied a field that moves
        // (#2702).
        candidates
            .into_iter()
            .find(|m| self.header_fit(m, id, args) == Fit::Yes && self.meets_block_where(m, id, args))
    }

    /// Whether an instance with these arguments meets `m`'s `where` clause.
    /// The clause is in the block's names for the parameters (`extend
    /// Boxy<U> where U: Equal`), or the declaration's for a derived method,
    /// which has no block. Not yet known while an argument is still abstract.
    pub fn meets_block_where(&self, m: &MethodSig, base: TypeId, args: &[GenericArg]) -> bool {
        if m.owner_bounds.is_empty() {
            return true;
        }
        let names = self.header_names(&m.owner_patterns, &m.header_params, base, args);
        m.owner_bounds.iter().all(|(param, bounds)| {
            let Some(t) = names.get(param) else {
                return true;
            };
            crate::interfaces::is_abstract_arg(t)
                || bounds.iter().all(|b| {
                    crate::interfaces::InterfaceChecker::new(self).check_satisfies(t, b, Span::new(0, 0)).is_ok()
                })
        })
    }

    /// Type arguments with nothing left open: no type variable, no name
    /// still waiting to be resolved. `Pair<i64>`, not `Pair<T>` or `Pair<?>`.
    fn settled_args(args: &[GenericArg]) -> bool {
        !args.is_empty()
            && args.iter().all(|GenericArg::Type(t)| {
                !t.has_unsolved_var() && !t.contains(&|t| matches!(t, Type::UnresolvedNamed(_)))
            })
    }

    /// A settled receiver that a block renders, though no block's header
    /// fits it: `Pair<i64>` asking for the `to_string` only
    /// `extend Pair<string>` writes. A generic body that renders a `Pair<T>`
    /// is checked with the header unasked (#1777 leaves the pick to each
    /// instance), so the instance asks here (type.generics/CC1, #2567).
    /// An explicit call is refused in the generic body already, and `debug`
    /// has the derived body to fall back on; rendering has neither.
    pub fn renders_through_no_block(&self, recv: &Type, package: Option<&str>) -> bool {
        if self.method_body(recv, "to_string", package).is_some() {
            return false;
        }
        let Type::Generic { args, .. } = recv else { return false };
        if !Self::settled_args(args) {
            return false;
        }
        let Some(id) = self.conformance_target(recv) else { return false };
        let methods: &[MethodSig] = match self.get(id) {
            Some(
                TypeDef::Struct { methods, .. }
                | TypeDef::Enum { methods, .. }
                | TypeDef::NominalAlias { methods, .. }
                | TypeDef::Primitive { methods, .. },
            ) => methods,
            _ => return false,
        };
        ["to_string", "message"].iter().any(|name| {
            let filed = self.filed_methods.get(&(id, name.to_string()));
            methods
                .iter()
                .any(|m| m.decl.is_some() && (m.name == *name || filed.is_some_and(|f| f.contains(&m.name))))
        })
    }

    /// Whether header pattern `p` of `sig`'s block lets in only some
    /// arguments: anything but one of the block's own parameters.
    pub(super) fn narrows(sig: &MethodSig, p: &TypeExpr) -> bool {
        match p {
            TypeExpr::Named { path, args, .. } if args.is_empty() && path.len() == 1 => {
                !sig.header_params.iter().any(|h| *h == path[0])
            }
            _ => true,
        }
    }

    /// The name a method filed under `name` was written with: `debug` for
    /// `debug__i64` (`filed_methods`). `name` itself when it isn't filed.
    pub fn plain_method_name<'n>(&'n self, id: TypeId, name: &'n str) -> &'n str {
        self.filed_methods
            .iter()
            .find(|((owner, _), filed)| *owner == id && filed.iter().any(|f| f == name))
            .map_or(name, |((_, plain), _)| plain.as_str())
    }

    /// The name of the `to_string` that renders `recv`, when it's one filed
    /// under a name of its own (`Pair<string>`'s, beside `Pair<i64>`'s). The
    /// interpreter renders from values, which don't carry their type
    /// arguments, so it asks here with the checked type.
    pub fn rendered_by(&self, recv: &Type) -> Option<String> {
        let id = self.conformance_target(recv)?;
        self.filed_methods.get(&(id, "to_string".to_string()))?;
        let methods: &[MethodSig] = match self.get(id)? {
            TypeDef::Struct { methods, .. }
            | TypeDef::Enum { methods, .. }
            | TypeDef::NominalAlias { methods, .. } => methods,
            _ => return None,
        };
        self.fitting_method(id, methods, recv, "to_string")
            .filter(|m| m.name != "to_string")
            .map(|m| m.name.clone())
    }

    /// The type a method call on `ty` dispatches on. A newtype that doesn't
    /// write the method runs its underlying type's, layer by layer:
    /// `Nums.clone()` with `type Nums = Vec<i64>` is `Vec<i64>.clone()`.
    /// Generic code asks the same question per instance, with `T` bound to
    /// the newtype (#2019).
    ///
    /// A generic newtype peels too, at its arguments: with `type Wrapper<T> =
    /// T`, `Wrapper<Names>.clone()` is `Names.clone()`. Left as `Wrapper<Names>`,
    /// lowering called a `Wrapper_clone` nothing emits.
    pub fn dispatch_receiver(&self, ty: &Type, method: &str) -> Type {
        let mut ty = ty.clone();
        // The checker refused newtype cycles; the bound keeps a missed one
        // from spinning.
        for _ in 0..8 {
            let (id, args) = match &ty {
                Type::Named(id) => (*id, &[][..]),
                Type::Generic { base, args } => (*base, &args[..]),
                _ => break,
            };
            match self.get(id) {
                Some(TypeDef::NominalAlias { methods, underlying, type_params, .. })
                    if !methods.iter().any(|m| m.name == method) =>
                {
                    let subst = Self::generic_field_subst(type_params, args);
                    ty = Self::substitute_generic_field(underlying, &subst);
                }
                _ => break,
            }
        }
        ty
    }

    /// A newtype's method that one of its `implements` interfaces declares
    /// and it doesn't write itself runs the underlying type's body:
    /// `Money.zero()` is `i64.zero()`, and through a newtype over a newtype it
    /// goes down until a type has one. Generic code reaches it here, with `T`
    /// bound to `Money` (#2004).
    fn inherited_body(&self, id: TypeId, method: &str) -> Option<NodeId> {
        let Some(TypeDef::NominalAlias { underlying, with_interfaces, .. }) = self.get(id) else { return None };
        let checker = crate::interfaces::InterfaceChecker::new(self);
        let declared = with_interfaces
            .iter()
            .any(|i| checker.interface_methods_written(i).iter().any(|m| m.name == method));
        if !declared {
            return None;
        }
        self.method_body(underlying, method, None)
    }

    /// XC3: is any conformance on this type declared more than once?
    pub(super) fn has_ambiguous_conformance(&self, type_id: TypeId) -> bool {
        self.ambiguous_conformances
            .iter()
            .any(|(id, _)| *id == type_id)
    }

    /// XC3: the applied interface keys this type has more than one declaration of.
    pub(super) fn ambiguous_conformance_keys(&self, type_id: TypeId) -> Vec<ConformanceKey> {
        self.ambiguous_conformances
            .iter()
            .filter(|(id, _)| *id == type_id)
            .map(|(_, key)| key.clone())
            .collect()
    }

    /// XC3/XC4: every written declaration of this conformance, in the order the
    /// checker read them.
    pub(super) fn conformance_sites(
        &self,
        type_id: TypeId,
        key: &ConformanceKey,
    ) -> &[ConformanceSite] {
        self.conformance_spans
            .get(&(type_id, key.clone()))
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// MN3: where a conformance was declared, if it was written in source.
    /// XC1: remember where a type was declared, and who declared it.
    pub(super) fn record_declared_at(&mut self, type_id: TypeId, span: Span, owner: TypeOwner) {
        self.declared_at.entry(type_id).or_insert(span);
        self.declared_by.entry(type_id).or_insert(owner);
    }

    /// Remember the bounds a type's declaration puts on its parameters.
    pub(super) fn record_param_bounds(&mut self, type_id: TypeId, params: &[rask_ast::decl::TypeParam]) {
        if params.iter().any(|p| !p.bounds.is_empty()) {
            let bounds = params.iter().map(|p| (p.name.clone(), p.bound_types())).collect();
            self.declared_param_bounds.insert(type_id, bounds);
        }
    }

    /// The bounds a type's declaration puts on its parameters, in order.
    pub(super) fn param_bounds(&self, type_id: TypeId) -> &[(String, Vec<rask_ast::ty::TypeExpr>)] {
        self.declared_param_bounds.get(&type_id).map(Vec::as_slice).unwrap_or(&[])
    }

    /// XC1: who declares this type. A type with no recorded declaration is a
    /// builtin, and builtins are the stdlib's.
    pub(super) fn declared_by(&self, type_id: TypeId) -> TypeOwner {
        self.declared_by
            .get(&type_id)
            .cloned()
            .unwrap_or(TypeOwner::Stdlib)
    }

    /// The span of a type's declaration, if one was recorded.
    pub fn declared_at(&self, type_id: TypeId) -> Option<Span> {
        self.declared_at.get(&type_id).copied()
    }

    pub fn conformance_span(&self, type_id: TypeId, interface: &TypeExpr) -> Option<Span> {
        let key = self.applied_conformance_key(interface, &self.type_name(type_id));
        self.conformance_spans
            .get(&(type_id, key))
            .and_then(|v| v.first())
            .map(|s| s.span)
    }

    /// AT6: the associated type `assoc` on this type, when exactly one of its
    /// conformances declares one by that name.
    ///
    /// Used only where no bound named the projection. A call to a generic
    /// function or method reads `T.Out` through `T`'s bound instead
    /// (`TypeTable::project`), which is what decides between two conformances
    /// of one interface (#1330). What's left here is a projection on a type's
    /// own parameter, reached through the receiver. Two conformances answering to
    /// one name have no single answer, and this gives none rather than picking:
    /// disambiguating is the caller's, and `type.operator-resolution/OR1` is
    /// what does it for the operator interfaces.
    pub fn assoc_binding_any(&self, type_id: TypeId, assoc: &str) -> Option<&Type> {
        let mut found = None;
        for ((id, _), m) in &self.assoc_bindings {
            if *id != type_id {
                continue;
            }
            if let Some(t) = m.get(assoc) {
                if found.is_some_and(|f| f != t) {
                    return None;
                }
                found = Some(t);
            }
        }
        found
    }

    /// GT3: every applied form of `iface` this type conforms to.
    pub fn applied_conformances(&self, type_id: TypeId, iface: &InterfaceIdent) -> Vec<TypeExpr> {
        self.applied_conformances_at(&Type::Named(type_id), type_id, iface)
    }

    /// `applied_conformances` counting only the declarations whose header
    /// fits the instance `ty`: `Tag<string> implements Add<i64>` gives
    /// `Tag<bool>` no `+`.
    pub fn applied_conformances_at(&self, ty: &Type, type_id: TypeId, iface: &InterfaceIdent) -> Vec<TypeExpr> {
        self.conformances
            .get(&type_id)
            .map(|set| {
                let mut v: Vec<TypeExpr> = set
                    .iter()
                    .filter(|k| k.iface == *iface && self.header_admits(ty, type_id, k))
                    .map(|k| k.applied.clone())
                    .collect();
                v.sort_by_key(|k| k.to_string());
                v
            })
            .unwrap_or_default()
    }

    /// G1: does the type declare (or auto-derive) conformance to the interface?
    ///
    /// TD3: a sub-interface requires everything its super-interfaces require, so
    /// declaring the sub-interface declares the parents too. Without that,
    /// `Horn implements Shouty` — where `interface Shouty: Speak` — left
    /// `horn as any Speak` refused for an interface the type demonstrably implements,
    /// and pushing one into a `Vec<any Speak>` was a type error (#873).
    pub fn declares_conformance(&self, type_id: TypeId, interface: &TypeExpr) -> bool {
        let iface = self.written_interface_ident(interface);
        self.declares_conformance_to(type_id, iface, interface)
    }

    /// `declares_conformance` for one instantiation. `Boxed<T> implements
    /// Render<T>` is filed as `Render<T>`, so `Boxed<i32>` asked about
    /// `Render<i32>` has to put its own `i32` in for the conformance's `T`
    /// before the two compare; the plain lookup never did, and every bound
    /// like `T: Render<U>` failed for a generic type (#1759).
    pub fn declares_conformance_at(&self, ty: &Type, type_id: TypeId, interface: &TypeExpr) -> bool {
        let iface = self.written_interface_ident(interface);
        if self.declares_conformance_filtered(type_id, iface, interface, &|k| self.header_admits(ty, type_id, k)) {
            return true;
        }
        if interface.args().is_empty() {
            return false;
        }
        let iface = self.written_interface_ident(interface);
        let asked = self.applied_key_for(iface.clone(), interface, &self.type_name(type_id));
        let Some(asked) = self.conformance_args(&asked, &HashMap::new()) else { return false };
        self.declares_conformance_with_args(ty, type_id, &iface, &asked)
    }

    /// Does `ty` declare conformance to `iface` at exactly these arguments?
    /// Its own type arguments are put in for the conformance's parameters
    /// first, so `Boxed<i32>` declares `Render<i32>` through `Boxed<T>
    /// implements Render<T>`.
    pub fn declares_conformance_with_args(
        &self,
        ty: &Type,
        type_id: TypeId,
        iface: &InterfaceIdent,
        asked: &[Type],
    ) -> bool {
        let Some(set) = self.conformances.get(&type_id) else { return false };
        set.iter()
            .filter(|k| k.iface == *iface && self.header_admits(ty, type_id, k))
            .any(|k| {
                let map = self.conformance_arg_map(ty, type_id, k);
                self.conformance_args(k, &map).is_some_and(|declared| declared == asked)
            })
    }

    /// What the names in the conformance filed as `key` stand for in `ty`.
    /// The header's names, not the type's own parameters: under `Holder<Vec<T>>
    /// implements Render<T>`, a `Holder<Vec<i64>>` has `T` = `i64`. Mapping the
    /// type's own `T` to its whole argument asked for `Render<Vec<i64>>` and
    /// refused a valid conformance (#2575).
    fn conformance_arg_map(&self, ty: &Type, type_id: TypeId, key: &ConformanceKey) -> HashMap<String, Type> {
        let (Some(headers), Type::Generic { args, .. }) = (self.conformance_headers.get(&(type_id, key.clone())), ty) else {
            return self.own_arg_map(ty, type_id);
        };
        headers
            .iter()
            .find(|(patterns, header_params)| self.patterns_fit(patterns, header_params, type_id, args) != Fit::No)
            .map(|(patterns, header_params)| self.header_names(patterns, header_params, type_id, args))
            .unwrap_or_else(|| self.own_arg_map(ty, type_id))
    }

    /// `conformance_arg_map` for whichever declaration of `interface` holds
    /// for `ty`: what a `where` clause on it is checked against.
    pub fn conformance_names_at(&self, ty: &Type, type_id: TypeId, interface: &TypeExpr) -> HashMap<String, Type> {
        let iface = self.written_interface_ident(interface);
        self.conformances
            .get(&type_id)
            .and_then(|set| set.iter().find(|k| k.iface == iface && self.header_admits(ty, type_id, k)))
            .map(|k| self.conformance_arg_map(ty, type_id, k))
            .unwrap_or_else(|| self.own_arg_map(ty, type_id))
    }

    /// A conformance key's arguments as types, with `map` put in for the
    /// conforming type's parameters. A parameter is looked up in `map` before
    /// it is resolved, so a type elsewhere with the same name can't capture it.
    fn conformance_args(&self, key: &ConformanceKey, map: &HashMap<String, Type>) -> Option<Vec<Type>> {
        key.applied
            .args()
            .iter()
            .map(|a| match a.bare_name().and_then(|n| map.get(n)) {
                Some(t) => Some(t.clone()),
                None => super::resolve_type_expr(a, self)
                    .ok()
                    .map(|t| crate::interfaces::substitute_type(&t, map)),
            })
            .collect()
    }

    /// Is `ty` the type `id`, instantiated or not, under whichever spelling the
    /// signature kept?
    pub(crate) fn names_type(&self, ty: &Type, id: TypeId) -> bool {
        match ty {
            Type::Named(n) => *n == id,
            Type::Generic { base, .. } => *base == id,
            Type::UnresolvedNamed(name) | Type::UnresolvedGeneric { name, .. } => {
                self.get_type_id(name) == Some(id)
            }
            _ => false,
        }
    }

    /// std.encoding/E12b: how a type decodes when its author wrote the
    /// `decode` in its `Decode` block. `None` for every type that decodes
    /// from its fields, which is nearly all of them.
    ///
    /// Filled once, when the block is collected, off the method's own
    /// signature. Every decoder (native, interpreter, csv, claims) asks here
    /// rather than looking for a method named `decode`.
    pub fn custom_decode(&self, type_id: TypeId) -> Option<&CustomDecode> {
        self.custom_decodes.get(&type_id)
    }

    /// std.encoding/E12b: how a type writes itself out when its author wrote
    /// the `encode` in its `Encode` block. `None` for every type that is
    /// written as its fields.
    pub fn custom_encode(&self, type_id: TypeId) -> Option<&CustomEncode> {
        self.custom_encodes.get(&type_id)
    }

    /// Does any type write itself out through its own `encode`? Lets a
    /// backend skip the walk that looks for them when none does.
    pub fn has_custom_encodes(&self) -> bool {
        !self.custom_encodes.is_empty()
    }

    /// A type as a message reads it, `Port`, not an id.
    pub fn display_type(&self, ty: &Type) -> String {
        format!("{}", self.display_type_names(ty))
    }

    /// E12b: does reading `wire` come back to `start`? A custom `decode` whose
    /// wire type is a type that is read as `start` again never reaches a
    /// primitive, so the decoders would follow it forever.
    pub fn decodes_through(&self, wire: &Type, start: TypeId) -> bool {
        self.wire_chain_returns(wire, start, |id| self.custom_decode(id).map(|c| &c.wire))
    }

    /// The same for `encode`: a wire type that is written through `start`
    /// again never reaches a primitive.
    pub fn encodes_through(&self, wire: &Type, start: TypeId) -> bool {
        self.wire_chain_returns(wire, start, |id| self.custom_encode(id).map(|c| &c.wire))
    }

    fn wire_chain_returns<'a>(
        &'a self,
        wire: &Type,
        start: TypeId,
        next: impl Fn(TypeId) -> Option<&'a Type>,
    ) -> bool {
        let mut at = wire.clone();
        for _ in 0..64 {
            // A `T?` reads the very input a `T` does (null is `none`, anything
            // else is a `T`), so it goes back to where `T` does.
            while let Type::Result { ok, err } = &at {
                if **err != Type::None {
                    break;
                }
                let inner = (**ok).clone();
                at = inner;
            }
            let id = match &at {
                Type::Named(id) => Some(*id),
                Type::UnresolvedNamed(name) => self.get_type_id(name),
                _ => None,
            };
            let Some(id) = id else { return false };
            if id == start {
                return true;
            }
            match next(id) {
                Some(w) => at = w.clone(),
                None => return false,
            }
        }
        true
    }

    /// Does the type build its own claim inputs: is there a `T implements
    /// claims.Generate` for it (type.claims/IN2)?
    pub fn builds_claim_inputs(&self, type_id: TypeId) -> bool {
        let generate = TypeExpr::Named {
            path: vec!["claims".to_string(), "Generate".to_string()],
            args: Vec::new(), at: rask_ast::WrittenAt::NONE
        };
        self.declares_conformance(type_id, &generate)
    }

    /// The stdlib's `FromLiteral<f64>` (`float`) or `FromLiteral<i64>`
    /// (type.primitives/L9).
    pub fn from_literal_interface(float: bool) -> TypeExpr {
        let arg = if float { "f64" } else { "i64" };
        TypeExpr::generic("FromLiteral", vec![TypeExpr::named(arg)])
    }

    /// Does the type build itself from a number literal through the stdlib's
    /// `FromLiteral<f64>` (`float`) or `FromLiteral<i64>` (type.primitives/L9)?
    /// `ty` is the instance the literal lands in: `Tag<string> implements
    /// FromLiteral<i64>` builds no `Tag<bool>`.
    pub fn builds_from_literal(&self, ty: &Type, type_id: TypeId, float: bool) -> bool {
        let iface = self.stdlib_interface_ident("FromLiteral");
        self.declares_conformance_to_at(ty, type_id, iface, &Self::from_literal_interface(float))
    }

    /// The conversion `FromLiteral` requires, read from its declaration in
    /// stdlib/num.rk.
    pub fn literal_conversion_method(&self) -> Option<&str> {
        let InterfaceIdent::Declared(id) = self.stdlib_interface_ident("FromLiteral") else { return None };
        match self.get(id)? {
            TypeDef::Interface { methods, .. } => methods.first().map(|m| m.name.as_str()),
            _ => None,
        }
    }

    /// The method that builds a literal of `type_id` (L9): its
    /// `FromLiteral<f64>` (`float`) or `FromLiteral<i64>` conformance's,
    /// under the name it's filed under when the type has both (GT7).
    pub fn literal_conversion_for(&self, type_id: TypeId, float: bool) -> Option<String> {
        let plain = self.literal_conversion_method()?;
        let arg = if float { Type::F64 } else { Type::I64 };
        let recv = Type::Named(type_id);
        Some(self.conformance_method_for(&recv, plain, &[arg]).unwrap_or_else(|| plain.to_string()))
    }

    /// Does the type conform to a *different* interface spelled `name`? A stdlib
    /// `Buffer` implements the stdlib's `Writer`, and a program declaring its own
    /// `Writer` hasn't changed that (#1329).
    pub fn conforms_to_namesake(&self, type_id: TypeId, name: &str) -> bool {
        let meant = self.interface_ident(name);
        self.conformances.get(&type_id).is_some_and(|set| {
            set.iter()
                .any(|k| k.iface != meant && k.applied.name().as_deref() == Some(name))
        })
    }

    /// `declares_conformance` to a declared interface named by its id.
    pub fn declares_conformance_to_decl(&self, type_id: TypeId, interface: TypeId, name: &str) -> bool {
        self.declares_conformance_to(type_id, InterfaceIdent::Declared(interface), &TypeExpr::named(name))
    }

    /// `declares_conformance` for an interface already identified.
    pub fn declares_conformance_to(
        &self,
        type_id: TypeId,
        iface: InterfaceIdent,
        interface: &TypeExpr,
    ) -> bool {
        self.declares_conformance_filtered(type_id, iface, interface, &|_| true)
    }

    /// `declares_conformance_to` for the instance `ty`.
    pub fn declares_conformance_to_at(
        &self,
        ty: &Type,
        type_id: TypeId,
        iface: InterfaceIdent,
        interface: &TypeExpr,
    ) -> bool {
        self.declares_conformance_filtered(type_id, iface, interface, &|k| self.header_admits(ty, type_id, k))
    }

    /// `declares_conformance_to` counting only the declarations `admits`
    /// lets through: the ones whose header fits the instance asked about.
    fn declares_conformance_filtered(
        &self,
        type_id: TypeId,
        iface: InterfaceIdent,
        interface: &TypeExpr,
        admits: &dyn Fn(&ConformanceKey) -> bool,
    ) -> bool {
        let Some(set) = self.conformances.get(&type_id) else {
            return false;
        };
        let set: Vec<&ConformanceKey> = set.iter().filter(|k| admits(k)).collect();
        // GT3: `Mul` asks whether any applied form is declared; `Mul<f64>` asks
        // for that one. The canonical key fills in defaults and `Self`, so a
        // bare header and its written-out equivalent agree.
        if !interface.args().is_empty() {
            let key = self.applied_key_for(iface.clone(), interface, &self.type_name(type_id));
            if set.contains(&&key) {
                return true;
            }
        } else if set.iter().any(|k| k.iface == iface) {
            return true;
        }
        let InterfaceIdent::Declared(target) = iface else {
            return false;
        };
        set.iter().any(|declared| match declared.iface {
            InterfaceIdent::Declared(id) => self.interface_extends(id, target, &mut Vec::new()),
            InterfaceIdent::Builtin(_) => false,
        })
    }

    /// Is `target` somewhere in `interface`'s super-interface closure? Parents
    /// are named as the interface's own side reads them (#1329). `seen` keeps
    /// a cycle in the graph from recursing forever.
    pub(crate) fn interface_extends(&self, interface: TypeId, target: TypeId, seen: &mut Vec<TypeId>) -> bool {
        if seen.contains(&interface) {
            return false;
        }
        seen.push(interface);
        let Some(TypeDef::Interface { super_interfaces, .. }) = self.get(interface) else {
            return false;
        };
        super_interfaces.iter().any(|p| {
            self.parent_interface(interface, p)
                .is_some_and(|pid| pid == target || self.interface_extends(pid, target, seen))
        })
    }

    /// CC1/CC2: record the `where` condition for a conditional conformance.
    pub fn record_conformance_condition(
        &mut self,
        type_id: TypeId,
        interface: &TypeExpr,
        bounds: Vec<(String, Vec<TypeExpr>)>,
    ) {
        let iface = self.written_interface_ident(interface);
        self.conformance_conditions.insert((type_id, iface), bounds);
    }

    /// CC1: the `where` condition for a conformance, if it's conditional.
    pub fn conformance_condition(
        &self,
        type_id: TypeId,
        interface: &TypeExpr,
    ) -> Option<&Vec<(String, Vec<TypeExpr>)>> {
        self.conformance_conditions.get(&(type_id, self.written_interface_ident(interface)))
    }

    /// Record the header a conformance was declared on: the instance's
    /// patterns as written (`Pair<string> implements Marker`, `Two<B, A>`),
    /// or none when the header leaves the arguments out.
    pub fn record_conformance_header(
        &mut self,
        type_id: TypeId,
        interface: &TypeExpr,
        patterns: Vec<TypeExpr>,
        header_params: Vec<String>,
    ) {
        let key = self.applied_conformance_key(interface, &self.type_name(type_id));
        self.conformance_headers.entry((type_id, key)).or_default().push((patterns, header_params));
    }

    /// Does the declaration filed as `key` hold for `ty`? Its conformance
    /// used to be filed under the base type alone, so `Pair<string>
    /// implements Marker` made `Pair<i64>` a `Marker` too, and a bound on
    /// the interface ran another instance's method on it (#2545).
    ///
    /// An argument still being inferred fits: a bound is checked again once
    /// literals default, and so is a box. A type parameter doesn't: nothing
    /// says a `Pair<T>` is a `Pair<string>`.
    fn header_admits(&self, ty: &Type, type_id: TypeId, key: &ConformanceKey) -> bool {
        let Some(headers) = self.conformance_headers.get(&(type_id, key.clone())) else {
            return true;
        };
        let args = match ty {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args.as_slice(),
            _ => return true,
        };
        if args.iter().any(|GenericArg::Type(t)| t.has_unsolved_var()) {
            return true;
        }
        headers.iter().any(|(patterns, header_params)| self.patterns_fit(patterns, header_params, type_id, args) == Fit::Yes)
    }

    /// Check if a name is registered.
    pub fn contains(&self, name: &str) -> bool {
        self.builtins.contains_key(name)
            || self.resolve_name(name).is_some()
            || self.alias(name).is_some()
    }

    /// Get TypeId for a name (user-defined types only).
    /// Resolves through aliases.
    pub fn get_type_id(&self, name: &str) -> Option<TypeId> {
        if let Some(id) = self.resolve_name(name) {
            return Some(id);
        }
        if let Some(target) = self.alias_target_name(name) {
            return self.resolve_name(&target);
        }
        // `io.IoError`: a module-qualified pattern keeps its module while the
        // program is checked, because the bare name means the program's own
        // type when it declares one (#2298).
        let (module, member) = name.split_once('.')?;
        self.imported_module_type_id(module, member)
    }

    /// Check if a type name refers to a `@resource` struct.
    pub fn is_resource_type(&self, name: &str) -> bool {
        if let Some(&id) = self.type_names.get(name) {
            return self.is_resource_type_by_id(id);
        }
        false
    }

    /// Check if a TypeId refers to a `@resource` struct.
    pub fn is_resource_type_by_id(&self, id: TypeId) -> bool {
        if let Some(TypeDef::Struct { is_resource, .. }) = self.types.get(id.0 as usize) {
            return *is_resource;
        }
        false
    }

    /// Where a resource sits in `ty` when no field path reaches it, so the
    /// whole value is owed: "a tuple", "a `Vec` element". None for a
    /// resource itself and for a struct, whose fields are paths.
    pub fn opaque_linear_shape(&self, ty: &Type) -> Option<String> {
        if self.is_directly_resource(ty) {
            return None;
        }
        let container = |base: &str| match base {
            "Vec" => "a `Vec` element".to_string(),
            "Map" => "a `Map` entry".to_string(),
            "Set" => "a `Set` element".to_string(),
            other => format!("a `{}` payload", other),
        };
        if ty.as_option().is_some() {
            return Some("an optional".to_string());
        }
        let (id, generic) = match ty {
            Type::Tuple(_) => return Some("a tuple".to_string()),
            Type::UnresolvedGeneric { name, args } if !args.is_empty() => return Some(container(name)),
            Type::Named(id) => (Some(*id), false),
            Type::Generic { base, args } => (Some(*base), !args.is_empty()),
            Type::UnresolvedNamed(name) => (self.get_type_id(name.trim()), false),
            _ => (None, false),
        };
        let Some(id) = id else {
            return Some("a type the checker does not recognise".to_string());
        };
        if generic {
            return Some(container(&self.type_name(id)));
        }
        match self.get(id) {
            Some(rask_types::TypeDef::Enum { .. }) => Some("an enum payload".to_string()),
            Some(rask_types::TypeDef::Union { .. }) => Some("a union member".to_string()),
            Some(rask_types::TypeDef::Struct { .. }) => None,
            _ => Some("a type the checker does not recognise".to_string()),
        }
    }

    /// `ty` is a `@resource` struct itself (or the box of a `@resource`
    /// interface), not something holding one. Its own
    /// `take self` methods are what consume it, so their bodies owe nothing.
    /// By id rather than by `Named`: a stdlib call's `File` can arrive as
    /// `UnresolvedNamed("File")`.
    pub fn is_directly_resource(&self, ty: &Type) -> bool {
        let id = match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => Some(*id),
            Type::UnresolvedNamed(name) => self.get_type_id(name.trim()),
            Type::InterfaceObject { decl: Some(id), .. } => return self.interface_is_resource(*id),
            _ => None,
        };
        id.is_some_and(|id| self.is_resource_type_by_id(id))
    }

    /// The calls that consume a value of type `ty` held in `name`, spelled
    /// for a fix: `drop(frame)` for a `Heap` box, else each public
    /// `take self` method in declaration order, with `…` standing in for any
    /// arguments (`responder.respond(…)`).
    ///
    /// All of them rather than one: a `Transaction` has `commit` and
    /// `rollback`, nothing in its declaration says which is the cleanup, and
    /// naming the wrong one in an `ensure` commits half-done work on every
    /// error exit. Private helpers (`Process.finish`) are left out, and so is
    /// a method from a narrower `extend`: `extend Vec<u8>`'s `freeze` isn't a
    /// way to consume a `Vec<Conn>`.
    ///
    /// A method that hands back another resource only moves the obligation,
    /// so it's chained to what consumes that: `lines.take().close()`, not
    /// `lines.take()`, which would leave the socket unclosed.
    pub fn consume_calls(&self, ty: &Type, name: &str) -> Vec<String> {
        self.consume_calls_from(ty, name, &[])
    }

    /// `consume_calls` for a value reached through the calls that returned
    /// the types in `chain`. A method that returns a type already on the
    /// chain gets no closer to consuming it (`c.renamed(…).close()` is only
    /// `c.close()` with more steps), so it's skipped; three calls deep is
    /// the backstop.
    fn consume_calls_from(&self, ty: &Type, name: &str, chain: &[Type]) -> Vec<String> {
        if let Some(payload) = ty.heap_payload() {
            // Freeing a box that holds a resource loses the resource.
            if self.type_is_transitive_resource(payload) {
                return Vec::new();
            }
            return vec![format!("drop({})", name)];
        }
        // TR20: a box of a `@resource` interface is consumed by the
        // interface's own `take self` methods.
        if let Type::InterfaceObject { decl: Some(id), .. } = ty {
            let Some(TypeDef::Interface { methods, .. }) = self.get(*id) else { return Vec::new() };
            return methods
                .iter()
                .filter(|m| m.self_param == SelfParam::Take)
                .map(|m| format!("{}.{}({})", name, m.name, if m.params.is_empty() { "" } else { "…" }))
                .collect();
        }
        let (id, args) = match ty {
            Type::Named(id) => (Some(*id), Vec::new()),
            Type::Generic { base, args } => (Some(*base), args.clone()),
            Type::UnresolvedNamed(n) => (self.get_type_id(n), Vec::new()),
            Type::UnresolvedGeneric { name, args } => (self.get_type_id(name), args.clone()),
            _ => return Vec::new(),
        };
        let Some(id) = id else { return Vec::new() };
        let (methods, params) = match self.get(id) {
            Some(def @ (TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. })) => (methods, def.type_params()),
            _ => return Vec::new(),
        };
        let declared: HashMap<String, Type> = params
            .iter()
            .cloned()
            .zip(args.iter().map(|a| match a {
                GenericArg::Type(t) => (**t).clone(),
            }))
            .collect();
        let mut chain = chain.to_vec();
        chain.push(self.resolve_type_names(ty));
        methods
            .iter()
            .filter(|m| m.self_param == SelfParam::Take && m.is_public)
            .filter(|m| self.header_fit(m, id, &args) != Fit::No)
            .flat_map(|m| {
                let call = format!("{}.{}({})", name, m.name, if m.params.is_empty() { "" } else { "…" });
                // The method's types are spelled with its `extend` header's
                // names (`extend Reader<T>` on a `struct Reader<R>`), bound
                // against the receiver's arguments on top of the declaration's.
                let mut subst = declared.clone();
                subst.extend(self.header_names(&m.owner_patterns, &m.header_params, id, &args));
                let ret = crate::interfaces::substitute_type(&m.ret, &subst);
                if !self.type_is_transitive_resource(&ret) {
                    return vec![call];
                }
                // Nothing to chain to (a loop, too deep, or no public
                // consumer): offering the bare call would advise a leak.
                if chain.len() >= 3 || chain.contains(&self.resolve_type_names(&ret)) {
                    return Vec::new();
                }
                self.consume_calls_from(&ret, &call, &chain)
            })
            .collect()
    }

    /// Whether the receiver arguments `args` (names resolved, variables
    /// applied) fit the header of the `extend` block that declared `sig`. A
    /// concrete part has to be the argument; a parameter binds anything.
    /// `Open` when the answer waits on an inference variable: `Two<string, B>`
    /// against a `Two<?, i64>`.
    pub fn header_fit(&self, sig: &MethodSig, base: TypeId, args: &[GenericArg]) -> Fit {
        self.patterns_fit(&sig.owner_patterns, &sig.header_params, base, args)
    }

    /// `header_fit` for a header given by its patterns and parameter names.
    pub fn patterns_fit(&self, patterns: &[TypeExpr], header_params: &[String], base: TypeId, args: &[GenericArg]) -> Fit {
        self.patterns_fit_binding(patterns, header_params, base, args).0
    }

    /// What the names in a block's header stand for in one instance:
    /// `Holder<Vec<T>>` read against `Holder<Vec<i64>>` has `T` = `i64`. A
    /// header of bare parameters (no patterns kept) names the type's own
    /// parameters in order. Mapping the type's own `T` to its whole argument
    /// instead made a block on `Holder<Vec<T>>` see `T` as `Vec<i64>` (#2575).
    pub fn header_names(&self, patterns: &[TypeExpr], header_params: &[String], base: TypeId, args: &[GenericArg]) -> HashMap<String, Type> {
        if patterns.is_empty() {
            let params = self.get(base).map(|d| d.type_params()).unwrap_or(&[]);
            if params.len() != args.len() {
                return HashMap::new();
            }
            return params.iter().zip(args).map(|(p, GenericArg::Type(t))| (p.clone(), (**t).clone())).collect();
        }
        self.patterns_fit_binding(patterns, header_params, base, args).1
    }

    /// `patterns_fit`, and what each of the header's names met:
    /// `Holder<Vec<T>>` against `Holder<Vec<i64>>` binds `T` to `i64`.
    fn patterns_fit_binding(
        &self,
        patterns: &[TypeExpr],
        header_params: &[String],
        base: TypeId,
        args: &[GenericArg],
    ) -> (Fit, HashMap<String, Type>) {
        if patterns.is_empty() {
            return (Fit::Yes, HashMap::new());
        }
        if patterns.len() != args.len() {
            return (Fit::No, HashMap::new());
        }
        let params = self.get(base).map(|d| d.type_params().to_vec()).unwrap_or_default();
        let is_param = |n: &str| header_params.iter().any(|p| p == n) || params.iter().any(|p| p == n);
        self.match_header(patterns, &is_param, args)
    }

    /// Does `written`, a header's name for a type, mean `id`? A program type
    /// that shares its name with a stdlib one gets a symbol (`Wrap#203`), so
    /// its written name is compared, and has to lead back to it from the code
    /// that declared it: `extend Wrap<Wrap<U>>` beside the stdlib's
    /// `net.Wrap` fitted no receiver at all.
    fn written_means(&self, written: &str, id: TypeId) -> bool {
        self.type_name(id) == written
            || (self.written_type_name(id) == written && self.resolve_name_as_declared_by(id, written) == Some(id))
    }

    /// The header patterns against the instance's arguments, `is_param`
    /// saying which words are parameters. What `bind_header_patterns` and
    /// `patterns_fit` share.
    pub(crate) fn match_header(
        &self,
        patterns: &[TypeExpr],
        is_param: &dyn Fn(&str) -> bool,
        args: &[GenericArg],
    ) -> (Fit, HashMap<String, Type>) {
        if patterns.len() != args.len() {
            return (Fit::No, HashMap::new());
        }
        let mut state = FitState::default();
        let fits = patterns
            .iter()
            .zip(args)
            .all(|(pattern, GenericArg::Type(actual))| self.pattern_fits(pattern, actual, is_param, &mut state));
        let fit = match (fits, state.open) {
            (false, _) => Fit::No,
            (true, false) => Fit::Yes,
            (true, true) => Fit::Open,
        };
        (fit, state.binds)
    }

    /// One header argument against the receiver's. Compared as written
    /// types, not as their text: `Wrap<[i64; 2]>` and `Wrap<i64?>` used to
    /// look their leaf up as a type *named* `[i64; 2]`, find none, and refuse
    /// every receiver, so the block's methods existed for no instance at all.
    ///
    /// A parameter binds what it meets, and meets the same type everywhere
    /// it appears: `Two<A, A>` is not `Two<i64, string>`. Wrappers are taken
    /// apart, so `Box2<T?>` fits `Box2<i64?>` and not `Box2<i64>`.
    ///
    /// `false` is a definite no. `true` with `state.open` set means "fits so
    /// far, if the variables it met turn out right".
    fn pattern_fits(
        &self,
        pattern: &TypeExpr,
        actual: &Type,
        is_param: &dyn Fn(&str) -> bool,
        state: &mut FitState,
    ) -> bool {
        let all = |parts: Vec<(&TypeExpr, &Type)>, state: &mut FitState| {
            parts.into_iter().all(|(p, a)| self.pattern_fits(p, a, is_param, state))
        };
        let bare_param = matches!(pattern, TypeExpr::Named { path, args, .. } if args.is_empty() && path.len() == 1 && is_param(&path[0]));
        if !bare_param && matches!(actual, Type::Var(_)) {
            state.open = true;
            return true;
        }
        match pattern {
            TypeExpr::Named { path, .. } if bare_param => {
                // Compared by name, but bound as it arrived: the bound type
                // is substituted into signatures, and `UnresolvedNamed("Item")`
                // there no longer equals the interface's `Named(Item)`.
                match state.binds.get(&path[0]) {
                    Some(bound) if self.resolve_type_names(bound) == self.resolve_type_names(actual) => true,
                    Some(bound) if bound.has_unsolved_var() || actual.has_unsolved_var() => {
                        state.open = true;
                        true
                    }
                    Some(_) => false,
                    None => {
                        state.binds.insert(path[0].clone(), actual.clone());
                        true
                    }
                }
            }
            TypeExpr::Tuple(parts) => {
                let Type::Tuple(elems) = actual else { return false };
                parts.len() == elems.len() && all(parts.iter().zip(elems).collect(), state)
            }
            TypeExpr::Named { path, args, .. } if !args.is_empty() => {
                let written = path.join(".");
                let (head_fits, actual_args) = match actual {
                    Type::Generic { base, args } => (self.written_means(&written, *base), args),
                    Type::UnresolvedGeneric { name, args } => (name.trim() == written, args),
                    _ => return false,
                };
                head_fits
                    && args.len() == actual_args.len()
                    && all(args.iter().zip(actual_args.iter().map(|GenericArg::Type(a)| &**a)).collect(), state)
            }
            TypeExpr::Optional(inner) => {
                actual.as_option().is_some_and(|a| self.pattern_fits(inner, a, is_param, state))
            }
            TypeExpr::Result { ok, err } => match actual {
                Type::Result { ok: a_ok, err: a_err } if **a_err != Type::None => {
                    self.pattern_fits(ok, a_ok, is_param, state) && self.pattern_fits(err, a_err, is_param, state)
                }
                _ => false,
            },
            TypeExpr::Array { elem, len } => {
                let Type::Array { elem: a_elem, len: a_len } = actual else { return false };
                let len_fits = match (len.trim().parse::<usize>(), a_len) {
                    (Ok(n), ArrayLen::Known(m)) => n == *m,
                    (Ok(_), ArrayLen::Of(_)) => true,
                    (Err(_), _) => true,
                };
                len_fits && self.pattern_fits(elem, a_elem, is_param, state)
            }
            // Any other part that names a parameter (a function type) binds
            // whatever is there.
            _ if pattern.mentions(is_param) => true,
            _ => match super::parse_type::resolve_type_expr(pattern, self) {
                Ok(t) if self.resolve_type_names(&t) == self.resolve_type_names(actual) => true,
                Ok(_) if actual.has_unsolved_var() => {
                    state.open = true;
                    true
                }
                _ => false,
            },
        }
    }

    /// A `take self` method on `ty` is what consumes it, so its body owes
    /// nothing for `self`: a `@resource`'s own methods, and those of the
    /// compiler-provided owners whose linearity comes from what they hold
    /// (`Vec.consume` drains with `pop`, and an empty vector owes nothing).
    pub fn take_self_consumes(&self, ty: &Type) -> bool {
        if self.is_directly_resource(ty) || ty.heap_payload().is_some() {
            return true;
        }
        self.is_obligation_container(ty)
    }

    /// ER42/L1: TypeId is transitively linear (carries a `@resource` directly
    /// or through any nested field/variant). Computed by
    /// `propagate_resource_linearity` and queried during ownership checking.
    pub fn is_transitive_resource_by_id(&self, id: TypeId) -> bool {
        match self.types.get(id.0 as usize) {
            Some(TypeDef::Struct { is_transitive_resource, .. }) => *is_transitive_resource,
            Some(TypeDef::Enum { is_transitive_resource, .. }) => *is_transitive_resource,
            _ => false,
        }
    }

    /// ER42/L1: A `Type` value is transitively linear. Walks through tuples,
    /// arrays, slices, Result, and Generic args so containers of linear values
    /// inherit the obligation. Interface objects and unresolved/error types are
    /// non-linear, except `any I` of a `@resource` interface (TR20).
    pub fn type_is_transitive_resource(&self, ty: &Type) -> bool {
        match ty {
            Type::Named(id) => self.is_transitive_resource_by_id(*id),
            Type::Generic { base, args } => {
                if self.is_transitive_resource_by_id(*base) {
                    return true;
                }
                // A link names a node and owns nothing: a struct with a
                // `Link<File>` field owes no close (mem.racks/RK23).
                if self.is_nonlinear_wrapper(ty) {
                    return false;
                }
                args.iter().any(|a| match a {
                    rask_types::GenericArg::Type(t) => self.type_is_transitive_resource(t),
                })
            }
            Type::Tuple(elems) => elems.iter().any(|t| self.type_is_transitive_resource(t)),
            Type::Array { elem, .. } => {
                self.type_is_transitive_resource(elem)
            }
            Type::Result { ok, err } => {
                self.type_is_transitive_resource(ok) || self.type_is_transitive_resource(err)
            }
            Type::Union(variants) => variants.iter().any(|v| self.type_is_transitive_resource(v)),
            Type::UnresolvedNamed(name) => {
                let base = name;
                self.type_names
                    .get(base)
                    .map_or(false, |id| self.is_transitive_resource_by_id(*id))
            }
            Type::UnresolvedGeneric { name, args } => {
                let base_name = name;
                if let Some(&id) = self.type_names.get(base_name) {
                    if self.is_transitive_resource_by_id(id) {
                        return true;
                    }
                }
                if self.is_nonlinear_wrapper(ty) {
                    return false;
                }
                args.iter().any(|a| match a {
                    rask_types::GenericArg::Type(t) => self.type_is_transitive_resource(t),
                })
            }
            Type::Heap(inner) => self.type_is_transitive_resource(inner),
            Type::InterfaceObject { decl: Some(id), .. } => self.interface_is_resource(*id),
            _ => false,
        }
    }

    /// Is `any I` of this interface linear: declared `@resource`
    /// (type.interfaces/TR20)?
    /// TR20: declared `@resource`, or extends an interface that is.
    pub fn interface_is_resource(&self, id: TypeId) -> bool {
        let mut seen = std::collections::HashSet::new();
        let mut work = vec![id];
        while let Some(at) = work.pop() {
            if !seen.insert(at) {
                continue;
            }
            let Some(TypeDef::Interface { resource, super_interfaces, .. }) = self.get(at) else { continue };
            if *resource {
                return true;
            }
            work.extend(super_interfaces.iter().filter_map(|p| self.parent_interface(at, p)));
        }
        false
    }

    /// Is a value of this type *itself* a linear obligation — something the
    /// language requires be consumed exactly once?
    ///
    /// A `@resource` struct or enum is, directly or transitively. So is a
    /// `Heap<T>`, whatever the payload: `Heap(…)` allocates a block and exactly
    /// one consume gives it back (mem.heap/HP1, HP2).
    ///
    /// An aggregate holding a `Heap<T>` is not. Storing a block in a field, a
    /// tuple, an array or an enum payload consumes it (HP4/L5) — the aggregate
    /// owns it from then on and its release gives the block back, which is what
    /// makes `Cons(i64, Heap<List>)` work and `drop(h.inner)` an error. An
    /// aggregate holding a `@resource` still owes one: there are no
    /// destructors, so nothing but an explicit consume ever closes one, and a
    /// tuple has no name to charge but its own. Ask
    /// [`Self::holds_linear_value`] for the other question, "is there anything
    /// linear anywhere in here", which is what rules a `Vec<Heap<i64>>` out.
    ///
    /// A wrapper is not an aggregate: `T?` and `T or E` carry their payload
    /// linearly (RC4 — an optional resource must be matched and consumed),
    /// because nothing walks a wrapper and consumes what is behind its tag.
    ///
    /// The two used to be one predicate, and every caller got whichever answer
    /// the other one needed. It went unnoticed while `Heap<i64>` wasn't linear
    /// at all; once it was, a tuple of them became an obligation nothing could
    /// discharge (#1256).
    pub fn is_linear_value(&self, ty: &Type) -> bool {
        if ty.heap_payload().is_some() {
            return true;
        }
        // conc.sync/SH9: a box holding something consumed exactly once is
        // consumed exactly once itself, by `take()`. Otherwise dropping the
        // box leaked what it held, and a second handle was a second owner.
        if let Some(payload) = self.shared_payload(ty) {
            return self.is_linear_value(payload);
        }
        match ty {
            Type::Named(id) => self.is_transitive_resource_by_id(*id),
            Type::Generic { base, args } => {
                if self.is_obligation_container(ty) {
                    return self.container_holds_linear(args);
                }
                !self.is_nonlinear_wrapper(ty)
                    && (self.is_transitive_resource_by_id(*base)
                        || self.instance_slot_owes(*base, args))
            }
            Type::UnresolvedGeneric { name, args } => {
                if self.is_obligation_container(ty) {
                    return self.container_holds_linear(args);
                }
                !self.is_nonlinear_wrapper(ty)
                    && self
                        .type_names
                        .get(name)
                        .is_some_and(|&id| self.is_transitive_resource_by_id(id))
            }
            Type::UnresolvedNamed(name) => {
                let base = name;
                self.type_names
                    .get(base)
                    .map_or(false, |id| self.is_transitive_resource_by_id(*id))
            }
            // A union's value *is* one of its members, and a wrapper carries its
            // payload behind a tag with nothing to walk it — so both are linear
            // when what they hold is. Only the aggregates that own and release
            // their slots ask `slot_owes` instead.
            Type::Union(members) => members.iter().any(|t| self.is_linear_value(t)),
            Type::Result { ok, err } => self.is_linear_value(ok) || self.is_linear_value(err),
            Type::Tuple(elems) => elems.iter().any(|t| self.slot_owes(t)),
            Type::Array { elem, .. } => self.slot_owes(elem),
            // TR20: the box of a `@resource` interface is consumed like the
            // resource it may hold.
            Type::InterfaceObject { decl: Some(id), .. } => self.interface_is_resource(*id),
            _ => false,
        }
    }

    /// The value a `Shared<T, S>` holds.
    pub fn shared_payload<'t>(&self, ty: &'t Type) -> Option<&'t Type> {
        match self.shared_args(ty)?.first()? {
            GenericArg::Type(t) => Some(t),
        }
    }

    /// Does a generic struct or enum, at these type arguments, hold a field or
    /// payload that owes a consume? `Holder<Conn>` does when `Holder<T>` has
    /// an `item: T`. The declaration alone can't say — `T` is linear only at
    /// some instantiations — so `is_transitive_resource` was false and a
    /// `Holder<Conn>` was dropped with no error (#1366).
    /// Can a `Heap` holding `ty` be cloned? Its clone is a new block with a
    /// copy of the value (mem.heap, Cloneable), so it is a new obligation, not
    /// a second one for the same block. What the copy can't do is duplicate
    /// something consumed exactly once or a handle with no `clone`.
    pub fn heap_payload_clones(&self, payload: &Type) -> bool {
        !self.is_linear_value(payload) && self.uncloneable_handle(payload).is_none()
    }

    /// Is `clone` on a `ty` refused (mem.linear/L8)? A value consumed
    /// exactly once has no copy, except a `Heap` whose payload clones: its
    /// clone is a block of its own. So is a value with such a part anywhere
    /// inside: a struct holding a `Vec<Heap<T>>` owes nothing itself, but
    /// copying it field by field would clone the vector. Deriving asks the
    /// same question, so that struct gets no `clone` whose body fails at
    /// its declaration, and `bag.clone()` is refused where it's written.
    pub fn clone_refused(&self, ty: &Type) -> bool {
        self.clone_refusing_part(ty).is_some()
    }

    /// The part of `ty` whose clone is refused: `ty` itself when it is
    /// consumed exactly once, else the one found inside (`Vec<Heap<Item>>`
    /// in a `Bag`).
    pub fn clone_refusing_part(&self, ty: &Type) -> Option<Type> {
        self.clone_refused_in(ty, &mut HashSet::new())
    }

    fn clone_refused_in(&self, ty: &Type, seen: &mut HashSet<TypeId>) -> Option<Type> {
        // An optional, tuple, array or result clones part by part, so it is
        // refused only for a part. Asked of the whole, `Heap<T>?` read as
        // linear with no clonable box and refused every holder of one.
        if let Some(inner) = ty.as_option() {
            return self.clone_refused_in(inner, seen);
        }
        match ty {
            Type::Tuple(elems) | Type::Union(elems) => {
                return elems.iter().find_map(|t| self.clone_refused_in(t, seen));
            }
            Type::Array { elem, .. } => return self.clone_refused_in(elem, seen),
            Type::Result { ok, err } => {
                return self.clone_refused_in(ok, seen).or_else(|| self.clone_refused_in(err, seen));
            }
            _ => {}
        }
        // A box's clone is a new block holding a clone of its payload.
        if let Some(payload) = ty.heap_payload() {
            if self.uncloneable_handle(payload).is_some() {
                return Some(ty.clone());
            }
            return self.clone_refused_in(payload, seen).map(|_| ty.clone());
        }
        if self.is_linear_value(ty) {
            return Some(ty.clone());
        }
        if self.is_nonlinear_wrapper(ty) {
            return None;
        }
        let parts = |id: TypeId, seen: &mut HashSet<TypeId>| {
            if !seen.insert(id) {
                return None;
            }
            match self.types.get(id.0 as usize) {
                Some(TypeDef::Struct { fields, .. }) => fields.iter().find_map(|(_, t)| self.clone_refused_in(t, seen)),
                Some(TypeDef::Enum { variants, .. }) => {
                    variants.iter().flat_map(|(_, f)| f).find_map(|t| self.clone_refused_in(t, seen))
                }
                _ => None,
            }
        };
        match ty {
            Type::Named(id) => parts(*id, seen),
            Type::Generic { base, args } => parts(*base, seen).or_else(|| {
                args.iter().find_map(|a| match a {
                    GenericArg::Type(t) => self.clone_refused_in(t, seen),
                })
            }),
            _ => None,
        }
    }

    /// A `@copies_elements` method whose copies outlive the call: they land in
    /// a new container (`chunks`, `snapshot`) or in `self` (`push_all`).
    /// `get`, `first`, `values` and `sum` hand out a view of an element, which
    /// shares nothing. `clone` answers for itself where it's resolved.
    pub fn copies_into_storage(&self, base: rask_types::TypeId, method: &str) -> bool {
        if method == "clone" {
            return false;
        }
        let Some(rask_types::TypeDef::Struct { methods, .. }) = self.get(base) else {
            return false;
        };
        let Some(sig) = methods.iter().find(|m| m.name == method && m.effect.copies_elements) else {
            return false;
        };
        let ret = sig.ret.as_option().unwrap_or(&sig.ret);
        let names = self.type_name_map();
        !matches!(ret, Type::UnresolvedNamed(_)) && ret.head_name(&names) != Some("Sequence")
    }

    /// A handle that frees itself and has no `clone`, where cloning `ty` would
    /// copy it: the value itself, an element of a container whose clone copies
    /// its elements, a field or a payload. Copying the handle's pointer leaves
    /// two owners to free one block (#1887).
    ///
    /// An `any I` box counts too (TR11). A copy of whatever holds it would
    /// share the box, so a change through one copy shows in the other, and if
    /// one goes to another task both write it (#2318). Only a bare box whose
    /// interface declares `func clone(self) -> any I` clones (`box_clones`).
    pub fn uncloneable_handle(&self, ty: &Type) -> Option<Type> {
        if let Type::InterfaceObject { decl: Some(id), .. } = ty {
            if self.box_clones(*id) {
                return None;
            }
        }
        self.uncloneable_handle_in(ty, false, &mut Vec::new(), 0)
    }

    /// The handle a direct `x.clone()` call would copy, if any. Unlike
    /// `uncloneable_handle`, a struct or enum that writes its own `clone`
    /// ends the walk: the call runs that body, and a tuple, optional, field
    /// or payload holding it clones it by calling it too. `Wrap.clone`
    /// building a fresh box shares nothing, and what the body does with a box
    /// is checked where it does it (#2436). A container or array clones each
    /// element by calling its clone (type.generics/CL1), so a `Vec<Wrap>`
    /// clones too. An `extend Wrap<i64>` clone is `Wrap<i64>`'s alone.
    pub fn clone_call_handle(&self, ty: &Type) -> Option<Type> {
        if let Type::InterfaceObject { decl: Some(id), .. } = ty {
            if self.box_clones(*id) {
                return None;
            }
        }
        self.uncloneable_handle_in(ty, true, &mut Vec::new(), 0)
    }

    /// Does `any I` clone? Only when the interface declares `func clone(self)
    /// -> any I`, naming its own box (type.interfaces/TR11). Each type fills
    /// that slot with its own `clone(self) -> Self`, which the box's slot
    /// runs and boxes. A `clone` of any other shape in an interface gives the
    /// box nothing to call.
    pub fn box_clones(&self, interface: TypeId) -> bool {
        let Some(TypeDef::Interface { methods, .. }) = self.get(interface) else { return false };
        methods.iter().any(|m| self.is_box_clone(m, interface))
    }

    /// `func clone(self) -> any I` on interface `I`, as `I` declares it. A
    /// generic `I` names its own box with its own parameters in order: in
    /// `interface Sub<U>`, `any Sub<U>`. A `clone` giving `any Sub<i64>` hands
    /// a `Sub<string>` box's copy back as a box of another type (#2687).
    pub fn is_box_clone(&self, m: &rask_types::MethodSig, interface: TypeId) -> bool {
        let Type::InterfaceObject { decl: Some(d), args, .. } = &m.ret else { return false };
        let Some(TypeDef::Interface { type_params, .. }) = self.get(interface) else { return false };
        m.name == "clone"
            && m.self_param == rask_types::SelfParam::Value
            && m.params.is_empty()
            && *d == interface
            && args.len() == type_params.len()
            && args.iter().zip(type_params).all(|(a, p)| matches!(a, Type::UnresolvedNamed(n) if *n == p.name))
    }

    /// The `clone` an `any I` box's interface declares. One that returns
    /// `Self` can't be called through the box: the box has erased the type
    /// `Self` names (TR2).
    pub fn boxed_clone(&self, ty: &Type) -> Option<&rask_types::MethodSig> {
        let Type::InterfaceObject { decl: Some(id), .. } = ty else { return None };
        let Some(TypeDef::Interface { methods, .. }) = self.get(*id) else { return None };
        methods.iter().find(|m| m.name == "clone" && m.params.is_empty())
    }

    /// The `clone` an `any I` box's interface inherits, when `I` declares none
    /// itself. That `clone` gives the parent's box or `Self`, never `any I`,
    /// so it can't clone this box (TR11); `I` has to declare its own.
    ///
    /// Everything is spelled the way `I`'s declaration reads, since that is
    /// where the fix goes: for `interface Sub<U>: Boxed<U>` the parent is
    /// `Boxed<U>` and its clone returns `any Boxed<U>`, whatever `U` the box
    /// at hand was made with.
    pub fn inherited_clone(&self, ty: &Type) -> Option<InheritedClone> {
        let Type::InterfaceObject { decl: Some(id), .. } = ty else { return None };
        if self.boxed_clone(ty).is_some() {
            return None;
        }
        let Some(TypeDef::Interface { type_params, .. }) = self.get(*id) else { return None };
        let own_args = type_params.iter().map(|p| Type::UnresolvedNamed(p.name.clone())).collect();
        let own = self.shown_name(*id);
        let own_box = self.display_type(&Type::InterfaceObject { interface_name: own.clone(), decl: Some(*id), args: own_args });
        // Each interface reached, with its parameters in `I`'s terms.
        let mut seen = vec![*id];
        let mut work = vec![(*id, HashMap::new())];
        while let Some((at, at_args)) = work.pop() {
            let Some(TypeDef::Interface { super_interfaces, .. }) = self.get(at) else { continue };
            for p in super_interfaces {
                let Some(pid) = self.parent_interface(at, p) else { continue };
                if seen.contains(&pid) {
                    continue;
                }
                seen.push(pid);
                let written: &[TypeExpr] = match p {
                    TypeExpr::Named { args, .. } => args,
                    _ => &[],
                };
                let args: Vec<Type> = written
                    .iter()
                    .map(|a| {
                        let t = super::parse_type::resolve_type_expr(a, self).unwrap_or_else(|_| Type::UnresolvedNamed(a.to_string()));
                        crate::interfaces::substitute_type(&t, &at_args)
                    })
                    .collect();
                let parent_args = self.interface_arg_map(pid, &args);
                let Some(TypeDef::Interface { methods, .. }) = self.get(pid) else { continue };
                if let Some(m) = methods.iter().find(|m| m.name == "clone" && m.params.is_empty()) {
                    let parent_box = Type::InterfaceObject { interface_name: self.shown_name(pid), decl: Some(pid), args };
                    let parent = self.display_type(&parent_box);
                    return Some(InheritedClone {
                        own,
                        own_box,
                        parent: parent.strip_prefix("any ").unwrap_or(&parent).to_string(),
                        returns: self.display_type(&crate::interfaces::substitute_type(&m.ret, &parent_args)),
                        returns_self: m.ret.contains(&|t: &Type| matches!(t, Type::UnresolvedNamed(n) if n == "Self")),
                    });
                }
                work.push((pid, parent_args));
            }
        }
        None
    }

    /// A `clone` the type wrote itself, shaped the way a holder's clone calls
    /// it: `func clone(self) -> Self`. One that takes or mutates `self`,
    /// wants more arguments or returns something else isn't the copy a
    /// holder makes, so the type's fields still decide.
    fn is_own_clone(&self, m: &rask_types::MethodSig, id: TypeId) -> bool {
        m.origin == rask_types::MethodOrigin::Declared && self.clone_shaped(m, id)
    }

    /// `func clone(self) -> Self` on `owner` (type.generics/CL2): the only
    /// `clone` that `x.clone()`, a derived clone and a container's clone can
    /// call, and the one that fills an interface's `func clone(self) -> any I`.
    /// Another shape is refused where it is written (E1013).
    pub fn clone_shaped(&self, m: &rask_types::MethodSig, owner: TypeId) -> bool {
        m.self_param == rask_types::SelfParam::Value && m.params.is_empty() && self.names_type(&m.ret, owner)
    }

    /// `depth` counts the generic instances between `ty` and the one the walk
    /// started at. A struct that holds itself at a bigger type behind a `Vec`
    /// (`n: Vec<Grow<(T, T)>>`) has a new instance at every step, which `seen`
    /// never matches; past either limit nothing more is looked for (CT68).
    /// `written` says a struct or enum's own written `clone` runs here: true
    /// for a `clone` call, which reaches every element, field and payload
    /// through their clones; false for a copy that only copies bytes.
    fn uncloneable_handle_in(
        &self,
        ty: &Type,
        written: bool,
        seen: &mut Vec<(TypeId, Vec<GenericArg>)>,
        depth: usize,
    ) -> Option<Type> {
        if depth > rask_types::INSTANTIATION_LIMIT || rask_types::past_size_limit(ty) {
            return None;
        }
        let (id, args): (TypeId, &[GenericArg]) = match ty {
            Type::Named(id) => (*id, &[]),
            Type::Generic { base, args } => (*base, args),
            Type::Tuple(parts) | Type::Union(parts) => {
                return parts.iter().find_map(|t| self.uncloneable_handle_in(t, written, seen, depth));
            }
            Type::Array { elem, .. } | Type::Heap(elem) => return self.uncloneable_handle_in(elem, written, seen, depth),
            Type::Result { ok, err } => {
                return self
                    .uncloneable_handle_in(ok, written, seen, depth)
                    .or_else(|| self.uncloneable_handle_in(err, written, seen, depth));
            }
            Type::InterfaceObject { .. } => return Some(ty.clone()),
            _ => return None,
        };
        let def = self.get(id)?;
        let declares_clone = match def {
            TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. } => {
                methods.iter().any(|m| m.name == "clone")
            }
            _ => true,
        };
        if def.runtime_handle().is_some_and(|h| h.release.is_some()) {
            if !declares_clone {
                return Some(ty.clone());
            }
            return args.iter().find_map(|a| match a {
                GenericArg::Type(t) => self.uncloneable_handle_in(t, written, seen, depth + 1),
            });
        }
        if written && crate::reflect::instance_method(self, ty, "clone").is_some_and(|m| self.is_own_clone(m, id)) {
            return None;
        }
        if seen.iter().any(|(i, a)| *i == id && a.as_slice() == args) {
            return None;
        }
        seen.push((id, args.to_vec()));
        let (params, slots): (&Vec<String>, Vec<&Type>) = match def {
            TypeDef::Struct { type_params, fields, .. } => (type_params, fields.iter().map(|(_, t)| t).collect()),
            TypeDef::Enum { type_params, variants, .. } => {
                (type_params, variants.iter().flat_map(|(_, ts)| ts.iter()).collect())
            }
            _ => return None,
        };
        let subst: HashMap<String, Type> = params
            .iter()
            .zip(args)
            .filter_map(|(p, a)| match a {
                GenericArg::Type(t) => Some((p.clone(), (**t).clone())),
            })
            .collect();
        slots
            .into_iter()
            .find_map(|t| {
                self.uncloneable_handle_in(&crate::interfaces::substitute_type(t, &subst), written, seen, depth + 1)
            })
    }

    fn instance_slot_owes(&self, base: TypeId, args: &[GenericArg]) -> bool {
        let (params, slots): (&Vec<String>, Vec<&Type>) = match self.get(base) {
            Some(TypeDef::Struct { type_params, fields, .. }) => {
                (type_params, fields.iter().map(|(_, t)| t).collect())
            }
            Some(TypeDef::Enum { type_params, variants, .. }) => {
                (type_params, variants.iter().flat_map(|(_, ts)| ts.iter()).collect())
            }
            _ => return false,
        };
        let subst: HashMap<String, Type> = params
            .iter()
            .zip(args)
            .filter_map(|(p, a)| match a {
                GenericArg::Type(t) => Some((p.clone(), (**t).clone())),
            })
            .collect();
        if !subst.values().any(|t| self.holds_linear_value(t)) {
            return false;
        }
        slots
            .into_iter()
            .any(|t| self.slot_owes(&crate::interfaces::substitute_type(t, &subst)))
    }

    /// A slot inside an aggregate: does it leave the aggregate owing a consume?
    ///
    /// A `Heap<T>` doesn't when releasing it loses nothing: the aggregate's
    /// release gives the block back. Neither does a `Heap<T>?`, or `??`, whose
    /// release gives it back when one is there. Seen only bare, `[Heap<i64>?; 2]`
    /// owed a consume that `[Heap<i64>; 2]` didn't, and its derived `clone` was
    /// refused (#2431). A box around a `@resource` does owe: releasing it would
    /// drop the resource unconsumed. A bare `@resource` owes too, and the
    /// aggregate is the only name left to charge.
    fn slot_owes(&self, ty: &Type) -> bool {
        let mut slot = ty;
        while let Some(inner) = slot.as_option() {
            slot = inner;
        }
        if slot.heap_payload().is_some() {
            return self.release_loses(slot);
        }
        self.is_linear_value(ty)
    }

    /// Does this type hold a linear value anywhere inside it?
    ///
    /// RC1/RC3 asks this about a `Vec`'s element and a `Map`'s key and value: a
    /// container can't consume what it drops, so a linear element is rejected at
    /// the type — `Vec<(Heap<i64>, i64)>` as much as `Vec<Heap<i64>>`.
    ///
    /// Deliberately narrower than [`Self::type_is_transitive_resource`], which
    /// recurses into *every* generic argument and so treats `Handle<File>` as
    /// linear. For the container-element rule that is a false positive — the
    /// spec's own `Vec<Handle<Connection>>` example is legal.
    /// What `drop` on a box would lose from `ty`, its payload. Releasing the
    /// box releases what it holds, nested boxes included (mem.heap, Drop
    /// Behavior), so only something that owes a consume of its own is lost: a
    /// `@resource`, or a container of them.
    pub fn release_loses(&self, ty: &Type) -> bool {
        if let Some(payload) = ty.heap_payload() {
            return self.release_loses(payload);
        }
        match ty {
            Type::Tuple(elems) | Type::Union(elems) => elems.iter().any(|t| self.release_loses(t)),
            Type::Array { elem, .. } => self.release_loses(elem),
            Type::Result { ok, err } => self.release_loses(ok) || self.release_loses(err),
            Type::Generic { base, args } if self.type_name(*base) == "Option" => args
                .iter()
                .any(|a| matches!(a, GenericArg::Type(t) if self.release_loses(t))),
            _ => self.holds_linear_value(ty),
        }
    }

    /// RC6: the first fixed array inside `ty` whose elements must be
    /// consumed. Nothing moves one element out of an array, so it could only
    /// be dropped whole, losing them.
    ///
    /// A generic type is followed into its fields at these arguments, since
    /// `Pair<Conn>` makes a `[T; 2]` field an array of resources that its
    /// declaration didn't have. A plain named type was checked where it was
    /// declared.
    pub fn resource_array(&self, ty: &Type) -> Option<Type> {
        self.resource_array_in(ty, &mut Vec::new())
    }

    fn resource_array_in(&self, ty: &Type, open: &mut Vec<Type>) -> Option<Type> {
        let type_args = |args: &[GenericArg]| -> Vec<Type> {
            args.iter().map(|a| match a {
                GenericArg::Type(t) => (**t).clone(),
            }).collect()
        };
        match ty {
            Type::Array { elem, .. } if self.release_loses(elem) => Some(ty.clone()),
            Type::Array { elem, .. } => self.resource_array_in(elem, open),
            Type::Tuple(elems) | Type::Union(elems) => elems.iter().find_map(|t| self.resource_array_in(t, open)),
            Type::Result { ok, err } => {
                self.resource_array_in(ok, open).or_else(|| self.resource_array_in(err, open))
            }
            Type::UnresolvedGeneric { args, .. } => {
                type_args(args).iter().find_map(|t| self.resource_array_in(t, open))
            }
            Type::Heap(inner) => self.resource_array_in(inner, open),
            Type::Generic { base, args } => {
                let args = type_args(args);
                if let Some(found) = args.iter().find_map(|t| self.resource_array_in(t, open)) {
                    return Some(found);
                }
                // A recursive generic (`Node<T>` holding a `Node<T>?`) is walked once.
                if open.contains(ty) || !args.iter().any(|t| self.release_loses(t)) {
                    return None;
                }
                let (params, slots): (&Vec<String>, Vec<&Type>) = match self.get(*base) {
                    Some(TypeDef::Struct { type_params, fields, .. }) => {
                        (type_params, fields.iter().map(|(_, t)| t).collect())
                    }
                    Some(TypeDef::Enum { type_params, variants, .. }) => {
                        (type_params, variants.iter().flat_map(|(_, ts)| ts.iter()).collect())
                    }
                    _ => return None,
                };
                let subst: HashMap<String, Type> = params.iter().cloned().zip(args).collect();
                open.push(ty.clone());
                let found = slots
                    .into_iter()
                    .find_map(|t| self.resource_array_in(&crate::interfaces::substitute_type(t, &subst), open));
                open.pop();
                found
            }
            _ => None,
        }
    }

    pub fn holds_linear_value(&self, ty: &Type) -> bool {
        if self.is_linear_value(ty) {
            return true;
        }
        match ty {
            Type::Generic { args, .. } => {
                !self.is_nonlinear_wrapper(ty)
                    && args
                        .iter()
                        .any(|a| matches!(a, GenericArg::Type(t) if self.holds_linear_value(t)))
            }
            Type::UnresolvedGeneric { args, .. } => {
                !self.is_nonlinear_wrapper(ty)
                    && args
                        .iter()
                        .any(|a| matches!(a, GenericArg::Type(t) if self.holds_linear_value(t)))
            }
            Type::Tuple(elems) | Type::Union(elems) => {
                elems.iter().any(|t| self.holds_linear_value(t))
            }
            Type::Array { elem, .. } | Type::Heap(elem) => self.holds_linear_value(elem),
            Type::Result { ok, err } => {
                self.holds_linear_value(ok) || self.holds_linear_value(err)
            }
            _ => false,
        }
    }

    /// Why a value of this type has to stay on the task that made it, if it
    /// does: it's a `Local` box, which takes no lock (conc.sync/SH7), its
    /// declaration says `@local` (mem.resources/RL1), or it carries a link
    /// (`mem.ownership/T2`). A `Readers` or `Mutex` box may cross whatever
    /// else it holds.
    ///
    /// The one test for it. The checker asks at a `spawn` and for every
    /// closure literal; monomorphization asks again for a closure in a generic
    /// body, whose capture types are only concrete per instantiation.
    pub fn task_bound(&self, ty: &Type) -> Option<TaskBound> {
        self.task_bound_inner(ty, &mut Vec::new(), BoundMode::Task)
    }

    /// What keeps a value on one side of a borrowing task (conc.async/B3):
    /// what keeps it on its task, and a rack as well. A rack isn't
    /// task-bound, since moving it takes its links along; two sides
    /// *borrowing* one would both write its edge index whenever either stores
    /// a link.
    pub fn side_bound(&self, ty: &Type) -> Option<TaskBound> {
        self.task_bound_inner(ty, &mut Vec::new(), BoundMode::Side)
    }

    /// Whether storing a value of this type records a link with a rack: it is
    /// or holds one, and isn't a `Staged` buffer, whose links aren't edges
    /// (mem.racks/RK17). A rack it holds doesn't count; its links are its own.
    pub fn holds_registered_link(&self, ty: &Type) -> bool {
        self.task_bound_inner(ty, &mut Vec::new(), BoundMode::Store).is_some()
    }

    /// Whether a value of this type is or holds a rack, and so can delete
    /// nodes through a `mutate` use of it.
    pub fn holds_rack(&self, ty: &Type) -> bool {
        self.task_bound_inner(ty, &mut Vec::new(), BoundMode::Racks).is_some()
    }

    /// Whether a value of this type is or holds a `[T]`, however deep: in a
    /// field, a `Vec`'s elements or a type argument.
    pub fn holds_view(&self, ty: &Type) -> bool {
        self.task_bound_inner(ty, &mut Vec::new(), BoundMode::Views).is_some()
    }

    /// Whether a value of this type can hold something that points into a
    /// frame, however deep: a closure, a sequence, a link, an `any I` box, or
    /// a type parameter, which may be any of those. `Vec<i64>` can't.
    pub fn holds_frame_pointer(&self, ty: &Type) -> bool {
        self.task_bound_inner(ty, &mut Vec::new(), BoundMode::Frames).is_some()
    }

    /// Whether a value of this type has to be walked as it leaves for another
    /// task: for racks to cut (mem.racks/RK24), or for a closure that captured
    /// a link, a `Local` box or a `@local` value (conc.sync/SH7). It holds a
    /// rack, a closure, whose type doesn't say what it captured (#2221), or an
    /// `any I` box, whose concrete value only its vtable knows (#2291).
    pub fn cut_on_crossing(&self, ty: &Type) -> bool {
        self.task_bound_inner(ty, &mut Vec::new(), BoundMode::Cut).is_some()
    }

    /// The node types of every rack a value of this type holds by value,
    /// however deep: `World { conns: Rack<Conn> }` gives `[Conn]`. A link
    /// owns nothing, so a rack it points into isn't held.
    ///
    /// An `any I` box may hold any type declared to implement `I`, so it
    /// holds the racks of each (#2317). `None` when one of those is generic:
    /// what its parameters were where it was boxed isn't known here.
    pub fn rack_nodes(&self, ty: &Type) -> Option<Vec<Type>> {
        let mut out = Vec::new();
        let mut known = true;
        self.rack_nodes_in(ty, &mut Vec::new(), &mut out, &mut known);
        known.then_some(out)
    }

    /// The types declared to implement the interface an `any I` boxes, in
    /// declaration order.
    fn boxable_types(&self, decl: Option<TypeId>, name: &str) -> Vec<TypeId> {
        let iface = match decl {
            Some(id) => InterfaceIdent::Declared(id),
            None => InterfaceIdent::Builtin(name.to_string()),
        };
        let mut ids: Vec<TypeId> = self
            .conformances
            .keys()
            .copied()
            .filter(|&id| self.declares_conformance_to(id, iface.clone(), &TypeExpr::named(name)))
            .collect();
        ids.sort_by_key(|id| id.0);
        ids
    }

    fn rack_nodes_in(&self, ty: &Type, seen: &mut Vec<TypeId>, out: &mut Vec<Type>, known: &mut bool) {
        let generic = |base: &str, args: &[GenericArg], seen: &mut Vec<TypeId>, out: &mut Vec<Type>, known: &mut bool| {
            if base == "Link" {
                return;
            }
            for GenericArg::Type(t) in args {
                if base == "Rack" {
                    out.push((**t).clone());
                }
                self.rack_nodes_in(t, seen, out, known);
            }
        };
        match ty {
            Type::Named(id) => self.def_rack_nodes(*id, seen, out, known),
            Type::UnresolvedNamed(name) => {
                if let Some(&id) = self.type_names.get(name) {
                    self.def_rack_nodes(id, seen, out, known);
                }
            }
            Type::Generic { base, args } => {
                generic(self.builtin_generic_name(ty).as_deref().unwrap_or(""), args, seen, out, known);
                self.def_rack_nodes(*base, seen, out, known);
            }
            Type::UnresolvedGeneric { name, args } => {
                generic(self.builtin_generic_name(ty).as_deref().unwrap_or(""), args, seen, out, known);
                if let Some(&id) = self.type_names.get(name) {
                    self.def_rack_nodes(id, seen, out, known);
                }
            }
            Type::Tuple(elems) | Type::Union(elems) => {
                for t in elems {
                    self.rack_nodes_in(t, seen, out, known);
                }
            }
            Type::Array { elem, .. } | Type::Heap(elem) => self.rack_nodes_in(elem, seen, out, known),
            Type::InterfaceObject { interface_name, decl, .. } => {
                for id in self.boxable_types(*decl, interface_name) {
                    let generic = match self.types.get(id.0 as usize) {
                        Some(TypeDef::Struct { type_params, .. } | TypeDef::Enum { type_params, .. }) => !type_params.is_empty(),
                        _ => false,
                    };
                    if generic {
                        *known = false;
                    }
                    self.def_rack_nodes(id, seen, out, known);
                }
            }
            Type::Result { ok, err } => {
                self.rack_nodes_in(ok, seen, out, known);
                self.rack_nodes_in(err, seen, out, known);
            }
            _ => {}
        }
    }

    fn def_rack_nodes(&self, id: TypeId, seen: &mut Vec<TypeId>, out: &mut Vec<Type>, known: &mut bool) {
        if seen.contains(&id) {
            return;
        }
        seen.push(id);
        match self.types.get(id.0 as usize) {
            Some(TypeDef::Struct { fields, .. }) => {
                for (_, t) in fields {
                    self.rack_nodes_in(t, seen, out, known);
                }
            }
            Some(TypeDef::Enum { variants, .. }) => {
                for (_, payload) in variants {
                    for t in payload {
                        self.rack_nodes_in(t, seen, out, known);
                    }
                }
            }
            _ => {}
        }
    }

    /// Is this a `Rack` itself, rather than something holding one?
    pub fn is_rack(&self, ty: &Type) -> bool {
        self.builtin_generic_name(ty).as_deref() == Some("Rack")
    }

    /// Whether a value of this type is or holds a `Local` box or a `@local`
    /// value, however deep, whatever links or racks sit beside it
    /// (conc.async/B3).
    pub fn holds_local_box(&self, ty: &Type) -> bool {
        self.task_bound_inner(ty, &mut Vec::new(), BoundMode::LocalBoxes).is_some()
    }

    /// Is a closure in a generic body task-bound in one instantiation? Its
    /// captures are the `generic_closure_captures` entry; `concrete` fills in
    /// that instantiation's type arguments, `None` where it can't.
    ///
    /// Decided from types, never from the captured values: an empty
    /// `Vec<Link<Node>>` holds no link yet, and still may not cross (#1382).
    /// Monomorphization and the interpreter both ask here.
    pub fn generic_closure_task_bound(
        &self,
        captures: &[(String, Type)],
        concrete: impl Fn(&Type) -> Option<Type>,
    ) -> bool {
        captures
            .iter()
            .any(|(_, ty)| concrete(ty).is_some_and(|ty| self.task_bound(&ty).is_some()))
    }

    /// Is `id` the stdlib's `Shared` (stdlib/sync.rk)? Asked by declaration,
    /// so a program's own `struct Shared` is never the box (#2640).
    pub fn is_shared_id(&self, id: TypeId) -> bool {
        self.stdlib_type("Shared") == Some(id)
    }

    /// The type arguments of a `Shared<T, S>`, or `None` for any other type.
    pub fn shared_args<'t>(&self, ty: &'t Type) -> Option<&'t [GenericArg]> {
        match ty {
            Type::Generic { base, args } if self.is_shared_id(*base) => Some(args),
            _ => None,
        }
    }

    /// A `Shared` box's strategy, from its type arguments. SH3: no strategy
    /// argument means `Readers`, and so does one that can't be read, which is
    /// the safe side of every rule that asks.
    pub fn shared_strategy_name(&self, args: &[GenericArg]) -> String {
        match args.get(1) {
            Some(GenericArg::Type(s)) => match s.as_ref() {
                Type::Named(id) => self.type_name(*id),
                Type::UnresolvedNamed(n) => match self.get_type_id(n) {
                    Some(id) => self.type_name(id),
                    None => n.clone(),
                },
                _ => "Readers".to_string(),
            },
            _ => "Readers".to_string(),
        }
    }

    /// The walk behind `task_bound`: the first `Local` box, `@local` type or
    /// `Link` anywhere in the type — itself, in an option or a container, in a
    /// field of a struct or enum it holds, inside a locking `Shared`. A link is
    /// a node's address (`mem.ownership/T2`), a `Local` box takes no lock
    /// (`conc.sync/SH7`) and a `@local` value reaches state no lock guards
    /// (`mem.resources/RL1`); any of them keeps the whole value on its task
    /// however deep it sits. The top of the type used to be the only place a
    /// `Local` box was looked for, so one field down crossed a spawn unseen
    /// (#1669).
    ///
    /// A `Rack`'s nodes are walked for boxes and marks only. Their links move
    /// with the nodes they point at, which is how `snapshot()` hands a graph
    /// over; a `Local` box in a node is as lockless there as anywhere (#2207).
    fn task_bound_inner(&self, ty: &Type, seen: &mut Vec<TypeId>, mode: BoundMode) -> Option<TaskBound> {
        if let Some(args) = self.shared_args(ty) {
            if matches!(mode, BoundMode::Task | BoundMode::Side | BoundMode::LocalBoxes)
                && self.shared_strategy_name(args) == "Local"
            {
                return Some(TaskBound::LocalBox);
            }
        }
        let generic = |base: &str, args: &[GenericArg], seen: &mut Vec<TypeId>| match base {
            "Link" => (!matches!(mode, BoundMode::Racks | BoundMode::Cut | BoundMode::LocalBoxes | BoundMode::Views))
                .then_some(TaskBound::Link),
            "Rack" => match mode {
                BoundMode::Side | BoundMode::Racks | BoundMode::Cut => Some(TaskBound::Rack),
                BoundMode::Store => None,
                // What was seen outside the rack was asked about its links
                // too, so the nodes get a list of their own.
                BoundMode::Task => args.iter().find_map(|a| match a {
                    GenericArg::Type(t) => self.task_bound_inner(t, &mut Vec::new(), BoundMode::LocalBoxes),
                }),
                BoundMode::LocalBoxes | BoundMode::Views | BoundMode::Frames => args.iter().find_map(|a| match a {
                    GenericArg::Type(t) => self.task_bound_inner(t, seen, mode),
                }),
            },
            // A buffer's links aren't edges, and it can't delete anything; it
            // still may not cross to another task, where its rack isn't.
            "Staged" if mode != BoundMode::Task => None,
            _ => args.iter().find_map(|a| match a {
                GenericArg::Type(t) => self.task_bound_inner(t, seen, mode),
            }),
        };
        if mode == BoundMode::Frames
            && (self.is_lang(ty, rask_types::LangItem::Sequence) || self.is_lang(ty, rask_types::LangItem::SequenceMut))
        {
            return Some(TaskBound::Rack);
        }
        match ty {
            Type::ArrayView(_) if mode == BoundMode::Views => Some(TaskBound::View),
            // A type parameter, an inference variable or a projection may be
            // anything.
            Type::UnresolvedNamed(name) if mode == BoundMode::Frames && !self.type_names.contains_key(name) => {
                Some(TaskBound::Rack)
            }
            Type::Var(_) | Type::Assoc { .. } | Type::RawPtr(_) | Type::Error if mode == BoundMode::Frames => {
                Some(TaskBound::Rack)
            }
            Type::Named(id) => self.def_task_bound(*id, seen, mode),
            Type::UnresolvedNamed(name) => {
                self.type_names.get(name).and_then(|&id| self.def_task_bound(id, seen, mode))
            }
            Type::Generic { base, args } => {
                let full = self.type_name(*base);
                generic(full.as_str(), args, seen).or_else(|| self.def_task_bound(*base, seen, mode))
            }
            Type::UnresolvedGeneric { name, args } => generic(name, args, seen).or_else(|| {
                self.type_names.get(name).and_then(|&id| self.def_task_bound(id, seen, mode))
            }),
            Type::Tuple(elems) | Type::Union(elems) => {
                elems.iter().find_map(|t| self.task_bound_inner(t, seen, mode))
            }
            Type::Array { elem, .. } | Type::Heap(elem) => self.task_bound_inner(elem, seen, mode),
            Type::Result { ok, err } => self
                .task_bound_inner(ok, seen, mode)
                .or_else(|| self.task_bound_inner(err, seen, mode)),
            Type::InterfaceObject { .. } | Type::Fn { .. } if matches!(mode, BoundMode::Cut | BoundMode::Frames) => {
                Some(TaskBound::Rack)
            }
            // A plain `any I` only ever holds what may cross (TR17); one of a
            // `@local` interface may hold anything, so it stays.
            Type::InterfaceObject { decl: Some(id), .. }
                if matches!(mode, BoundMode::Task | BoundMode::Side | BoundMode::LocalBoxes)
                    && matches!(self.types.get(id.0 as usize), Some(TypeDef::Interface { local: true, .. })) =>
            {
                Some(TaskBound::Marked(*id))
            }
            _ => None,
        }
    }

    fn def_task_bound(&self, id: TypeId, seen: &mut Vec<TypeId>, mode: BoundMode) -> Option<TaskBound> {
        if seen.contains(&id) {
            return None;
        }
        seen.push(id);
        let stays = matches!(mode, BoundMode::Task | BoundMode::Side | BoundMode::LocalBoxes);
        match self.types.get(id.0 as usize) {
            Some(TypeDef::Struct { attrs, .. } | TypeDef::Enum { attrs, .. })
                if stays && attrs.iter().any(|a| a.is("local")) =>
            {
                Some(TaskBound::Marked(id))
            }
            Some(TypeDef::Struct { fields, .. }) => {
                fields.iter().find_map(|(_, t)| self.task_bound_inner(t, seen, mode))
            }
            Some(TypeDef::Enum { variants, .. }) => variants.iter().find_map(|(_, payload)| {
                payload.iter().find_map(|t| self.task_bound_inner(t, seen, mode))
            }),
            _ => None,
        }
    }

    /// Walk what a value of `ty` holds by value. Every struct or enum met on
    /// the way goes in `named` (and, with `descend`, its fields are walked
    /// too, once); the payload of every `Shared` met goes in `payloads` and
    /// the box is not entered, since its payload is a separate allocation that
    /// other boxes may share. A `Link` is not entered either: it owns nothing.
    fn walk_by_value(
        &self,
        ty: &Type,
        descend: bool,
        seen: &mut Vec<TypeId>,
        named: &mut Vec<TypeId>,
        payloads: &mut Vec<Type>,
    ) {
        if let Some(args) = self.shared_args(ty) {
            if let Some(GenericArg::Type(p)) = args.first() {
                payloads.push((**p).clone());
            }
            return;
        }
        if let Some(inner) = ty.as_option() {
            return self.walk_by_value(inner, descend, seen, named, payloads);
        }
        let def = |id: TypeId, seen: &mut Vec<TypeId>, named: &mut Vec<TypeId>, payloads: &mut Vec<Type>| {
            named.push(id);
            if !descend || seen.contains(&id) {
                return;
            }
            seen.push(id);
            match self.get(id) {
                Some(TypeDef::Struct { fields, .. }) => {
                    for (_, t) in fields {
                        self.walk_by_value(t, descend, seen, named, payloads);
                    }
                }
                Some(TypeDef::Enum { variants, .. }) => {
                    for (_, payload) in variants {
                        for t in payload {
                            self.walk_by_value(t, descend, seen, named, payloads);
                        }
                    }
                }
                _ => {}
            }
        };
        match ty {
            Type::Named(id) => def(*id, seen, named, payloads),
            Type::UnresolvedNamed(name) => {
                if let Some(&id) = self.type_names.get(name) {
                    def(id, seen, named, payloads);
                }
            }
            Type::Generic { base, args } => {
                if self.type_name(*base) == "Link" {
                    return;
                }
                def(*base, seen, named, payloads);
                for a in args {
                    if let GenericArg::Type(t) = a {
                        self.walk_by_value(t, descend, seen, named, payloads);
                    }
                }
            }
            Type::UnresolvedGeneric { name, args } => {
                if name == "Link" {
                    return;
                }
                if let Some(&id) = self.type_names.get(name) {
                    def(id, seen, named, payloads);
                }
                for a in args {
                    if let GenericArg::Type(t) = a {
                        self.walk_by_value(t, descend, seen, named, payloads);
                    }
                }
            }
            Type::Tuple(elems) | Type::Union(elems) => {
                for t in elems {
                    self.walk_by_value(t, descend, seen, named, payloads);
                }
            }
            Type::Array { elem, .. } | Type::Heap(elem) => self.walk_by_value(elem, descend, seen, named, payloads),
            Type::Result { ok, err } => {
                self.walk_by_value(ok, descend, seen, named, payloads);
                self.walk_by_value(err, descend, seen, named, payloads);
            }
            _ => {}
        }
    }

    /// The payloads of the `Shared` boxes written directly in `ty` (not in
    /// the fields of a type it names). What a declaration site asks before
    /// queueing itself for the cycle check.
    pub fn direct_shared_payloads(&self, ty: &Type) -> Vec<Type> {
        let mut payloads = Vec::new();
        self.walk_by_value(ty, false, &mut Vec::new(), &mut Vec::new(), &mut payloads);
        payloads
    }

    /// Every struct or enum a box with this payload can hold: the payload's
    /// own type, what it holds by value, and the same through any box nested
    /// in it.
    fn shared_targets(&self, payload: &Type, seen: &mut Vec<TypeId>, out: &mut Vec<TypeId>) {
        let mut nested = Vec::new();
        self.walk_by_value(payload, true, seen, out, &mut nested);
        for p in nested {
            self.shared_targets(&p, seen, out);
        }
    }

    /// The types a value of `id` can reach through one `Shared` it holds,
    /// directly or in something it holds by value.
    fn shared_edges(&self, id: TypeId) -> Vec<TypeId> {
        let mut payloads = Vec::new();
        self.walk_by_value(&Type::Named(id), true, &mut Vec::new(), &mut Vec::new(), &mut payloads);
        let mut out = Vec::new();
        for p in &payloads {
            self.shared_targets(p, &mut Vec::new(), &mut out);
        }
        out.sort_by_key(|t| t.0);
        out.dedup();
        out
    }

    /// conc.sync/SH10: can a box with this payload, held by a value of
    /// `owner`, hold a value of `owner` again, directly or through further
    /// boxes? If so, two boxes can point at each other and neither count ever
    /// reaches zero (#1672). The answer is the chain of type names from the
    /// payload back to the owner, for the message.
    pub fn shared_cycle(&self, owner: TypeId, payload: &Type) -> Option<Vec<String>> {
        let mut starts = Vec::new();
        self.shared_targets(payload, &mut Vec::new(), &mut starts);
        let mut visited: Vec<TypeId> = Vec::new();
        for start in starts {
            let mut path = vec![start];
            if self.shared_path_to(start, owner, &mut visited, &mut path) {
                return Some(path.iter().map(|id| self.type_name(*id)).collect());
            }
        }
        None
    }

    fn shared_path_to(
        &self,
        from: TypeId,
        to: TypeId,
        visited: &mut Vec<TypeId>,
        path: &mut Vec<TypeId>,
    ) -> bool {
        if from == to {
            return true;
        }
        if visited.contains(&from) {
            return false;
        }
        visited.push(from);
        for next in self.shared_edges(from) {
            path.push(next);
            if self.shared_path_to(next, to, visited, path) {
                return true;
            }
            path.pop();
        }
        false
    }

    /// mem.resources/RC1–RC3: a `Vec`, `Map` or `Rack` holding something that
    /// must be consumed must be consumed itself, the way a `Heap` must. There
    /// are no destructors, so dropping one would drop what it holds. It's
    /// emptied by `pop`, `remove` and a rack's `take`, which hand the element
    /// back, and only the `none` answer from `pop` proves it empty (the
    /// ownership pass reads that).
    pub fn is_obligation_container(&self, ty: &Type) -> bool {
        matches!(self.builtin_generic_name(ty).as_deref(), Some("Vec" | "Map" | "Rack"))
    }

    fn container_holds_linear(&self, args: &[GenericArg]) -> bool {
        args.iter()
            .any(|a| matches!(a, GenericArg::Type(t) if self.holds_linear_value(t)))
    }

    /// Container wrappers that hold values without becoming linear themselves.
    /// A `Link` is a copyable reference.
    ///
    /// The channel ends are here because `conc.async/CH1` says so outright:
    /// they can go out of scope without an explicit close. Without them,
    /// `Channel<Conn>.buffered(1)` made the two ends resources of their own —
    /// so a channel carrying a resource, which is the shape `mem.linear/L5`
    /// blesses as a consumption (`ch.send(file)`), demanded a `close()` that
    /// neither end has (#882).
    fn is_nonlinear_wrapper(&self, ty: &Type) -> bool {
        let name = match ty {
            Type::Generic { base, .. } => self.type_name(*base),
            Type::UnresolvedGeneric { name, .. } => name.clone(),
            _ => return false,
        };
        matches!(name.as_str(), "Link" | "Channel") || self.is_channel_end(ty)
    }

    /// HA1/HA4: a Map key, or a Set value, has to be Hashable. `Some((ty,
    /// fix))` names the key that isn't, plus which way out to offer.
    ///
    /// This used to test `F32 | F64` by name, so the rule held for the one type
    /// that motivated it and nothing else — a struct with a float field got in,
    /// and so did a nominal newtype that declared no conformance (#812). The
    /// diagnostic already said "is not Hashable"; now the check is that.
    ///
    /// A key whose type isn't settled yet is left alone: an inference variable or
    /// an unresolved name (an open type parameter) says nothing either way, and
    /// reporting one would flag every generic container.
    pub(super) fn key_unhashable(&self, key: &Type) -> Option<(Type, KeyFix)> {
        self.unhashable_key(key)
    }

    fn unhashable_key(&self, key: &Type) -> Option<(Type, KeyFix)> {
        match key {
            Type::Var(_)
            | Type::Error
            | Type::UnresolvedNamed(_)
            | Type::UnresolvedGeneric { .. } => None,
            settled if crate::interfaces::implements_interface(self, settled, "Hashable") => None,
            settled => Some((settled.clone(), self.map_key_fix(settled))),
        }
    }

    /// OC1: where `ty`'s written `eq` is, and which derived method it
    /// cancelled, when `method` is declared by an interface that lost one
    /// (`hash`; `compare` and the `lt`/`le`/`gt`/`ge` Comparable reads from it).
    pub fn eq_cancelled(&self, ty: &Type, method: &str) -> Option<(Span, &'static str)> {
        let id = match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => *id,
            _ => return None,
        };
        let c = self.eq_cancels.get(&id)?;
        c.cancelled.iter().find_map(|(iface, lost)| {
            let Some(TypeDef::Interface { methods, .. }) = self.get(*iface) else { return None };
            methods.iter().any(|m| m.name == method).then_some((c.eq_at, *lost))
        })
    }

    /// OC1 through a field: the type, `ty` itself or one it holds, whose
    /// written `eq` cancelled `method`, and where that `eq` is. A struct
    /// holding a `Pt` derives `hash` from `Pt`'s, so it lost one too.
    pub fn eq_cancel_cause(&self, ty: &Type, method: &str) -> Option<(Type, Span, &'static str)> {
        let mut seen = HashSet::new();
        self.eq_cancel_cause_in(ty, method, &mut seen)
    }

    /// Only asked once `ty` is known to lack `method`, so reading a generic's
    /// type arguments as held is safe: it picks the explanation, not the
    /// verdict.
    fn eq_cancel_cause_in(&self, ty: &Type, method: &str, seen: &mut HashSet<TypeId>) -> Option<(Type, Span, &'static str)> {
        if let Some((at, lost)) = self.eq_cancelled(ty, method) {
            return Some((ty.clone(), at, lost));
        }
        let mut find = |t: &Type| self.eq_cancel_cause_in(t, method, seen);
        match ty {
            Type::Tuple(elems) | Type::Union(elems) => return elems.iter().find_map(&mut find),
            Type::Array { elem, .. } => return find(elem),
            Type::Result { ok, err } => return find(ok).or_else(|| find(err)),
            _ => {}
        }
        if let Type::Generic { args, .. } = ty {
            let held = args.iter().find_map(|a| match a {
                rask_types::GenericArg::Type(t) => find(t),
            });
            if held.is_some() {
                return held;
            }
        }
        let id = match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => *id,
            _ => return None,
        };
        if !seen.insert(id) {
            return None;
        }
        let def = self.get(id)?;
        if !matches!(def, TypeDef::Struct { .. } | TypeDef::Enum { .. }) {
            return None;
        }
        def.held_types().into_iter().find_map(|t| self.eq_cancel_cause_in(t, method, seen))
    }

    /// OC2: a missing `hash` or `compare` that the type's own `eq` cancelled
    /// says so, and where that `eq` is. Checked once over the finished error
    /// list, since a method can come up missing on many paths.
    pub fn explain_cancelled(&self, error: TypeError) -> TypeError {
        match error {
            TypeError::NoSuchMethod { ty, method, span } => match self.eq_cancel_cause(&ty, &method) {
                Some((cause, eq_at, lost)) => TypeError::EqCancelled {
                    wanted_by: {
                        let op = rask_ast::expr::BinOp::ALL
                            .into_iter()
                            .find(|op| rask_ast::expr::binary_op_method(*op) == Some(method.as_str()));
                        let wanted = match op {
                            _ if method == lost => format!("`{}` is called here", method),
                            Some(op) => format!("`{}` needs `{}`", op.symbol(), lost),
                            None => format!("`{}` needs `{}`", method, lost),
                        };
                        if cause == ty {
                            wanted
                        } else {
                            format!("{}, and `{}` holds a `{}`", wanted, self.display_type(&ty), self.display_type(&cause))
                        }
                    },
                    method: lost,
                    ty: cause,
                    eq_at,
                    owner: None,
                    span,
                },
                None => TypeError::NoSuchMethod { ty, method, span },
            },
            other => other,
        }
    }

    /// Which advice fits this key type.
    fn map_key_fix(&self, key: &Type) -> KeyFix {
        if matches!(key, Type::F32 | Type::F64) {
            return KeyFix::Float;
        }
        if matches!(key, Type::InterfaceObject { .. }) {
            return KeyFix::Boxed;
        }
        let id = match key {
            Type::Named(id) => Some(*id),
            Type::Generic { base, .. } => Some(*base),
            _ => None,
        };
        match id.and_then(|id| self.get(id)) {
            Some(TypeDef::NominalAlias { .. }) => KeyFix::NominalClause,
            _ => KeyFix::ExtendBlock,
        }
    }

    /// type.interfaces/TR2: an `any I` inside `ty` whose interface declares
    /// methods and none a box can call. Every one takes or returns `Self`, or
    /// has type parameters of its own (`any Equal`, `any Comparable`), so the
    /// box has no vtable slot: it can be moved and dropped, and nothing else.
    /// `Some(name)` names the interface. An interface with no methods at all
    /// is a marker and boxes as one.
    pub fn find_methodless_box(&self, ty: &Type) -> Option<String> {
        let parts: Vec<&Type> = match ty {
            Type::InterfaceObject { interface_name, args, .. } => {
                let checker = crate::interfaces::InterfaceChecker::new(self);
                if !checker.get_interface_methods_public(interface_name).is_empty()
                    && crate::interfaces::object_compatible_methods(self, interface_name).is_empty()
                {
                    return Some(interface_name.clone());
                }
                args.iter().collect()
            }
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args
                .iter()
                .map(|a| match a {
                    GenericArg::Type(t) => &**t,
                })
                .collect(),
            Type::Tuple(elems) | Type::Union(elems) => elems.iter().collect(),
            Type::Result { ok, err } => vec![&**ok, &**err],
            Type::Array { elem, .. } | Type::RawPtr(elem) | Type::Heap(elem) => vec![&**elem],
            Type::Fn { params, ret } => params.iter().map(|p| &p.ty).chain(std::iter::once(&**ret)).collect(),
            _ => Vec::new(),
        };
        parts.into_iter().find_map(|t| self.find_methodless_box(t))
    }

    /// mem.racks/RK14: the node type of a `Rack<T>` inside `ty` whose `T` is
    /// settled and isn't a struct.
    ///
    /// A type parameter or an open variable passes: the rule is checked where
    /// the node type is concrete.
    pub fn find_rack_of_non_struct(&self, ty: &Type) -> Option<Type> {
        let in_args = |args: &[GenericArg]| {
            args.iter().find_map(|a| match a {
                GenericArg::Type(t) => self.find_rack_of_non_struct(t),
            })
        };
        match ty {
            Type::Generic { base, args } => {
                if Some(*base) == self.stdlib_type_names.get("Rack").copied() {
                    if let Some(GenericArg::Type(node)) = args.first() {
                        if !self.can_be_rack_node(node) {
                            return Some((**node).clone());
                        }
                    }
                }
                in_args(args)
            }
            Type::UnresolvedGeneric { args, .. } => in_args(args),
            Type::Tuple(elems) | Type::Union(elems) => {
                elems.iter().find_map(|t| self.find_rack_of_non_struct(t))
            }
            Type::Array { elem, .. } | Type::RawPtr(elem) | Type::Heap(elem) => self.find_rack_of_non_struct(elem),
            Type::Result { ok, err } => {
                self.find_rack_of_non_struct(ok).or_else(|| self.find_rack_of_non_struct(err))
            }
            Type::Fn { params, ret } => params
                .iter()
                .find_map(|p| self.find_rack_of_non_struct(&p.ty))
                .or_else(|| self.find_rack_of_non_struct(ret)),
            _ => None,
        }
    }

    /// A struct, or a type not settled enough to say.
    fn can_be_rack_node(&self, node: &Type) -> bool {
        let declared = |id: &TypeId| match self.get(*id) {
            Some(TypeDef::Struct { .. }) => true,
            Some(_) => false,
            None => true,
        };
        match node {
            Type::Named(id) | Type::Generic { base: id, .. } => declared(id),
            Type::UnresolvedNamed(name) | Type::UnresolvedGeneric { name, .. } => {
                self.get_type_id(name).is_none_or(|id| declared(&id))
            }
            Type::Var(_) | Type::Error | Type::Never => true,
            _ => false,
        }
    }

    /// ER31a: variants of the error enum `target` that carry `source` as their
    /// only payload — the shape `try` can wrap into on the way out.
    ///
    /// Returns every match so the caller can tell "no wrap" from "more than one
    /// variant would fit, say which". The payload has to be the error's type,
    /// whatever kind of type that is: `G(Gen<string>)` holds a `Gen<string>`.
    pub fn error_wrap_variants(&self, source: &Type, target: &Type) -> Vec<String> {
        let variants = match target {
            Type::Named(id) => match self.get(*id) {
                Some(TypeDef::Enum { variants, .. }) => variants,
                _ => return Vec::new(),
            },
            _ => return Vec::new(),
        };
        // Wrapping a type in itself isn't a widening — plain unification covers it.
        if self.same_type(source, target) {
            return Vec::new();
        }
        variants
            .iter()
            .filter(|(_, payload)| payload.len() == 1 && self.same_type(&payload[0], source))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The same type, however the declaration order left each side spelled: a
    /// payload registered before its type is still `UnresolvedNamed`.
    fn same_type(&self, a: &Type, b: &Type) -> bool {
        let base = |t: &Type| match t {
            Type::Named(id) | Type::Generic { base: id, .. } => Some(self.type_name(*id)),
            Type::UnresolvedNamed(name) | Type::UnresolvedGeneric { name, .. } => Some(name.trim().to_string()),
            _ => None,
        };
        let args = |t: &Type| match t {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args.clone(),
            _ => Vec::new(),
        };
        if let (Type::Heap(x), Type::Heap(y)) = (a, b) {
            return self.same_type(x, y);
        }
        match (base(a), base(b)) {
            (Some(x), Some(y)) => {
                let (xs, ys) = (args(a), args(b));
                x == y
                    && xs.len() == ys.len()
                    && xs.iter().zip(&ys).all(|(GenericArg::Type(p), GenericArg::Type(q))| self.same_type(p, q))
            }
            (None, None) => a == b,
            _ => false,
        }
    }

    /// Check if a TypeId refers to a `@binary` struct.
    pub fn is_binary_type_by_id(&self, id: TypeId) -> bool {
        if let Some(TypeDef::Struct { is_binary, .. }) = self.types.get(id.0 as usize) {
            return *is_binary;
        }
        false
    }

    /// Get TypeId for the builtin Option<T> enum.
    pub fn get_option_type_id(&self) -> Option<TypeId> {
        self.option_type_id
    }

    /// Get TypeId for the builtin Result<T, E> enum.
    /// The declaration a lang item names. `None` only when the program never
    /// pulled in the stdlib module that declares it.
    pub fn lang(&self, item: rask_types::LangItem) -> Option<TypeId> {
        self.lang.get(&item).copied()
    }

    /// Is `ty` the lang item `item` (or an instance of it)?
    pub fn is_lang(&self, ty: &Type, item: rask_types::LangItem) -> bool {
        matches!(ty, Type::Named(id) | Type::Generic { base: id, .. } if self.lang(item) == Some(*id))
    }

    /// The lang item `ty` is, or is an instance of. A program's own
    /// `struct Link<T>` answers `None`: it shares the name, not the
    /// declaration.
    pub fn lang_of(&self, ty: &Type) -> Option<rask_types::LangItem> {
        let (Type::Named(id) | Type::Generic { base: id, .. }) = ty else { return None };
        self.get(*id)?.lang_item().filter(|&item| self.lang(item) == Some(*id))
    }

    /// The type arguments of an instance of the lang item `item`:
    /// `[T]` for a `Vec<T>`, `[K, V]` for a `Map<K, V>`.
    pub fn lang_args<'t>(&self, ty: &'t Type, item: rask_types::LangItem) -> Option<&'t [rask_types::GenericArg]> {
        match ty {
            Type::Generic { base, args } if self.lang(item) == Some(*base) => Some(args),
            _ => None,
        }
    }

    /// Is `ty` a `Sender<T>` or a `Receiver<T>`?
    pub fn is_channel_end(&self, ty: &Type) -> bool {
        self.is_lang(ty, rask_types::LangItem::Sender) || self.is_lang(ty, rask_types::LangItem::Receiver)
    }

    /// Did the stdlib declare this type?
    pub fn declared_by_stdlib(&self, id: TypeId) -> bool {
        self.stdlib_decls.contains(&id)
    }

    /// Does the declaration say the runtime owns its storage and the value is
    /// a pointer to it (`@handle`)?
    pub fn is_handle(&self, id: TypeId) -> bool {
        self.get(id).is_some_and(|def| def.runtime_handle().is_some())
    }

    pub fn get_result_type_id(&self) -> Option<TypeId> {
        self.result_type_id
    }

    /// Iterate over all type definitions.
    pub fn iter(&self) -> impl Iterator<Item = &TypeDef> {
        self.types.iter()
    }

    /// Get the display name for a TypeId.
    ///
    /// Generic type defs store their declaration signature as the name
    /// (`Handle<T>`, `Pool<T>`, `Foo<K, V>`). The display/base name is just the
    /// head — strip the parameter list so `Type::Generic { base, args }` renders
    /// as `Handle<Player>`, not `Handle<T><Player>`.
    /// Every registered type's `TypeId` paired with its declared name.
    ///
    /// MIR, codegen and the comptime evaluator each need this map and each had
    /// its own copy of the match that builds it; a new `TypeDef` variant made
    /// that four edits for one fact.
    pub fn type_name_map(&self) -> HashMap<TypeId, String> {
        (0..self.types.len() as u32).map(|i| (TypeId(i), self.type_name(TypeId(i)))).collect()
    }

    /// OR12: note that a conformance method has no body — the compiler answers
    /// this pair itself.
    pub fn record_builtin_method(&mut self, type_id: TypeId, filed: &str) {
        self.builtin_methods.insert((type_id, filed.to_string()));
    }

    /// OR12: is this conformance method the compiler's rather than a body?
    pub fn is_builtin_method(&self, type_id: TypeId, filed: &str) -> bool {
        self.builtin_methods.contains(&(type_id, filed.to_string()))
    }

    /// Does the declaration behind `id` declare a method by this name?
    pub fn declares_method(&self, id: TypeId, method: &str) -> bool {
        let methods: &[MethodSig] = match self.get(id) {
            Some(TypeDef::Struct { methods, .. })
            | Some(TypeDef::Enum { methods, .. })
            | Some(TypeDef::NominalAlias { methods, .. })
            | Some(TypeDef::Primitive { methods, .. }) => methods,
            _ => return false,
        };
        methods.iter().any(|m| m.name == method)
    }

    /// OR6: the registered stand-in for a primitive, by its source spelling.
    pub fn primitive_id(&self, name: &str) -> Option<TypeId> {
        self.primitive_ids.get(name).copied()
    }

    /// type.simd/R1: the `Lanes` stand-in, for an `extend` block whose
    /// header names it. Only the stdlib's blocks get it: a program can't add
    /// methods to a compiler-provided type.
    pub fn lanes_block_id(&self, name: &str) -> Option<TypeId> {
        (self.stdlib_mode && name == LANES).then_some(self.lanes_id).flatten()
    }

    /// The parameters a type is declared with: its own, or `T` and `N` for
    /// the `Lanes` stand-in, which has no declaration to carry them. An
    /// `extend Lanes<bool, N>` header is read against these, so it binds `N`
    /// and pins the lane type (type.simd/K2).
    pub fn declared_type_params(&self, id: TypeId) -> Vec<String> {
        if Some(id) == self.lanes_id {
            return vec!["T".to_string(), "N".to_string()];
        }
        self.get(id).map(|d| d.type_params().to_vec()).unwrap_or_default()
    }

    /// The methods the stdlib declares for every `Lanes<T, N>`.
    pub fn lanes_methods(&self) -> &[MethodSig] {
        match self.lanes_id.and_then(|id| self.get(id)) {
            Some(TypeDef::Primitive { methods, .. }) => methods,
            _ => &[],
        }
    }

    /// The `TypeId` a conformance written against this type is filed under.
    ///
    /// A struct or enum answers with its own; a primitive with its stand-in.
    /// Anything else — a tuple, an array, a closure — has no conformance
    /// surface to write on.
    pub fn conformance_target(&self, ty: &Type) -> Option<TypeId> {
        match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => Some(*id),
            Type::UnresolvedNamed(name) => self
                .get_type_id(name)
                .or_else(|| self.primitive_id(name)),
            Type::UnresolvedGeneric { name, .. } => self.get_type_id(name),
            _ => primitive_spelling(ty).and_then(|n| self.primitive_id(n)),
        }
    }

    /// The name a type goes by in symbols and in the name-keyed tables after
    /// the checker: unique across the build. The written name, or the
    /// written name plus the id for a type that shares its name
    /// (`own_symbols`). For what the source wrote, `written_type_name`.
    pub fn type_name(&self, id: TypeId) -> String {
        let written = self.written_type_name(id);
        if self.own_symbols.contains(&id) {
            return Self::symbol_of(&written, id);
        }
        written
    }

    /// The name a type's declaration wrote, for a message or a printed value.
    pub fn written_type_name(&self, id: TypeId) -> String {
        let name = match self.get(id) {
            Some(TypeDef::Struct { name, .. }) => name,
            Some(TypeDef::Enum { name, .. }) => name,
            Some(TypeDef::Interface { name, .. }) => name,
            Some(TypeDef::Union { name, .. }) => name,
            Some(TypeDef::NominalAlias { name, .. }) => name,
            Some(TypeDef::Primitive { name, .. }) => name,
            None => return format!("<type#{}>", id.0),
        };
        name.to_string()
    }

    /// Get the underlying type for a nominal alias.
    pub fn get_nominal_underlying(&self, id: TypeId) -> Option<&Type> {
        match self.get(id) {
            Some(TypeDef::NominalAlias { underlying, .. }) => Some(underlying),
            _ => None,
        }
    }

    /// What a newtype wraps, at the arguments `ty` gives it: `Ids` is
    /// `Vec<i64>`, `Wrap<string>` is what `Wrap<T>` wraps with `T` as
    /// `string`. One layer only. `None` when `ty` isn't a newtype.
    pub fn newtype_wraps(&self, ty: &Type) -> Option<Type> {
        let (id, args) = match ty {
            Type::Named(id) => (*id, &[][..]),
            Type::Generic { base, args } => (*base, &args[..]),
            _ => return None,
        };
        let Some(TypeDef::NominalAlias { type_params, underlying, .. }) = self.get(id) else {
            return None;
        };
        let subst = Self::generic_field_subst(type_params, args);
        Some(Self::substitute_generic_field(underlying, &subst))
    }

    /// Get the name of a nominal alias, if this type ID is one.
    /// A nominal type's name as written, for a message.
    pub fn get_nominal_name(&self, id: TypeId) -> Option<String> {
        match self.get(id) {
            Some(TypeDef::NominalAlias { name, .. }) => Some(name.clone()),
            _ => None,
        }
    }

    /// A checked type written back out as source that the checker reads
    /// again: each declared type and interface by its id, so the copy means
    /// the same declaration the original did (`TypeExpr::Declared`).
    pub fn written(&self, ty: &Type) -> TypeExpr {
        ty.to_type_expr(&|id| self.type_name(id))
    }

    pub fn resolve_type_names(&self, ty: &Type) -> Type {
        self.named(ty, Spelling::Symbol)
    }

    /// `resolve_type_names` with each type named for a message: as declared
    /// (`written_name`), and a dependency's with the path the program reaches
    /// it by (`libpkg.Cat`), so it isn't taken for the program's own. Never
    /// for a name anything looks up.
    pub fn display_type_names(&self, ty: &Type) -> Type {
        self.named(ty, Spelling::Shown)
    }

    /// Each type by the name its declaration gave it: what reflection and a
    /// printed value say (`Cat`, whichever package declared it).
    pub fn declared_type_names(&self, ty: &Type) -> Type {
        self.named(ty, Spelling::Declared)
    }

    pub(crate) fn shown_name(&self, id: TypeId) -> String {
        self.name_of(id, Spelling::Shown)
    }

    fn name_of(&self, id: TypeId, spelling: Spelling) -> String {
        let name = self.type_name(id);
        let declared = match spelling {
            Spelling::Symbol => return name,
            Spelling::Declared | Spelling::Shown => self.written_type_name(id),
        };
        match self.type_package(id).and_then(|p| self.dependency_paths.get(&p)) {
            Some(path) if spelling == Spelling::Shown => format!("{path}.{declared}"),
            _ => declared.to_string(),
        }
    }

    fn named(&self, ty: &Type, spelling: Spelling) -> Type {
        match ty {
            Type::Named(id) => Type::UnresolvedNamed(self.name_of(*id, spelling)),
            Type::Result { ok, err } if **err == Type::None => {
                Type::option(self.named(ok, spelling))
            }
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(self.named(ok, spelling)),
                err: Box::new(self.named(err, spelling)),
            },
            Type::Generic { base, args } => {
                // Canonicalize Result<T, E> and Option<T> to their first-class variants
                if Some(*base) == self.result_type_id && args.len() == 2 {
                    if let (GenericArg::Type(ok), GenericArg::Type(err)) = (&args[0], &args[1]) {
                        return Type::Result {
                            ok: Box::new(self.named(ok, spelling)),
                            err: Box::new(self.named(err, spelling)),
                        };
                    }
                }
                if Some(*base) == self.option_type_id && args.len() == 1 {
                    if let GenericArg::Type(inner) = &args[0] {
                        return Type::option(self.named(inner, spelling));
                    }
                }
                Type::UnresolvedGeneric {
                    name: self.name_of(*base, spelling),
                    args: args.iter().map(|a| self.named_arg(a, spelling)).collect(),
                }
            }
            Type::Fn { params, ret } => Type::Fn {
                params: params.iter().map(|p| p.map(|p| self.named(p, spelling))).collect(),
                ret: Box::new(self.named(ret, spelling)),
            },
            Type::Tuple(elems) => Type::Tuple(elems.iter().map(|e| self.named(e, spelling)).collect()),
            Type::Array { elem, len } => Type::Array {
                elem: Box::new(self.named(elem, spelling)),
                len: len.map(|t| self.named(t, spelling)),
            },
            Type::UnresolvedGeneric { name, args } => Type::UnresolvedGeneric {
                name: name.clone(),
                args: args.iter().map(|a| self.named_arg(a, spelling)).collect(),
            },
            Type::Union(types) => Type::Union(types.iter().map(|t| self.named(t, spelling)).collect()),
            // A message naming `Cell1<i32>.Out` printed `<type#134><i32>.Out`.
            Type::Assoc { base, name } => Type::Assoc {
                base: Box::new(self.named(base, spelling)),
                name: name.clone(),
            },
            Type::RawPtr(inner) => Type::RawPtr(Box::new(self.named(inner, spelling))),
            Type::Heap(inner) => Type::Heap(Box::new(self.named(inner, spelling))),
            Type::ArrayView(inner) => Type::ArrayView(Box::new(self.named(inner, spelling))),
            Type::InterfaceObject { interface_name, decl, args } => Type::InterfaceObject {
                // A message names the interface as declared, never by the
                // `Name#id` symbol a same-named one from another package gets.
                interface_name: match decl {
                    Some(id) if spelling != Spelling::Symbol => self.name_of(*id, spelling),
                    _ => interface_name.clone(),
                },
                decl: *decl,
                args: args.iter().map(|a| self.named(a, spelling)).collect(),
            },
            Type::SimdVector { elem, lanes } => Type::SimdVector {
                elem: Box::new(self.named(elem, spelling)),
                lanes: lanes.map(|t| self.named(t, spelling)),
            },
            other => other.clone(),
        }
    }

    fn named_arg(&self, arg: &GenericArg, spelling: Spelling) -> GenericArg {
        match arg {
            GenericArg::Type(ty) => GenericArg::Type(Box::new(self.named(ty, spelling))),
        }
    }

    /// A mismatch whose found type is a struct with a way to become the
    /// expected one: the type's own public methods that take nothing and
    /// return exactly that. `found StringSlice, expected string` offers
    /// `.to_string()`, because `StringSlice` declares it (type.temporary,
    /// type.reads-as). Read off the declarations, so a program's types get the
    /// same help.
    pub fn with_conversions(&self, mut error: TypeError) -> TypeError {
        if let TypeError::Mismatch { expected, found, convert, .. } = &mut error {
            let resolved = |t: &Type| match t {
                Type::UnresolvedNamed(n) => self.get_type_id(n).map(Type::Named).unwrap_or_else(|| t.clone()),
                _ => t.clone(),
            };
            // A generic struct's methods are declared over its parameters, so
            // the found type's arguments go into the return type before it is
            // compared: `Box2<i64>.first() -> T` converts to an `i64` (#2149).
            let (id, args) = match resolved(found) {
                Type::Named(id) => (Some(id), Vec::new()),
                Type::Generic { base, args } => (Some(base), args),
                _ => (None, Vec::new()),
            };
            if let Some(TypeDef::Struct { methods, doc, type_params, .. }) = id.and_then(|id| self.get(id)) {
                let subst: HashMap<String, Type> = type_params
                    .iter()
                    .zip(&args)
                    .filter_map(|(p, a)| match a {
                        GenericArg::Type(t) => Some((p.clone(), (**t).clone())),
                        _ => None,
                    })
                    .collect();
                let want = resolved(expected);
                convert.methods = methods
                    .iter()
                    .filter(|m| {
                        m.is_public
                            && m.origin == rask_types::MethodOrigin::Declared
                            && m.params.is_empty()
                            && matches!(m.self_param, SelfParam::Value)
                            && resolved(&crate::interfaces::substitute_type(&m.ret, &subst)) == want
                    })
                    .map(|m| (m.name.clone(), rask_types::doc_summary(m.doc.as_deref())))
                    .collect();
                if !convert.methods.is_empty() {
                    convert.what = rask_types::doc_summary(doc.as_deref());
                }
            }
        }
        error
    }

    /// Fill in the names of every type an error carries.
    ///
    /// The walk is `TypeError::map_types`, which is exhaustive. This used to be a
    /// hand-written match ending in `other => other`: it covered 17 of the 33
    /// variants that carry a type, and every variant added after it was written
    /// silently fell through with its names unresolved. That's why the error side
    /// of a `T or E` printed as an internal id in `WrapperMethodCut`,
    /// `TryOnFlatShape` and others while `Mismatch` got it right in the same run
    /// (#646).
    pub fn resolve_error_types(&self, mut error: TypeError) -> TypeError {
        error.map_types(&|ty| self.display_type_names(ty));
        error
    }
}

/// One type parameter in scope.
#[derive(Debug, Clone)]
pub struct ScopedTypeParam {
    name: String,
    /// Written in a `<…>` list or an owner's header, rather than implied by
    /// a single letter in a function's signature (PC1).
    declared: bool,
    /// The type the name stands for here, when it isn't generic: a method
    /// checked per call reads its owner's `T` as the receiver's type
    /// argument, settled or not (type.gradual/GC22).
    bound: Option<Type>,
}

/// Where the scope stood before a push; `pop_type_params` returns to it.
#[must_use]
#[derive(Debug, Clone, Copy)]
pub struct TypeParamMark(usize);

impl TypeTable {
    /// Bring parameters a declaration writes out into scope, on top of the
    /// ones already there.
    pub fn push_type_params(&mut self, names: impl IntoIterator<Item = String>) -> TypeParamMark {
        self.push_scoped(names, true)
    }

    /// Bring the single letters a function's signature uses without
    /// declaring into scope (PC1).
    pub fn push_implied_type_params(
        &mut self,
        names: impl IntoIterator<Item = String>,
    ) -> TypeParamMark {
        self.push_scoped(names, false)
    }

    fn push_scoped(&mut self, names: impl IntoIterator<Item = String>, declared: bool) -> TypeParamMark {
        let mark = TypeParamMark(self.type_param_scope.len());
        self.type_param_scope
            .extend(names.into_iter().map(|name| ScopedTypeParam { name, declared, bound: None }));
        mark
    }

    /// Read each name as the type it is paired with, not as a parameter.
    pub fn bind_type_params(&mut self, bound: impl IntoIterator<Item = (String, Type)>) -> TypeParamMark {
        let mark = TypeParamMark(self.type_param_scope.len());
        self.type_param_scope.extend(
            bound
                .into_iter()
                .map(|(name, ty)| ScopedTypeParam { name, declared: true, bound: Some(ty) }),
        );
        mark
    }

    /// The type a name was bound to by `bind_type_params`, innermost first.
    pub fn bound_type_param(&self, name: &str) -> Option<&Type> {
        self.type_param_scope.iter().rev().find(|p| p.name == name).and_then(|p| p.bound.as_ref())
    }

    /// The type parameters in scope now, for a check that runs after the
    /// scope has closed.
    pub fn type_params_in_scope(&self) -> Vec<String> {
        self.type_param_scope.iter().filter(|p| p.bound.is_none()).map(|p| p.name.clone()).collect()
    }

    /// Drop everything pushed since `mark`.
    pub fn pop_type_params(&mut self, mark: TypeParamMark) {
        self.type_param_scope.truncate(mark.0);
    }

    /// Empty the scope, for reading a declaration somewhere it doesn't
    /// enclose: a callee's signature parsed at a call site sees the callee's
    /// parameters, not the caller's. Hand the result to `restore_type_params`.
    pub fn isolate_type_params(&mut self) -> Vec<ScopedTypeParam> {
        std::mem::take(&mut self.type_param_scope)
    }

    /// Put back the scope `isolate_type_params` took.
    pub fn restore_type_params(&mut self, saved: Vec<ScopedTypeParam>) {
        self.type_param_scope = saved;
    }

    /// Is this name a type parameter of whatever is being checked?
    pub fn is_type_param_in_scope(&self, name: &str) -> bool {
        self.type_param_scope.iter().any(|p| p.bound.is_none() && p.name == name)
    }

    /// Does an enclosing scope already give this name a meaning: a
    /// parameter, or one bound to a type (`bind_type_params`)?
    pub fn names_type_param(&self, name: &str) -> bool {
        self.type_param_scope.iter().any(|p| p.name == name)
    }

    /// Is this name a parameter something encloses by writing it out: the
    /// owner's, or one in the function's `<…>` list? Implied letters don't
    /// count.
    pub fn is_declared_type_param(&self, name: &str) -> bool {
        self.type_param_scope.iter().any(|p| p.bound.is_none() && p.declared && p.name == name)
    }

    /// The names `is_type_param_in_scope` answers yes to, outermost first,
    /// each once.
    pub fn type_param_scope(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for p in &self.type_param_scope {
            if !out.contains(&p.name) {
                out.push(p.name.clone());
            }
        }
        out
    }

    /// Record the integer value of the const `decl`, named `name` in
    /// `package`.
    pub fn register_const_int(&mut self, package: Option<PackageId>, file: u16, decl: NodeId, name: String, value: i128) {
        if package.is_none() && self.stdlib_private_in(file, &name) {
            self.stdlib_file_const_ints.insert((file, name), value);
        } else {
            self.const_ints.insert((package, name), value);
        }
        self.const_ints_by_decl.insert(decl, value);
    }

    /// The integer value of the const `decl`, negative ones included.
    pub fn const_int_of(&self, decl: NodeId) -> Option<i128> {
        self.const_ints_by_decl.get(&decl).copied()
    }

    /// The value of a const usable as an array length, by its name as the
    /// code being checked reads it: its own package's, else the stdlib's.
    pub fn const_length(&self, name: &str) -> Option<usize> {
        let package = if self.stdlib_mode { None } else { self.package };
        let own_file = self.stdlib_mode.then_some(self.stdlib_file).flatten();
        own_file
            .and_then(|f| self.stdlib_file_const_ints.get(&(f, name.to_string())))
            .or_else(|| self.const_ints.get(&(package, name.to_string())))
            .or_else(|| self.const_ints.get(&(None, name.to_string())))
            .and_then(|&n| usize::try_from(n).ok())
    }
}

/// OR6: the primitives a conformance may be written against.
///
/// `string` is here for the operator interfaces it can carry from a package
/// (`Path`'s `/` is one), not for `+` — `type.strings` keeps concatenation a
/// method (E0397). `void`, `none` and the C aliases have no operators to
/// answer for.
/// The source name of a vector type, `Lanes<T, N>` (type.simd/T1).
pub const LANES: &str = "Lanes";

pub const PRIMITIVE_CONFORMANCE_TARGETS: &[&str] = &[
    "i8", "i16", "i32", "i64", "i128",
    "u8", "u16", "u32", "u64", "u128",
    "f32", "f64", "bool", "char", "string", "bytes",
];

/// The source spelling of a primitive type, or `None` for everything else.
pub fn primitive_spelling(ty: &Type) -> Option<&'static str> {
    Some(match ty {
        Type::I8 => "i8",
        Type::I16 => "i16",
        Type::I32 => "i32",
        Type::I64 => "i64",
        Type::I128 => "i128",
        Type::U8 => "u8",
        Type::U16 => "u16",
        Type::U32 => "u32",
        Type::U64 => "u64",
        Type::U128 => "u128",
        Type::Isize => "isize",
        Type::Usize => "usize",
        Type::F32 => "f32",
        Type::F64 => "f64",
        Type::Bool => "bool",
        Type::Char => "char",
        Type::String => "string",
        Type::Bytes => "bytes",
        _ => return None,
    })
}

/// How `TypeTable::named` spells a declared type.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spelling {
    /// The symbol it is filed under (`Cat#12`), which looks up again.
    Symbol,
    /// The name its declaration gave it (`Cat`).
    Declared,
    /// `Declared`, with a dependency's path in front (`libpkg.Cat`).
    Shown,
}

/// Whether a receiver fits an `extend` block's header (`TypeTable::header_fit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Yes,
    No,
    /// Fits if the inference variables it met settle the right way.
    Open,
}

#[derive(Default)]
struct FitState {
    binds: HashMap<String, Type>,
    open: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two stdlib files each declare a private `Port` alias and a private
    /// `BUF` const. Each file's code reads its own; program code reads
    /// neither (#2944).
    #[test]
    fn stdlib_files_keep_private_aliases_and_const_lengths_apart() {
        let hex = rask_stdlib::stubs::STDLIB_FILE_ID_BASE;
        let b64 = hex + 1;
        let mut t = TypeTable::new(rask_ast::Target::LP64);
        let private: HashMap<u16, HashSet<String>> = [
            (hex, ["Port", "BUF"].map(String::from).into()),
            (b64, ["Port", "BUF"].map(String::from).into()),
        ]
        .into();
        t.set_stdlib_visibility(private, HashSet::new());
        t.stdlib_mode = true;
        for (file, target, buf) in [(hex, "i64", 8), (b64, "string", 3)] {
            t.stdlib_file = Some(file);
            t.register_alias("Port".into(), Vec::new(), TypeExpr::named(target), rask_resolve::SymbolId(file as u32));
            t.register_const_int(None, file, NodeId(file as u32), "BUF".into(), buf);
        }
        for (file, target, buf) in [(hex, "i64", 8), (b64, "string", 3)] {
            t.stdlib_file = Some(file);
            assert_eq!(t.alias_target_name("Port").as_deref(), Some(target));
            assert_eq!(t.const_length("BUF"), Some(buf));
            let at = Span { start: 1, end: 2, file_id: file };
            assert_eq!(t.alias_target_name_at("Port", at).as_deref(), Some(target));
        }
        t.stdlib_mode = false;
        t.stdlib_file = None;
        assert!(t.alias_target_name("Port").is_none());
        assert!(t.const_length("BUF").is_none());
        assert!(t.alias_target_name_at("Port", Span { start: 1, end: 2, file_id: 0 }).is_none());
    }
}
