// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Type checker error types.

use rask_ast::Span;

use rask_types::{Type, TypeVarId};

/// Which way out of an unhashable Map key or Set value to offer. The type
/// decides: a float can never be a key, while a struct or a newtype just
/// hasn't said it hashes yet — and those two say it in different syntax. An
/// `any I` box can't say it at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFix {
    /// HA4: `f32`/`f64` are excluded outright. Key on the bits instead.
    Float,
    /// A nominal newtype — the interfaces it inherits are the ones its `implements`
    /// clause names.
    NominalClause,
    /// Anything else — an `T implements Hashable` block declares it.
    ExtendBlock,
    /// An `any I` box: its `eq` takes a `Self` the box has erased
    /// (type.interfaces/TR2), and nothing can implement an interface for it
    /// (XC1). Key on something concrete instead.
    Boxed,
}

/// What is wrong with a custom `decode` or `encode` (std.encoding/E12b).
#[derive(Debug, Clone)]
pub enum WireHookProblem {
    /// A `decode` written with `self`: a decode builds a value, it has none yet.
    TakesSelf,
    /// An `encode` written without it: it writes out the value it is called on.
    NeedsSelf,
    /// Zero or several parameters. `decode` takes the wire value alone,
    /// `encode` takes nothing but `self`.
    ParamCount(usize),
    /// The wire parameter or the receiver is `mutate` or `take`. `wire` is
    /// the parameter's type, for `decode`.
    NotPlain { wire: Option<String> },
    /// `decode` doesn't return `Self or E`, or `encode` returns a `T or E` or
    /// nothing.
    Returns { found: String },
    /// The wire type can't be decoded (or encoded), so nothing can read (or
    /// write) it.
    WireNotCodable { wire: String },
    /// On a generic type, which isn't supported.
    GenericType,
    /// Its wire type is itself, or goes through a chain that comes back.
    ChainsBack,
}


/// What an always-matching guard's value is, for the fix it gets.
/// How a value reaches a primitive type it was "called" into, `i32(x)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreeConversion {
    /// Every value fits and no cast is needed: `i32` where an `i64` is wanted.
    Implicit,
    /// Every value fits, said with `as`: `f32` → `f64`, `i32` → `f64`.
    As,
    /// Some values don't fit, so a method names what happens to them.
    NeedsPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TwoBranch {
    Optional,
    Result,
    Neither,
}

/// What a struct's declaration says about turning one of its values into
/// another type: `StringSlice` into a `string`, by `.to_string()`. All of it
/// is read off the declaration, doc comments included, so an error can say
/// what the type is and what each way costs without naming any type itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Conversions {
    /// The opening of the type's doc comment: what a value of it is.
    pub what: Option<String>,
    /// Each method that converts, with the opening of its doc comment.
    pub methods: Vec<(String, Option<String>)>,
}

impl Conversions {
    pub fn is_empty(&self) -> bool {
        self.methods.is_empty()
    }
}

/// Why an `expect_text` call can't be what the test runner rewrites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectTextMisuse {
    /// The expected text isn't a plain string literal (T24).
    NotLiteral,
    /// Named without being called (T24).
    AsValue,
    /// Outside a runtime `test` block: a function, a benchmark, a
    /// `comptime test` (T25).
    OutsideTest,
    /// In a loop, where it would run more than once (T25).
    InLoop,
    /// In a closure or a task, which may run any number of times (T25).
    InClosure,
}

impl ExpectTextMisuse {
    pub fn message(self) -> &'static str {
        match self {
            Self::NotLiteral => "`expect_text`'s expected text has to be a string literal",
            Self::AsValue => "`expect_text` can only be called, not used as a value",
            Self::OutsideTest => "`expect_text` only works directly in a `test` block",
            Self::InLoop => "`expect_text` can't run in a loop",
            Self::InClosure => "`expect_text` can't run in a closure or a task",
        }
    }
}

/// A type error.
#[derive(Debug, thiserror::Error)]
pub enum TypeError {
    #[error("type mismatch: expected {expected}, found {found}")]
    Mismatch {
        expected: Type,
        found: Type,
        span: Span,
        /// The found type's own ways to become the expected one
        /// (`TypeTable::with_conversions`). Empty when it has none.
        convert: Conversions,
    },
    /// Two function types that agree on every parameter's type but not on
    /// how one of them is passed (type.functions/FT1).
    #[error("function types pass parameter {} differently: expected {expected}, found {found}", index + 1)]
    FnParamModeMismatch {
        expected: Type,
        found: Type,
        /// Zero-based position of the first parameter whose modes differ.
        index: usize,
        span: Span,
    },
    /// Inference finished and this value's type is still open. Either nothing
    /// in scope pinned it down (the program needs an annotation) or inference
    /// has a gap (our bug) — the message says both, because the compiler can't
    /// tell which from here.
    ///
    /// `name` is the binding, the place an annotation goes. A value nothing
    /// names (`Vec.new().len()`) has none, and is reported at the smallest
    /// expression holding the open part (#2569); `ty` shows how much is known.
    #[error("couldn't work out the type of {}", name.as_ref().map_or("this value".to_string(), |n| format!("`{n}`")))]
    UnresolvedType {
        name: Option<String>,
        /// The type as far as it's known, `_` for the open part.
        ty: String,
        /// A concrete type worth suggesting, when the shape is known enough to
        /// guess at one — `Vec<…>` for a `Vec` whose element is open.
        hint: Option<String>,
        span: Span,
    },
    /// Inference finished with a value's type argument still open, and
    /// which body runs depends on it: the method (or the interface's
    /// methods) comes from blocks written for particular instances
    /// (`extend Opt<string>`). A named binding gets `UnresolvedType` instead,
    /// at the binding; for a value nothing names this one wins, because it
    /// says why the type matters there (#2568).
    #[error("couldn't work out which `{ty}` this is")]
    UnsettledInstance {
        /// The type's name, without the open argument.
        ty: String,
        /// What needs the body, as the start of a sentence: "`greet` has a
        /// body", or "`any Shout`'s methods have a body" for a box.
        used_as: String,
        /// The headers of the blocks that could supply it.
        headers: Vec<String>,
        /// A header with every argument written out, to show as the fix.
        example: Option<String>,
        span: Span,
    },
    #[error("arity mismatch: expected {expected} arguments, found {found}")]
    ArityMismatch {
        expected: usize,
        found: usize,
        span: Span,
    },
    /// A call's labels don't place its arguments on the callee's parameters
    /// (SYNTAX.md, named arguments).
    #[error("named arguments don't fit `{callee}`")]
    ArgPlacement {
        callee: String,
        problem: ArgProblem,
        /// The callee's parameter names in order; `None` when it has none.
        params: Option<Vec<String>>,
        span: Span,
    },
    /// `pair(x, bump(mutate x))`: a later argument changes what an earlier one
    /// already lent to the call.
    #[error("`{place}` is lent to `{callee}` and changed by a later argument")]
    ArgumentChangedLater {
        callee: String,
        place: String,
        span: Span,
    },
    /// `Pair(0, y)` on a struct: a struct's pattern names its fields.
    #[error("`{name}(…)` matches its fields by name")]
    StructPatternByPosition {
        name: String,
        fields: Vec<String>,
        span: Span,
    },
    /// `Circle(r)` on a `Circle or Fail`: the branch has to be tested first.
    #[error("`{name}(…)` takes a `{name}` apart, and this value is a `{scrutinee}`")]
    StructPatternOnBranch {
        name: String,
        scrutinee: Type,
        fields: Vec<String>,
        span: Span,
    },
    #[error("type {ty} is not callable")]
    NotCallable { ty: Type, span: Span },
    #[error("no such field '{field}' on type {ty}")]
    NoSuchField { ty: Type, field: String, span: Span },
    /// An operator whose two sides can't be compared or combined.
    ///
    /// Mixed signedness is allowed on purpose (ORD4); `char` against an integer
    /// is the case this exists for, because native compares a `char` as its
    /// underlying scalar and quietly answers by code point.
    #[error("cannot apply `{op}` to {left} and {right}")]
    IncomparableOperands {
        left: Type,
        right: Type,
        /// The operator as written (`*`, `==`), not the desugared method name.
        /// `operator_spelling` in the resolver is the one table for this; the
        /// diagnostic had started keeping a second, shorter copy.
        op: String,
        span: Span,
    },
    #[error("no such method '{method}' on type {ty}")]
    NoSuchMethod {
        ty: Type,
        method: String,
        span: Span,
    },
    /// A stdlib method declared `@unimplemented` — the signature exists so the
    /// API can be referenced, but nothing implements it on either backend.
    #[error("`{ty}.{method}` is declared but not implemented yet")]
    UnimplementedStdlibMethod {
        ty: String,
        method: String,
        span: Span,
    },
    /// `module.f(…)` where the module has no function `f`. Reached through a
    /// module with no namespace struct, the call used to be a method lookup on
    /// the module's placeholder type, which is dropped unreported (#1404).
    #[error("`{module}` has no function `{function}`")]
    NoSuchModuleFunction {
        module: String,
        function: String,
        /// A type in the module that declares `function`, and whether it
        /// takes `self` — `async.join_all` is `Handles.join_all`.
        owner: Option<(String, bool)>,
        /// What the module does have, for a near-name suggestion.
        available: Vec<String>,
        span: Span,
    },
    /// `module.name` naming nothing the module has: not a type it exports and
    /// not a function. It used to type-check as an open variable, and lowering
    /// then failed with "unresolved variable `module`".
    #[error("`{module}` has no member `{member}`")]
    NoSuchModuleMember {
        module: String,
        member: String,
        /// The module's types and functions, for a near-name suggestion.
        available: Vec<String>,
        span: Span,
    },
    /// `module.f(…)` where the module declares `f` without `public`. The
    /// stdlib is its own package, so that member is the module's (#1410).
    #[error("`{module}.{function}` is not public")]
    PrivateModuleFunction {
        module: String,
        function: String,
        /// The module's public functions.
        public: Vec<String>,
        span: Span,
    },
    /// std.fmt/D4: `{}` (and a bare `to_string()`) needs `Displayable`, and
    /// structs opt in (D3). Optionals and results never render on their own.
    #[error("`{ty}` does not implement `Displayable`")]
    NotDisplayable {
        ty: String,
        /// A collection, a tuple or `bytes`: no single rendering, and
        /// `{:debug}` already gives one.
        debug_only: bool,
        /// A `T?` or `T or E`, which may have no value to show.
        is_wrapper: bool,
        /// `Some` when it came from an interpolation, so the message can name
        /// the placeholder instead of a `to_string()` the user never wrote.
        interpolated: bool,
        /// A method on the type that answers its text fallibly
        /// (`cstring.decode`), which is the fix when there is one.
        fallible_text: Option<String>,
        /// A type parameter whose bounds don't render it: the fix is a
        /// bound, not a conformance.
        type_param: bool,
        span: Span,
    },
    /// A generic instance renders a value that no block renders at its
    /// types (type.generics/CC1): `show<T>` writes `{p}` with `p: Pair<T>`,
    /// and only `extend Pair<string>` writes `to_string`. Found by
    /// monomorphization, which makes the instance (#2567).
    #[error("`{ty}` does not implement `Displayable`")]
    NotDisplayableInInstance {
        ty: String,
        /// The instances from the outer call down to the one that renders,
        /// as a person reads them (`show<i64>`).
        chain: Vec<String>,
        /// The render in the generic body.
        at: Span,
        /// The call outside every instance that started the chain.
        call: Option<Span>,
    },
    /// #314: method called on a type param whose bounds don't provide it.
    #[error("no method '{method}' provided by the bounds on `{param}`")]
    UnboundedTypeParamMethod {
        param: String,
        method: String,
        bounds: Vec<String>,
        /// The core interface that declares `method`, if one does.
        suggest: Option<String>,
        span: Span,
    },
    #[error("infinite type: type variable would create infinite type")]
    InfiniteType { var: TypeVarId, ty: Type, span: Span },
    /// type.gradual/PC2: PascalCase name in a signature resolves to nothing
    #[error("unknown type `{name}`")]
    UnknownTypeName {
        name: String,
        /// Closest declared type name, if any
        suggestion: Option<String>,
        span: Span,
    },
    /// A `c_*` name that isn't one of the C scalars (`c_uchar`, `c_float`).
    /// Its own error because the useful answer is the list of names that are,
    /// and what the C type is called in Rask when the program meant it.
    #[error("unknown C type `{name}`")]
    UnknownCScalar {
        name: String,
        /// What Rask spells that C type as, when it has a spelling.
        spelled: Option<&'static str>,
        span: Span,
    },
    /// type.gradual/PC3: single uppercase letters are reserved for type parameters
    #[error("single-letter type name `{name}` is reserved for type parameters")]
    SingleLetterTypeName {
        name: String,
        kind: String,
        span: Span,
    },
    /// A type's name starts with a capital, so `Name(…)` reads as building one.
    #[error("type name `{name}` starts with a lowercase letter")]
    LowercaseTypeName {
        name: String,
        kind: String,
        span: Span,
    },
    #[error("try can only be used in functions returning Option or Result, found {return_ty}")]
    TryInNonPropagatingContext { return_ty: Type, span: Span },
    #[error("error type mismatch in `try`: propagating `{inner_err}`, but function returns `_ or {outer_err}`")]
    TryErrorMismatch { inner_err: String, outer_err: String, span: Span },
    /// ER31a: more than one variant of the boundary enum wraps the same error
    /// type, so `try` can't pick one on its own.
    #[error("`try` can't tell which variant of `{outer_err}` should wrap `{inner_err}`")]
    AmbiguousErrorWrap {
        inner_err: String,
        outer_err: String,
        variants: Vec<String>,
        span: Span,
    },
    #[error("try can only be used within a function")]
    TryOutsideFunction { span: Span },
    /// ER47: bare `try` on an optional inside a function that returns `T or E`.
    /// `none` has no error branch to land in.
    #[error("`try` on an optional needs a `T?`-returning function, found `{return_ty}`")]
    TryAbsenceIntoResult { return_ty: Type, span: Span },
    /// ER47: bare `try` on a result inside a function that returns `T?`.
    #[error("`try` on a result needs an error branch to leave through, found `{return_ty}`")]
    TryErrorIntoOptional { return_ty: Type, span: Span },
    /// ER47: bare `try` on a flat `T? or E` — two branches could leave, so the
    /// composite has to say which is which.
    #[error("`try` on a `{found}` has two ways to leave")]
    TryOnFlatShape { found: Type, span: Span },
    /// ER14: `catch` is results-only.
    #[error("`catch` on an optional — absence carries no error")]
    CatchOnOptional { found: Type, span: Span },
    /// ER12: `?` is optionals-only.
    #[error("`?` on a result — `?` marks absence, not failure")]
    PresenceTestOnResult { found: Type, span: Span },
    /// ER12: `??` is optionals-only.
    #[error("`??` on a result — `?` marks absence, not failure")]
    CoalesceOnResult { found: Type, span: Span },
    /// OPT3/OPT11, and ER12 from the other side: `??` supplies the branch a
    /// `T?` doesn't have. On a value that is always there, there's no branch to
    /// supply and no way to lower it.
    ///
    /// Caught here rather than left to unification, which used to unify the
    /// operand against a synthesized `T or _` and report the failure as a
    /// mismatch against that shape — "expected `i64`, found `i32 or _`", naming
    /// an error branch the program never had (#662).
    ///
    /// `from_index` marks the case worth its own advice: `m[k]` panics when the
    /// key is absent rather than handing back a `T?`, so reaching for `??`
    /// after it is the natural mistake and `.get(k)` is the answer.
    #[error("`??` on `{found}` — there's no absent branch to fall back to")]
    CoalesceOnNonOptional {
        found: Type,
        from_index: bool,
        /// The left operand, whose type is the reason this is an error.
        value_span: Span,
        /// The fallback, which is the dead code to delete.
        default_span: Span,
        span: Span,
    },
    /// `!` negates a `bool`. `T?` doesn't coerce to `T` (OPT5), so lifting `!`
    /// through an optional is rejected rather than guessed — on a `bool?` a
    /// reader can't tell "negate the payload" from "test for absence".
    #[error("`!` on `{found}` — negation doesn't reach through an optional")]
    NotOnOptional { found: Type, span: Span },
    /// mem.unsafe/PT6: `*p` where `p: *T?`. It may be the null address.
    #[error("`*` on `{found}`, which may be absent")]
    DerefOptionalPointer { found: Type, span: Span },
    /// CV1a/CV2: an integer that doesn't fit the position it's going into.
    /// Widening is implicit; anything that can lose a value has to name a policy.
    #[error("`{from}` doesn't fit in `{to}`")]
    NarrowingNeedsPolicy { from: Type, to: Type, span: Span },
    /// ER11/ER31: a result whose error side can hold `extra`, going into a slot
    /// whose error side can't. An error union never narrows.
    #[error("`{from}` doesn't fit in `{to}`: `{extra}` isn't one of its errors")]
    ErrorUnionNarrowing { from: Type, to: Type, extra: Type, span: Span },
    /// A pointer whose element type isn't the one the slot declares.
    ///
    /// Nothing converts here: the pointer is an address, and the reader decides
    /// the stride from its own type. So `*i64` where `*i32` is wanted isn't a
    /// narrowing with a policy to pick — it's a different pointer.
    #[error("`{from}` can't be used where `{to}` is expected")]
    PointeeMismatch { from: Type, to: Type, span: Span },
    /// ORD4: arithmetic between a signed and an unsigned integer. Comparison is
    /// the one operator family that crosses signedness, because it has an
    /// obviously-correct answer; `u64 + i32` has no obviously-correct result type.
    #[error("`{op}` between `{left}` and `{right}` — one is signed, the other isn't")]
    MixedSignednessArithmetic { op: &'static str, left: Type, right: Type, span: Span },
    /// CV1a: int→float is never implicit, so an integer and a float can't meet
    /// under an arithmetic operator. It type-checked, and native answered with an
    /// integer — the float operand was dropped without a word (#816).
    #[error("`{op}` between `{left}` and `{right}` — one is an integer, the other a float")]
    IntFloatArithmetic { op: &'static str, left: Type, right: Type, span: Span },
    /// ER11: `T or E` (E ≠ none) only auto-wraps at `return`.
    #[error("`{value}` doesn't become a `{target}` here — auto-wrap is return-only")]
    NoAutoWrapOutsideReturn { value: Type, target: Type, span: Span },
    /// OPT13: `x!` extracts the payload of a `T?`. On a value that is always
    /// there, there is no payload to extract and nothing that could panic.
    #[error("`!` on `{found}` — there's no payload to force out")]
    ForceUnwrapOnNonOptional { found: Type, span: Span },
    /// OPT32: `take` needs a `T?` place.
    #[error("`take` needs an optional slot, found `{found}`")]
    TakeOnNonOptional { found: Type, span: Span },
    /// OPT32: `take` empties the slot, so the slot has to be writable.
    #[error("`take` needs a mutable place")]
    /// `kind` says what `name` is, which decides the remedy.
    TakeOnImmutablePlace { name: String, kind: super::BindingKind, span: Span },
    /// std.api/SD4: the wrapper shapes have no methods; the operator replaces it.
    #[error("no method `{method}` on `{receiver}`")]
    WrapperMethodCut {
        method: String,
        receiver: Type,
        /// The operator spelling that does this job.
        fix: String,
        span: Span,
    },
    /// `x.field` on a `T?`: the wrapper has no fields either. The test
    /// `if x?` doesn't narrow, so the field is reached through `?.` or a bind.
    #[error("no field `{field}` on `{receiver}`")]
    WrapperFieldCut { field: String, receiver: Type, chained: bool, span: Span },
    /// A path through a function, or a `{ }`-bodied closure (`function_name`
    /// `None`), reaches the end where the other paths `return` a value.
    #[error("missing return statement")]
    MissingReturn {
        function_name: Option<String>,
        expected_type: Type,
        span: Span,
    },
    /// A `@noreturn` function's body can reach its end.
    #[error("`{function_name}` is `@noreturn`, but its body can finish")]
    NoReturnFinishes {
        function_name: String,
        span: Span,
    },
    /// `return` inside a `@noreturn` function.
    #[error("`return` in a `@noreturn` function")]
    NoReturnReturns {
        span: Span,
    },
    /// `return value` in a test or benchmark, which returns nothing.
    #[error("a test returns nothing, so `return` can't hand back a value")]
    ValueFromTest {
        span: Span,
    },
    #[error("generic argument error: {0}")]
    GenericError(String, Span),
    #[error("closure touches `{var}` while `{method}` holds it")]
    AliasingViolation {
        var: String,
        borrow_span: Span,
        access_span: Span,
        /// The closure changes `var`; otherwise it reads it while the call changes it.
        access_changes: bool,
        /// The method holding `var` while the closure runs.
        method: String,
    },
    #[error("cannot mutate parameter `{name}`")]
    MutateReadOnlyParam {
        name: String,
        span: Span,
    },
    /// TR18: `s = v` on `mutate s: any I`.
    #[error("cannot replace `mutate` parameter `{name}` of type `any {interface}`")]
    ReplaceLentInterface {
        name: String,
        interface: String,
        span: Span,
    },
    /// A required edge (`Link<T>`, no `?`) — needs batches to build and a delete
    /// policy to destroy, neither of which the prototype has.
    #[error("a required `Link<T>` edge is not supported yet — write `Link<T>?`")]
    NonOptionalLink {
        span: Span,
    },
    /// CI2: an opaque C struct (`extern "C" struct Name`) held by value. Rask
    /// knows neither its size nor its fields, so a struct holding one was
    /// laid out without it and C wrote past the end (#3086).
    #[error("`{name}` is an opaque C type, so it can only be used behind a pointer")]
    OpaqueByValue {
        name: String,
        span: Span,
    },
    /// mem.resources/RC5: a `for` over a vector it owns (`v.take_all()`, a
    /// call's result) whose elements must be consumed. Leaving the loop early
    /// drops what's left.
    #[error("a `for` over an owned `{container}` of linear elements drops what's left if it exits early")]
    OwnedLoopOverLinear {
        container: Type,
        span: Span,
    },
    /// mem.racks/RK14: a rack's node is a struct. Its edges are `Link<T>?`
    /// fields, and a scalar, a string or an enum has none for `delete` to null.
    #[error("`Rack<{node}>`: a rack's nodes have to be structs")]
    RackNodeNotStruct {
        node: Type,
        span: Span,
    },
    /// A struct or enum that reaches itself through inline storage only, so no
    /// finite layout exists. `through` spells the chain when it goes via other
    /// types: `Node -> Edge -> Node`.
    #[error("`{name}` contains itself, so it has no size")]
    RecursiveTypeHasNoSize {
        name: String,
        through: String,
        site: HoldsItself,
        span: Span,
    },
    /// mem.racks/RK11: `<`, `compare` or `sort` on links. A link is the node's
    /// address, so the answer would come from the allocator. `op` is what the
    /// source wrote.
    #[error("`{op}` on `{recv}` would order nodes by address")]
    LinkNotOrderable {
        op: String,
        recv: String,
        span: Span,
    },
    /// type.generics/CO1: `<` or `compare` on a `Vec`, fixed array, `Map` or
    /// `Set`, none of which is Comparable. `op` is what the source wrote;
    /// `noun` is "a sequence", "a map" or "a set".
    #[error("`{op}` on `{recv}`: {noun} has no order")]
    CollectionNotOrderable {
        op: String,
        recv: String,
        noun: String,
        span: Span,
    },
    /// mem.racks/RK1: a `take self` method called through a link would move
    /// the node out of the rack that owns it.
    #[error("`{method}` takes its `{node}`, and a link only reaches one")]
    TakeSelfThroughLink {
        method: String,
        node: String,
        span: Span,
    },
    #[error("`{method}` on a `Shared` doesn't take a closure")]
    SharedAccessClosure {
        method: String,
        span: Span,
    },
    /// `Mutex.new(1)`: a locking strategy called as if it held a value.
    #[error("`{name}` is a strategy for `Shared`, not a container")]
    StrategyAsContainer {
        name: String,
        constructor: &'static str,
        span: Span,
    },
    #[error("cannot mutate `{name}` — declared `let`")]
    MutateConst {
        name: String,
        span: Span,
    },
    #[error("cannot mutate `{name}` — bound from a shared read lock")]
    MutateWithBinding {
        name: String,
        span: Span,
    },
    /// OPT19 / std.iteration/I1: a name a test or a pattern introduced. Same
    /// immutability as `let`, but "add `mut`" isn't writable at any of these
    /// sites, so the remedy comes from `from`.
    #[error("cannot mutate `{name}` — it's a binding, not a slot")]
    MutateBoundName {
        name: String,
        from: crate::checker::BoundFrom,
        span: Span,
    },
    /// `c?.bump(…)` with `bump(mutate self)`: the call would change a copy
    /// read out of `c` (OPT10, OPT19).
    #[error("a `mutate self` call through `?.` would change a copy")]
    MutateThroughChain {
        receiver: Option<String>,
        method: String,
        span: Span,
    },
    /// `x!.f = v` where the payload is a value: `x!` reads it out, so the
    /// write lands on the copy (OPT19).
    #[error("cannot write into a payload `!` read out")]
    WriteThroughForce {
        span: Span,
    },
    #[error("`string` has no `{method}` — strings are immutable")]
    StringIsImmutable {
        method: String,
        span: Span,
    },
    #[error("`string.new()` doesn't exist — an empty string is `\"\"`")]
    StringNewRemoved {
        span: Span,
    },
    /// type.temporary/TM2: a value of a `@temporary` type somewhere that would
    /// keep it past the expression that made it.
    #[error("a `{ty}` can't be kept")]
    TemporaryKept {
        /// The temporary type, as written for the reader.
        ty: String,
        /// What would have kept it.
        holder: KeptBy,
        /// The opening of the type's doc comment: what a value of it is.
        what: Option<String>,
        /// The type's ways to keep one (`@temporary(keep: [...])`): each
        /// method, the type it returns, and the opening of its doc
        /// comment, which says what keeping it that way costs.
        keep: Vec<(String, String, Option<String>)>,
        span: Span,
    },
    /// type.reads-as/RA4: a method the field has that doesn't only read.
    #[error("`{ty}` reads as `{field}`, which lends only methods that read")]
    ReadsAsWrite {
        ty: String,
        field: String,
        method: String,
        span: Span,
    },
    /// type.reads-as/RA1: `@reads_as(name)` on a struct with no such field.
    #[error("`{ty}` reads as a field it doesn't have")]
    ReadsAsNoField {
        ty: String,
        /// The name written, if it was a name at all.
        written: Option<String>,
        fields: Vec<String>,
        span: Span,
    },
    /// A `with` guard's bare identifier used as the block's own produced
    /// value, where the payload is a struct/enum/union. Boxes hand out no
    /// guards — the payload is reachable only inside the block (mem.shared-rack-heap,
    /// "Why scoped access, not guards"). Scalars and `string` aren't checked
    /// here: copying them out is already an independent value (#559).
    #[error("the `with` guard `{name}` can't leave its block")]
    WithGuardEscapes {
        name: String,
        type_name: String,
        span: Span,
    },
    /// tool.warnings/W9 (`torn_lock_update`, W0907): a `with` block over a sync
    /// box assigns two or more fields of the locked value without `staged()`.
    ///
    /// A warning, not an error — partial state is sometimes harmless, and Rask
    /// has no poisoning to make it loud. But `ctrl.panic/LK3` means a panic
    /// between those two writes leaves survivors a half-done update, and
    /// `staged()` is the by-construction fix, so the sites that need it get
    /// pointed at it rather than left to find it.
    #[error("multi-field update under a lock without staged()")]
    TornLockUpdate {
        binding: String,
        source_name: String,
        first_field: String,
        second_field: String,
        first_span: Span,
        second_span: Span,
    },

    /// type.enums/PM7: a `match` arm that can never run, because a catch-all
    /// above it takes every value or an unguarded arm above it already tests
    /// the same variant.
    /// tool.warnings/W4 (`unreachable_code`, W0902): a statement after one
    /// control never gets past.
    #[error("unreachable code")]
    UnreachableCode {
        /// The first statement nothing reaches.
        span: Span,
        /// The statement that stops control.
        after: Span,
        leaves: super::unreachable::Leaves,
    },
    #[error("unreachable match arm")]
    UnreachableArm {
        /// The arm that took this one's values, written as it reads.
        earlier: String,
        span: Span,
    },

    /// conc.sync/ST1: `staged()` is the source of a `with` binding and nothing
    /// else. `read`/`write` also have an expression-scoped form (R5); staged has
    /// none, because the commit needs a block boundary to happen at.
    #[error("`staged()` only works as the source of a `with` block")]
    StagedOutsideWith {
        name: String,
        span: Span,
    },

    /// conc.sync/ST3a: `staged()` under the `Local` strategy. There is no other
    /// task to observe a torn update and no unwind boundary to protect against,
    /// so the clone would buy nothing and cost a copy.
    #[error("`staged()` has nothing to protect under `Local`")]
    StagedOnLocal {
        name: String,
        span: Span,
    },

    /// conc.sync/ST1: `staged()` on a payload that can't be cloned.
    #[error("`staged()` needs a payload it can copy")]
    StagedNotCloneable {
        name: String,
        payload: String,
        span: Span,
    },

    /// conc.sync/R4: bare `with shared as v` — the lock has to be named.
    #[error("`with {name} as {binding}` doesn't say which lock")]
    BareSharedWith {
        name: String,
        binding: String,
        span: Span,
    },

    #[error("heap allocation in @no_alloc function: {reason}")]
    NoAllocViolation {
        reason: String,
        function_name: String,
        span: Span,
    },
    #[error("this `let` pattern can fail to match; it needs an `else`")]
    LetPatternCanFail {
        /// Values the pattern doesn't take.
        missing: Vec<String>,
        span: Span,
    },
    #[error("a guard's `else` has to leave")]
    GuardElseMustDiverge {
        span: Span,
    },
    /// ctrl.flow/CF14: `let x = e else { … }`, `let P(x, y) = p else { … }`.
    #[error("this `let` always matches, so its `else` never runs")]
    GuardNeverFails {
        binding: Option<String>,
        shape: TwoBranch,
        else_span: Span,
    },
    /// ctrl.flow/CF14: `let i64 as n = load() else { … }`.
    #[error("a guard doesn't pick a branch of an optional or a result")]
    GuardPicksBranch {
        ty: Type,
        binding: Option<String>,
        optional: bool,
        picks_value: bool,
        span: Span,
    },
    #[error("unexpected `{annotation}` annotation for parameter `{param_name}`")]
    UnexpectedAnnotation {
        annotation: String,
        param_name: String,
        param_index: usize,
        span: Span,
    },
    /// PM4: an argument going into a `mutate` parameter is written
    /// `mutate arg`. Method receivers are exempt.
    #[error("`{callee}` can delete from `{arg}` — say `deleting` at the call site")]
    MissingDeletingMarker {
        callee: String,
        arg: String,
        param_name: String,
        /// The call as it should read, for the fix: `f(mutate c)`.
        call: String,
        span: Span,
    },
    /// PM4: an argument going into a `mutate` parameter is written
    /// `mutate arg`. Method receivers are exempt.
    #[error("`{callee}` mutates `{arg}` — mark it at the call site")]
    MissingMutateMarker {
        callee: String,
        arg: String,
        param_name: String,
        /// The call as it should read, for the fix: `f(mutate c)`.
        call: String,
        span: Span,
    },
    /// mem.borrowing/W1: a `with` source that is neither an element reached by
    /// key nor a box.
    #[error("`with` needs an element or a `Shared`, and `{place}` is a `{ty}`")]
    WithNeedsElementOrBox {
        /// Not called `source`: `thiserror` reads that name as the error cause.
        place: String,
        /// Rendered through the type table — `Display` on a `Type` prints a
        /// `Named` id as `<type#3>`.
        ty: String,
        binding: String,
        span: Span,
    },

    /// mem.borrowing/W1: a `with` source that is a call on something other
    /// than a `Shared`. The call hands back a value, so the binding is a copy
    /// and every write to it is thrown away when the block ends.
    #[error("`with` can't scope `{call}` — it's a call on a `{receiver_ty}`, not a `Shared` lock")]
    WithOverCall {
        /// The call as the author wrote it, `c.write()`.
        call: String,
        receiver_ty: String,
        result_ty: String,
        binding: String,
        span: Span,
    },

    /// F3: two arguments of one call reach the same storage and one of them
    /// writes. `written` is the path going in as `mutate`, `other` the path it
    /// overlaps.
    #[error("`{callee}` gets `{other}` while `{written}` is borrowed for writing")]
    OverlappingArgumentBorrow {
        callee: String,
        written: String,
        other: String,
        span: Span,
    },
    /// type.sequence/SEQ34, SEQ47: a terminal that keeps items (`to_vec`,
    /// `to_map`, `reduce`, or a pick like `find` over a sequence that isn't
    /// a collection) handed items that aren't Copy and that the chain only
    /// lends. It owns nothing it could keep, and it doesn't deep-clone on its
    /// own.
    #[error("`{terminal}` has nothing it may keep — `{elem}` is lent, not owned")]
    KeepsLentItems {
        terminal: String,
        /// The item type, as written for the reader.
        elem: String,
        /// What the items come from: `rows`, `vecs()`, `s`.
        lender: String,
        /// The lender is a collection, which still holds every item.
        collection: bool,
        /// The item has a `clone` to offer; an `any I` box and a runtime
        /// handle don't.
        cloneable: bool,
        span: Span,
    },
    /// type.sequence/SEQ47: `Vec.zip` over elements that aren't Copy. It
    /// lends both vectors, so a pair has no element of its own to hold.
    #[error("`zip` can't pair `{elem}` — both vectors only lend their elements")]
    ZipOfLentItems {
        /// The element type, as written for the reader.
        elem: String,
        span: Span,
    },
    /// A closure that captures, handed to C as a function pointer
    /// (struct.c-interop/CB6).
    #[error("a closure handed to C as a function pointer captures `{captured}`")]
    CCallbackCaptures { captured: String, span: Span },
    /// A Rask closure type in a C signature, where C wants a function
    /// pointer (struct.c-interop/TM2).
    #[error("`{ty}` is a Rask closure, which C can't take or give")]
    ClosureCrossesToC {
        /// The closure type, as written.
        ty: String,
        /// The function pointer type to write instead.
        fix: String,
        /// The struct field it sits in, when it isn't the written type itself.
        field: Option<String>,
        span: Span,
    },
    /// A struct aligned past 16 bytes, passed by value to or from C
    /// (struct.c-interop/TM9): compilers disagree on where it goes.
    #[error("`{ty}` is aligned to {align} bytes, too much to pass to C by value")]
    OverAlignedCArgument {
        ty: String,
        align: u32,
        /// The callback type it's a parameter of, when it isn't the
        /// function's own.
        callback: Option<String>,
        span: Span,
    },
    /// `*p = v` of a type that holds something to release (mem.unsafe/PT9):
    /// the store would lose the value it writes over.
    #[error("a plain store through a pointer can't write a `{ty}`")]
    OwningStoreThroughPointer {
        ty: String,
        span: Span,
    },
    /// `p.read()` of a pointee that moves: the copy and the value still at
    /// `p` would both own what it holds (mem.unsafe).
    #[error("`read()` through a pointer can't copy a `{ty}`")]
    PointeeReadMoves {
        ty: String,
        span: Span,
    },
    /// `[x; n]` of a value that isn't plain data (mem.value/VS11).
    #[error("`[x; n]` repeats a `{ty}`, which isn't plain data")]
    RepeatNotCopy {
        /// The value's type as written: `T` in a generic body.
        ty: String,
        cause: crate::MoveCause,
        span: Span,
    },
    /// A `@copies` type over 16 bytes (mem.value/CP3). `field` is the one
    /// that took it over; `generic` says the size counts fixed fields alone.
    #[error("`@copies` type `{type_name}` is over the 16-byte cap")]
    CopiesTooBig {
        type_name: String,
        size: usize,
        field: Option<String>,
        generic: bool,
        attr_span: Span,
        span: Span,
    },
    /// A `@copies` type with a field that isn't plain data (mem.value/CP2).
    #[error("`@copies` type `{type_name}` has a field that moves")]
    CopiesFieldMoves {
        type_name: String,
        field_ty: String,
        cause: crate::MoveCause,
        attr_span: Span,
        span: Span,
    },
    /// `@copies` together with `@resource` (mem.value/CP6).
    #[error("`@copies` type `{type_name}` is also a `@resource`")]
    CopiesResource { type_name: String, span: Span },
    /// `try`, `catch` or `?` on a value with no absent or error branch.
    #[error("`{op}` on `{found}`, which has no absent or error branch")]
    TryOnNonResult {
        found: Type,
        op: &'static str,
        span: Span,
    },
    /// The body used a loop's item as one type, and the source it walks,
    /// which settled only after the body was checked, yields another.
    #[error("loop yields `{yields}`, but its item is used as `{used_as}`")]
    LoopItemMismatch {
        yields: Type,
        used_as: Type,
        span: Span,
    },
    #[error("`{found}` can't be iterated")]
    NotIterable {
        found: Type,
        /// What the source is, for the fix: its shape decides what to write.
        shape: NotIterableShape,
        span: Span,
    },
    #[error("{operation} requires `unsafe` block")]
    UnsafeRequired {
        operation: String,
        span: Span,
    },
    /// mem.unsafe/UT3: `unsafe` on a conformance to an ordinary interface,
    /// or on an `extend`: a promise nothing relies on.
    #[error("`unsafe` here promises nothing")]
    UnsafeWithoutContract {
        /// The interface, for a conformance; `None` for a plain `extend`.
        interface: Option<String>,
        span: Span,
    },
    #[error("{problem}")]
    LayoutAttribute {
        problem: String,
        span: Span,
    },
    #[error("`transmute` from `{from}` ({from_size} bytes) to `{to}` ({to_size} bytes)")]
    TransmuteSizeMismatch {
        from: Type,
        to: Type,
        from_size: u32,
        to_size: u32,
        span: Span,
    },
    #[error("`transmute` of a `{from}` has no target type")]
    TransmuteNeedsTarget {
        from: Type,
        span: Span,
    },
    #[error("method `{method}` has Self in its signature and cannot be called through `any {interface_name}`")]
    InterfaceObjectSelfMethod {
        interface_name: String,
        method: String,
        /// `Self` is the return type; otherwise it's a parameter's.
        returns: bool,
        /// Written as an operator (`x == y`), not as a method call.
        operator: bool,
        span: Span,
    },
    /// type.interfaces/TR2: `any I` where every method of `I` needs `Self` or
    /// type parameters, so a box has nothing it can call.
    #[error("`any {interface}` has no method a box can call")]
    MethodlessBox {
        interface: String,
        span: Span,
    },
    /// `==` on a tuple or optional with a part that has no `eq`.
    #[error("`{ty}` can't be compared with `==`: `{part}` has no `eq`")]
    NoEquality {
        ty: Type,
        part: Type,
        span: Span,
    },
    #[error("generic method `{method}` cannot be called through `any {interface_name}`")]
    InterfaceObjectGenericMethod {
        interface_name: String,
        method: String,
        span: Span,
    },
    /// `Error.NotFound` — picking a variant off the erased error type.
    ///
    /// `Error` is an interface, so it has no variants to pick. Nothing said so: the
    /// name resolved to a builtin symbol with no type behind it, the access
    /// handed back an open type variable, and the variable then unified with
    /// whatever the surrounding code expected. `Error.CompletelyMadeUp` passed
    /// the checker, ran to `0` natively and died on the interpreter with
    /// "undefined variable `Error`" (#1095).
    #[error("`Error` is an interface, not an enum — `{member}` is not one of its variants")]
    ErrorInterfaceMember {
        member: String,
        span: Span,
    },
    /// `expect_text` written where the test runner couldn't rewrite it, or
    /// where one call would have to hold several texts (std.testing/T24,
    /// T25).
    #[error("{}", why.message())]
    ExpectTextMisuse {
        why: ExpectTextMisuse,
        span: Span,
    },
    /// `Named("x")` with `Named` an interface. An interface has no fields
    /// and no constructor, so there's nothing to build. The checker let it
    /// through and MIR lowering gave up (`Error("too big")`), or the binding
    /// came out with no type (#2360).
    #[error("`{name}` is an interface, so it can't be built")]
    InterfaceCalled {
        name: String,
        span: Span,
    },
    /// `match n { 1 => …, 2 => … }` on an integer, with nothing to catch the
    /// rest. No list of arms exhausts an integer, a float, a string or a char,
    /// and nothing said so: native produced no value and carried on, the
    /// interpreter panicked with "no matching arm" (#1090).
    #[error("this `match` on `{ty}` has no arm for the values the others don't name")]
    MatchNeedsWildcard {
        ty: String,
        /// A guarded arm would have taken the rest, had it no guard.
        guarded: bool,
        span: Span,
    },
    /// `for mutate x in src` where `src` lends its items read-only
    /// (type.sequence/SEQ45). A `Sequence<T>` hands each item to the body as a
    /// borrow, so the writes went to a copy and vanished (#1512).
    #[error("`for mutate` over a `{found}`, which lends its items read-only")]
    ForMutateReadOnlySource {
        found: Type,
        /// A chain head walked through its `as_sequence()` — a `Set`.
        through_as_sequence: bool,
        span: Span,
    },
    /// `for mutate h in rack`. The loop gives links, which write their nodes
    /// without `mutate` (#2326).
    #[error("`for mutate` over a `{found}`, whose links already write their nodes")]
    ForMutateOverRack {
        found: Type,
        span: Span,
    },
    /// `break 42` from a `while` or a `for` (ctrl.flow/CF20, CF21).
    ///
    /// Those forms are statements — when the condition goes false there is
    /// nowhere for a value to go. `loop` is the one that produces one. Nothing
    /// checked it: the only question asked was whether the loop-value stack had
    /// a top, and it only ever does for a `loop` in expression position
    /// (#1090).
    #[error("cannot break with a value from a `{form}` loop")]
    BreakValueFromStatementLoop {
        form: &'static str,
        /// The loop's header, so the message can point at both.
        header: Span,
        span: Span,
    },
    /// `b.(comptime { 42 })` — the block names a field, so it has to produce a
    /// name. This one produced a number.
    ///
    /// It used to fall into "the field name has to be known at compile time",
    /// which tells someone who has already written a `comptime` block to write
    /// a `comptime` block (#1090).
    #[error("a `comptime` block naming a field has to produce a string — this one produced `{ty}`")]
    ComptimeFieldNameNotString {
        ty: String,
        span: Span,
    },
    #[error("`{ty}` does not implement `{interface_name}`")]
    InterfaceNotSatisfied {
        ty: String,
        interface_name: String,
        /// Where the requirement came from. The advice differs completely: a
        /// failed `as any Interface` is fixed by implementing the interface, a failed
        /// generic bound is usually fixed by passing a different type, and a
        /// `Numeric`/`Integer` bound can't be implemented at all. One message
        /// for all three told everyone to "implement `Integer` for `Marker`"
        /// and explained itself in terms of interface objects (#713).
        context: InterfaceBoundContext,
        /// The first method the type doesn't have, where one is known. A
        /// conformance header that says "missing methods" and stops sends the
        /// author looking through a block that may be one method short —
        /// `Hashable` needs `eq` as well as `hash`, and nothing said so. The
        /// second half is the signature to write.
        missing: Option<(String, String)>,
        /// The type implements another interface of this name — the stdlib's,
        /// shadowed by the program's own (#1329). "Missing methods" would be
        /// wrong: it may well have every one of them.
        namesake: bool,
        /// G1: the type never declares `T implements I`. `Some(true)` when it
        /// has every method anyway, so the declaration is all that's missing.
        undeclared: Option<bool>,
        span: Span,
    },
    /// A bound, conformance header or cast naming an interface that doesn't exist.
    ///
    /// Used to be reported as `InterfaceNotSatisfied` with `_` standing in for the
    /// type, because an unknown interface has no type to blame — so a typo in a
    /// bound read as a mysterious failure of the type system rather than as a
    /// name nobody had declared.
    #[error("no interface named `{interface_name}`")]
    NoSuchInterface {
        interface_name: String,
        /// Declared interface names, for a did-you-mean.
        known: Vec<String>,
        span: Span,
    },

    /// G1: the block has the method, with a signature the interface doesn't ask
    /// for. Distinct from `InterfaceNotSatisfied` because "you're missing methods"
    /// pointing at a block that plainly has them is the worst kind of wrong
    /// (#1164) — the answer is which signature, not which method.
    #[error("`{ty}.{method}` doesn't match what `{interface_name}` requires")]
    ConformanceSignatureMismatch {
        ty: String,
        interface_name: String,
        method: String,
        expected: String,
        found: String,
        span: Span,
    },

    /// fmt/G1: a type's own `debug` is its `Debug` conformance, since every
    /// type has one (G2), so it has the interface's shape. `{x:debug}` calls
    /// it as `func debug(self) -> string`; any other shape read garbage or
    /// crashed (#2463).
    #[error("`{ty}.debug` doesn't match what `Debug` requires")]
    DebugSignatureMismatch {
        ty: String,
        found: String,
        span: Span,
    },

    /// CL2: a type's own `clone` is `func clone(self) -> Self`. `x.clone()`
    /// is typed as a copy of `x`, and a holder's derived clone and a
    /// container's clone call it that way; any other shape crashed the
    /// program or the compiler (#2530).
    #[error("`{ty}.clone` isn't `func clone(self) -> {ty}`")]
    CloneSignatureMismatch {
        ty: String,
        found: String,
        span: Span,
    },

    /// MN3/GT3: two conformances of one generic interface to one type, asking for
    /// the same method with different signatures. The conformances are each
    /// well-formed; what has no answer is which `mul` a `m.mul(x)` means.
    #[error("`{ty}` conforms to both `{first}` and `{second}`, and they want different `{method}`s")]
    OverlappingInterfaceConformance {
        ty: String,
        first: String,
        second: String,
        method: String,
        span: Span,
    },

    /// MN2: one definition per name. Two blocks each defining `label` on one
    /// type, whichever interfaces they name, is a duplicate; the last one read
    /// used to win silently.
    #[error("`{ty}` already defines `{method}`")]
    DuplicateMethod {
        ty: String,
        method: String,
        first: Span,
        /// For two `extend` blocks with different headers: the instance
        /// both fit (`Opt<string>` for `Opt<T>` and `Opt<string>`).
        meets_at: Option<String>,
        span: Span,
    },

    /// MN2 against the methods a `@binary` struct is given (type.binary/G1–G3):
    /// a block writing `build` or `build_into` again.
    #[error("`{ty}` is `@binary`, so it already has `{method}`")]
    BinaryMethodClash {
        ty: String,
        method: String,
        first: Span,
        span: Span,
    },

    /// MN2 across the stdlib boundary: a program conformance writes a method
    /// the stdlib already gives the type.
    #[error("`{ty}` already has `{method}` from the standard library")]
    BuiltinMethodClash {
        ty: String,
        method: String,
        interface: String,
        span: Span,
    },

    /// MN1: an interface names what a type can do; its methods run on a value
    /// of a conforming type, never on the interface's own name.
    #[error("`{interface_name}` is an interface, and an interface has no static methods")]
    StaticCallOnInterface {
        interface_name: String,
        method: String,
        span: Span,
    },

    /// CD2: an `implements` block holds only the interface's methods. A plain
    /// method in it belongs in `extend T { }`.
    #[error("`{method}` is not part of `{interface_name}`")]
    MethodOutsideInterface {
        ty: String,
        interface_name: String,
        method: String,
        span: Span,
    },

    /// A generic name written with the wrong number of type arguments: a bound
    /// or conformance header on an interface (GT2), or an enum named at a
    /// variant, `Slot<i64, i64>.Full(1)` (#1480), or a type written wherever
    /// a type goes, `func f(b: Box2<i64, string>)` (#1481).
    #[error("`{name}` takes {expected} type argument(s), found {found}")]
    TypeArgCount {
        name: String,
        /// Parameters as declared, for the message: `["Rhs"]`. Empty for a
        /// type that isn't generic.
        params: Vec<String>,
        expected: usize,
        found: usize,
        /// The fix differs by where it was written.
        site: TypeArgSite,
        span: Span,
    },

    /// A number where a type parameter wants a type, `Bag<4>`, or a type where
    /// a `comptime` parameter wants a length, `Buf<i64>` (#3021).
    #[error("`{name}`'s `{param}` takes a {}, found `{found}`", if *wants_length { "length" } else { "type" })]
    TypeArgKind {
        /// The generic type or function the argument is written for.
        name: String,
        /// Empty for a compiler-provided type, which declares no names.
        param: String,
        /// The parameter is `comptime N: usize`.
        wants_length: bool,
        found: String,
        span: Span,
    },

    /// AT2: a conformance that doesn't say what an associated type answers with.
    #[error("`{ty}`'s `{interface_name}` conformance doesn't say what `{assoc}` is")]
    MissingAssocType {
        ty: String,
        interface_name: String,
        assoc: String,
        span: Span,
    },

    /// OR1: an unsuffixed literal on the left of an operator, where more than
    /// one primitive forms a pair with the type on the right.
    #[error("`{op}` between a literal and `{right}` could be any of {}", .candidates.join(", "))]
    AmbiguousLiteralOperand {
        right: String,
        op: String,
        candidates: Vec<String>,
        span: Span,
    },

    /// OR1/OR8: an operator whose operand pair names no conformance.
    #[error("no `{op}` for `{left}`")]
    NoOperatorConformance {
        left: String,
        /// `None` for the unary operators, which have one operand.
        right: Option<String>,
        /// The operator as written (`*`), not the desugared method name.
        op: String,
        /// The interface the pair would conform to (`Mul`).
        interface_name: String,
        /// The header the left operand wants, with `Rhs` read off the right.
        header: String,
        /// The left operand already has a method by this name, without a
        /// conformance — so the fix is a header, not a body.
        has_inherent: bool,
        span: Span,
    },

    /// OR6: `extend f64 { … }` — an inherent method on a primitive.
    #[error("`{ty}` takes conformances, not methods of its own")]
    InherentMethodOnPrimitive {
        ty: String,
        method: String,
        span: Span,
    },

    /// A program's `extend` or `implements` block on `Lanes<T, N>` or one of
    /// its names (`f32x4`). Its methods are the stdlib's; nothing else files
    /// under it.
    #[error("a program can't add to `{ty}`")]
    BlockOnLanes {
        ty: String,
        span: Span,
    },

    /// AT1: `type X = ...` or `Self.X` naming something no interface declares.
    #[error("no associated type `{assoc}` on `{interface_name}`")]
    UnknownAssocType {
        assoc: String,
        interface_name: String,
        /// Declared associated types, for a did-you-mean.
        known: Vec<String>,
        span: Span,
    },

    /// std.encoding/E12: an `Encode`/`Decode` bound that fails because of a
    /// specific field. Separate from `InterfaceNotSatisfied` because the advice is
    /// different — these markers are derived from the shape, not written out,
    /// so the fix is to change the field, and the message has to name it.
    #[error("`{ty}` cannot be {verb}")]
    NotSerializable {
        ty: String,
        interface_name: String,
        /// `verb` reads in the message: "encoded" or "decoded".
        verb: String,
        /// Dotted path to the offending field, when one can be pinned down.
        field: Option<String>,
        field_ty: Option<String>,
        span: Span,
    },

    /// std.encoding/E13a: a field the wire form leaves out with no default to
    /// build it from on decode.
    #[error("`{ty}` cannot be decoded: field `{field}` is left out of the wire form and has no default")]
    ExcludedFieldNeedsDefault {
        ty: String,
        field: String,
        span: Span,
    },

    /// std.encoding/E12b: the `decode` or `encode` in a `T implements Decode { }`
    /// or `Encode { }` block isn't the shape a codec can call.
    #[error("`{ty}`'s `{}` can't be used by a codec", hook.method())]
    BadCustomWire {
        ty: String,
        hook: super::WireHook,
        problem: WireHookProblem,
        span: Span,
    },

    /// std.encoding/E12b: a type reads itself through its own `decode` and
    /// would be written as its fields, which its `decode` doesn't read back.
    #[error("`{ty}` cannot be encoded: `{owner}` decodes through its own `decode`, so its fields aren't what it reads")]
    EncodeSkipsDecode {
        /// The type that was asked for.
        ty: String,
        /// The type with the `decode`: `ty` itself, or one it holds.
        owner: String,
        /// `owner` is something `ty` holds, not `ty` itself.
        through: bool,
        /// What its `decode` takes.
        wire: String,
        span: Span,
    },

    #[error("the `+` operator cannot be used on strings")]
    StringAddForbidden {
        span: Span,
    },

    /// type.generics/DT1: `duck interface` is scratchpad-only — it can't be public.
    #[error("`duck interface {name}` cannot be public")]
    PublicDuckInterface {
        name: String,
        span: Span,
    },

    /// type.interfaces/TR20: a `@resource` interface with no `take self`
    /// method, so nothing could ever consume its box.
    #[error("`@resource interface {name}` has no `take self` method")]
    ResourceInterfaceWithoutTake {
        name: String,
        span: Span,
    },

    /// type.aliases/T9: nominal type used where underlying expected, or vice versa
    #[error("nominal type mismatch: expected `{expected}`, found `{found}`")]
    NominalMismatch {
        expected: Type,
        found: Type,
        /// The nominal type, as written.
        nominal_name: String,
        /// The expected side is the nominal one: the fix wraps rather than
        /// unwraps.
        expected_is_nominal: bool,
        span: Span,
    },

    /// ER21: public function uses `or _` (must declare error types explicitly)
    #[error("public function `{function_name}` must declare error types explicitly")]
    PublicInferredError {
        function_name: String,
        span: Span,
    },

    #[error("non-exhaustive match: missing {missing:?}")]
    NonExhaustiveMatch {
        missing: Vec<String>,
        /// The match has guarded arms, which don't count toward coverage.
        guarded: bool,
        span: Span,
    },

    #[error("undefined name `{name}`")]
    UndefinedName {
        name: String,
        span: Span,
    },

    /// `Cash(amount: i32)` where `amount` is an `i32`: the colon was meant as
    /// a type annotation, but a bare type there tests the field's type, and a
    /// field of exactly that type always passes.
    #[error("`{field}: {ty}` tests a type that is always there")]
    FieldPatternExactType {
        pattern: String,
        field: String,
        ty: String,
        span: Span,
    },

    /// A use of `result` after `Job(result: IoError)`: the type test names
    /// the field's type and binds nothing, so there is no `result` to use.
    #[error("`{name}` is not bound by `{name}: {ty}`")]
    NameNotBoundByTypePattern {
        name: String,
        ty: String,
        span: Span,
    },

    /// `{s:x}`: a digit form on something that isn't a number.
    #[error("`{{:{spec}}}` needs {wants}, found {ty}")]
    FormatSpecNeedsNumber {
        spec: String,
        wants: &'static str,
        ty: String,
        span: Span,
    },

    /// Arithmetic on literals alone whose result doesn't fit its type:
    /// `const BIG: i8 = 100 + 100` (type.overflow/CT1).
    #[error("this arithmetic overflows `{ty}`")]
    ConstantOverflow {
        /// What it comes to; `None` when that is past 128 bits.
        value: Option<String>,
        ty: Type,
        min: String,
        max: String,
        span: Span,
    },

    /// A range pattern written high to low: `5..=1` matches nothing.
    #[error("`{start}..={end}` matches nothing")]
    EmptyRangePattern {
        start: String,
        end: String,
        span: Span,
    },

    /// A type's name where a value goes: `let w = Point`.
    #[error("`{name}` is a type, not a value")]
    TypeNameAsValue {
        name: String,
        span: Span,
    },

    #[error("unknown context `{name}` in `using` block")]
    UnknownContext {
        name: String,
        span: Span,
    },

    /// conc.sync/SH2: two `Shared` boxes with different strategies met.
    ///
    /// Not a deferrable obligation like most type mismatches — the strategy
    /// picks which lock the accessors take, so getting it wrong deadlocks
    /// rather than misbehaving visibly (#960).
    #[error("this `Shared` uses the `{found}` strategy, but `{expected}` is expected here")]
    SharedStrategyMismatch {
        found: String,
        expected: String,
        span: Span,
    },

    /// T6: cyclic type alias
    #[error("cyclic type alias: {cycle}")]
    CyclicTypeAlias {
        cycle: String,
        span: Span,
    },

    /// M6: `h.run(5)` where `run` is a field holding a function, not a method.
    #[error("`{field}` is a field on `{ty}`, not a method")]
    CallableFieldNotAMethod {
        ty: String,
        field: String,
        span: Span,
    },

    /// type.arrays/AR4–AR6: a write through a read-only `[T]`, or a
    /// parameter mode a `[T]` can't have yet.
    #[error("a `[T]` is read-only here")]
    ArrayViewWrite {
        how: ArrayViewWriteKind,
        span: Span,
    },

    /// type.arrays/AR7: `part = other` on a writable `[T]`. Its elements
    /// are written one by one; the array itself is never re-pointed.
    #[error("`{name}` is a writable `[T]` and can't be pointed at other elements")]
    RepointArrayView {
        name: String,
        span: Span,
    },

    /// type.arrays/AR7: the source of `with v[a..b] as part` reached inside
    /// the block other than by `v.len()`.
    #[error("`{source_name}` is reached only through `{binding}` inside this `with`")]
    WithCutSourceUsed {
        source_name: String,
        binding: String,
        with_span: Span,
        span: Span,
    },

    /// PM6c: `take` written on a type that is Copy at every instantiation.
    #[error("`take` on `{ty}` takes nothing — a Copy value is copied, not given")]
    TakeOnCopyType {
        param: String,
        ty: String,
        span: Span,
    },

    /// M7: a field and a method on one type share a name.
    #[error("`{ty}` has both a field and a method named `{name}`")]
    FieldMethodCollision {
        ty: String,
        name: String,
        span: Span,
    },

    /// V1, V2, V5: a method called from code that may not see it.
    /// `declared_by` names the package for a method without `public`; `None`
    /// is a `private` one.
    #[error("`{ty}.{method}` is not visible here")]
    MethodNotVisible {
        ty: String,
        method: String,
        declared_by: Option<String>,
        span: Span,
    },

    /// V5, S4: a field reached by name from code that may not see it.
    /// `declared_by` names the package for a field without `public`; `None`
    /// is a `private` one.
    #[error("field `{field}` on `{ty}` is not visible here")]
    FieldNotVisible {
        ty: String,
        field: String,
        declared_by: Option<String>,
        span: Span,
    },

    /// TM8: a union member that owns something. Nothing records which
    /// member is live, so nothing could know what to release.
    #[error("union `{union_name}` member `{member}` owns memory")]
    UnionOwningMember {
        union_name: String,
        member: String,
        ty: Type,
        span: Span,
    },

    /// A value C's `...` can't take: it reads each one as a number or a
    /// pointer.
    #[error("a `{ty}` can't be passed to a C variadic function")]
    VariadicArg {
        ty: Type,
        span: Span,
    },

    /// CB1: a function C can't call, handed to C as a function pointer.
    /// `name` is `None` for an expression that only picks a function at run
    /// time (an `if`, a field read): C needs code fixed when it's compiled.
    #[error("not a function C can call")]
    NotCCallable {
        name: Option<String>,
        span: Span,
    },

    /// PP4: a call to a C function-like macro that can't be made.
    #[error("`{name}` is a C macro that can't be called here: {problem}")]
    CMacroCall {
        name: String,
        problem: String,
        span: Span,
    },

    /// `&` on something that isn't stored anywhere: `&f()`, `&(a + b)`.
    #[error("`&` needs a variable, a field or an element")]
    AddressOfValue {
        span: Span,
    },

    /// UN1: a union literal names other than exactly one member.
    #[error("a `{ty}` is built from one member")]
    UnionMemberCount {
        ty: String,
        given: Vec<String>,
        members: Vec<String>,
        span: Span,
    },

    /// FD4: struct literal omits a field that has no default value
    #[error("missing field(s) in `{ty}` initializer")]
    MissingFields {
        ty: String,
        fields: Vec<String>,
        span: Span,
    },

    /// S1: a struct or enum name used as a function — `TaskId(1)`. Only a
    /// nominal type (`type Name = U`) has a `Name(value)` constructor (T7).
    #[error("`{name}` is {kind}, so calling it doesn't construct one")]
    TypeCalledAsFunction {
        name: String,
        /// Noun phrase with its article: "a struct" or "an enum".
        kind: String,
        /// Struct field names, so the fix can show the literal form.
        fields: Vec<String>,
        span: Span,
    },

    /// GC15: an error inside a copy of a function checked per call,
    /// reported at the outermost call that made the copy.
    #[error("`{function}` doesn't check with these argument types: {inner}")]
    InCopy {
        function: String,
        /// The parameters without a written type, with the copy's types.
        with: Vec<(String, Type)>,
        inner: Box<TypeError>,
        span: Span,
    },

    /// GC16: a function checked per call calls itself with a type that
    /// contains the one it was called with, so its copies never end.
    #[error("`{function}` calls itself at a growing type")]
    GrowingRecursion {
        function: String,
        grows: Growing,
        from: Type,
        to: Type,
        span: Span,
    },

    /// GC5: public function missing type annotation
    #[error("public function `{function_name}` requires explicit type annotations")]
    PublicMissingAnnotation {
        function_name: String,
        params: Vec<String>,
        missing_return: bool,
        span: Span,
    },

    /// D2: discard on Copy type (warning)
    #[error("`discard {name}` on Copy type `{ty}` has no effect")]
    DiscardCopyType {
        name: String,
        ty: Type,
        span: Span,
    },

    /// D3: discard on a value that must be consumed, or on one that holds
    /// such a value (`carrier`).
    #[error("cannot `discard` `{name}` — it must be consumed")]
    DiscardResourceType {
        name: String,
        ty: Type,
        carrier: bool,
        /// The calls that would consume it, spelled on `name` (`b.close()`).
        /// Empty when the type has no consuming method.
        consume: Vec<String>,
        span: Span,
    },

    /// SP3: zero step on range
    #[error("zero step")]
    ZeroStep {
        span: Span,
    },

    /// type.errors/ER50: a call's `T or E` result is thrown away.
    #[error("unused result of type `{ty}`")]
    UnusedResult {
        ty: String,
        /// The call as the fix will write it: `save(…)`, `….write_text(…)`.
        call: String,
        /// The enclosing function can pass this error on, so `try` is offered.
        can_try: bool,
        span: Span,
    },

    /// SP1/SP2: step direction doesn't match range direction (warning)
    #[error("step direction mismatch — range will be empty")]
    StepDirectionMismatch {
        range_span: Span,
        step_span: Span,
        /// "ascending" or "descending"
        range_direction: String,
        /// "positive" or "negative"
        step_direction: String,
    },


    /// mem.linear/L8: `clone` on a value consumed exactly once.
    #[error("`{ty}` can't be cloned — it's consumed exactly once")]
    CloneLinear {
        ty: String,
        /// The part consumed exactly once, when it is inside `ty` rather
        /// than `ty` itself (a `Vec<Heap<Item>>` field of a `Bag`).
        part: Option<String>,
        /// The value inside, when the receiver is a `Shared` that holds one.
        payload: Option<String>,
        span: Span,
    },

    /// type.aliases/T10: `clone` on a value holding a newtype that has no
    /// `clone`, inside a struct, enum, tuple or collection.
    #[error("`{ty}` can't be cloned — it holds a `{part}`, which has no `clone`")]
    CloneNewtypePart {
        ty: String,
        part: String,
        /// `ty` is a struct or enum, which can write a `clone` of its own.
        can_write_clone: bool,
        span: Span,
    },

    /// type.interfaces/TR11: an interface's `clone` returning its own box at
    /// other arguments (`any Sub<i64>` in `interface Sub<U>`). A box's clone
    /// hands back a box of the same type, so it names the box it is in.
    #[error("`clone` in `{interface}` returns `{found}`, not its own box `{own}`")]
    InterfaceCloneOtherBox {
        interface: String,
        found: String,
        own: String,
        span: Span,
    },

    /// `clone` on a value holding a handle that frees itself and has no
    /// `clone` of its own: the copy would be a second owner of one block.
    /// Also a method that copies a container's elements into something that
    /// outlives the call (`chunks`, `push_all`, `snapshot`).
    #[error("`{ty}` can't be copied by `{method}` — `{handle}` has no `clone`")]
    CloneHandle {
        ty: String,
        /// `clone`, or the element-copying method.
        method: String,
        /// The handle inside, or the value itself.
        handle: String,
        /// The handle is an `any I` box, which shares rather than frees twice.
        boxed: bool,
        /// The receiver is an `any I` box whose `I` inherits a `clone` that
        /// returns another box.
        inherited: Option<super::type_table::InheritedClone>,
        span: Span,
    },

    /// `clone` on a struct or enum that derived none and wrote none.
    #[error("`{ty}` has no `clone`")]
    CloneMissing {
        ty: String,
        /// The field (or variant) and its type that has no `clone`.
        field: Option<(String, String)>,
        span: Span,
    },

    /// conc.sync/SH9: `take` on a `Shared` whose payload isn't linear.
    #[error("`take` is for a `Shared` holding a value consumed exactly once")]
    TakeFromSharedBox {
        payload: String,
        span: Span,
    },

    /// The left side of `=` names nothing to store into.
    #[error("can't assign to {what}")]
    NotAPlace {
        what: &'static str,
        span: Span,
    },

    /// E5/R5/MX3: standalone sync access without chaining
    #[error("standalone `.{method}()` on `{ty}` must be chained — use `.{method}().field` or `with` block")]
    BareSyncAccess {
        ty: String,
        method: String,
        span: Span,
    },

    /// DL4: two or more inline sync accesses in one expression
    #[error("this expression takes {count} locks at once")]
    MultipleSyncAccesses {
        count: usize,
        /// The receiver of the second access, for the suggestion.
        recv: String,
        method: String,
        span: Span,
    },

    /// E16: mixed explicit and auto-indexed discriminants
    #[error("enum `{enum_name}`: if any variant has `= N`, all must")]
    MixedDiscriminants {
        enum_name: String,
        span: Span,
    },

    /// E17: explicit discriminant on variant with fields
    #[error("enum `{enum_name}`: variant `{variant}` cannot have both fields and an explicit discriminant")]
    DiscriminantWithPayload {
        enum_name: String,
        variant: String,
        span: Span,
    },

    /// E15: duplicate discriminant value
    #[error("enum `{enum_name}`: duplicate discriminant value {value} on `{first}` and `{second}`")]
    DuplicateDiscriminant {
        enum_name: String,
        value: i128,
        first: String,
        second: String,
        span: Span,
    },

    /// E24: `@tag` needs a named payload to flatten into the tagged object
    #[error("enum `{enum_name}`: `@tag(\"{tag}\")` needs named payloads, but variant `{variant}` has an unnamed one")]
    TagOnUnnamedPayload {
        enum_name: String,
        variant: String,
        tag: String,
        span: Span,
    },

    /// E24: `@tag`'s key collides with one of a variant's own payload fields
    #[error("enum `{enum_name}`: `@tag(\"{tag}\")` collides with field `{tag}` on variant `{variant}`")]
    TagCollidesWithField {
        enum_name: String,
        variant: String,
        tag: String,
        span: Span,
    },

    /// ER3: success and error types in `T or E` must be distinct
    #[error("`T or E` requires T and E to be distinct types — both sides are `{ty}`")]
    ResultNotDisjoint {
        ty: Type,
        span: Span,
    },

    /// ER3a: a generic's `T or E` collapsed to `E or E` at this call site.
    /// `param` is the type parameter, `arg` what it was bound to, `other` the
    /// spelling of the branch it collided with.
    #[error("`{param}` may not be `{arg}` here — it would collide with the `{other}` branch of `{callee}`")]
    ResultNotDisjointAtInstantiation {
        callee: String,
        param: String,
        arg: Type,
        other: Type,
        span: Span,
    },

    /// ER4: error type must implement `Error` — `message(self) -> string`.
    #[error("error type `{ty}` must implement `Error` — needs `func message(self) -> string`")]
    ErrorInterfaceMissing {
        ty: Type,
        span: Span,
    },

    /// U5 / nested-optional: a sum type cannot contain the same variant twice.
    /// Covers `T??` (= `(T or none) or none`), `(T or E) or E`, and similar.
    #[error("duplicate variant `{variant}` in sum type `{ty}`")]
    DuplicateSumVariant {
        ty: Type,
        variant: Type,
        span: Span,
    },

    /// ctrl.ensure/ER4 (body) and ER3 (`else` handler): `try` has nowhere to
    /// propagate to from cleanup code. `region` names which of the two it is.
    #[error("`try` can't be used {region}")]
    TryInEnsure {
        region: &'static str,
        span: Span,
    },

    /// type.errors/ER15: the message of `x! "..."` is built on the panic path,
    /// so a `try` in it would turn the force into an early return.
    #[error("`try` can't be used inside an unwrap message")]
    TryInUnwrapMessage { span: Span },

    /// `a is i64 as n` on a plain optional, which `a? as n` spells.
    #[error("a type test on an optional is spelled with `?`")]
    TypeTestOnOptional {
        shown: String,
        binding: Option<String>,
        span: Span,
    },

    /// A module constant used as a pattern whose type has no literal form, so
    /// "equal to it" would need the type's own equality (type.enums/PM9).
    #[error("constant `{name}` of type `{ty}` can't be a pattern")]
    ConstantPatternType { name: String, ty: Type, span: Span },

    /// A lowercase name in a pattern that names a module constant. It binds a
    /// new variable that hides the constant and takes every value, where the
    /// writer meant to compare (type.enums/PM9).
    #[error("`{name}` in a pattern binds a new variable that hides the constant")]
    PatternHidesConstant { name: String, span: Span },

    /// `x is 3` and `x is MAX`: an equality test, which `==` spells.
    #[error("`{shown} is {value}` is spelled `{shown} == {value}`")]
    ValueTestWithIs { shown: String, value: String, span: Span },

    /// A capitalised bare name in a pattern that names no variant of the
    /// value's enum and no type. A binding starts lowercase, so this is a
    /// misspelled or foreign variant, never a name to bind.
    #[error("`{name}` in a pattern names no variant or type")]
    PatternNameNotVariant {
        name: String,
        /// The value's enum, when it is one.
        enum_name: Option<String>,
        variants: Vec<String>,
        suggestion: Option<String>,
        /// `State.Gone`, `Fail.Gone`: the branches of the value's `T or E`
        /// that are enums with this variant, when more than one is.
        qualified: Vec<String>,
        span: Span,
    },

    /// `!(x is none)` on a plain optional, which `x?` spells.
    #[error("`!({shown} is none)` is spelled `{shown}?`")]
    NegatedAbsenceTest {
        shown: String,
        span: Span,
    },

    /// ER22: `else as e` after an `is` test that leaves nothing behind
    #[error("`else as {name}` has nothing to bind")]
    ElseBindingNotResult {
        name: String,
        span: Span,
    },

    /// struct.targets: an entry point with a signature the runtime can't
    /// call.
    #[error("`{name}` {problem}")]
    EntrySignature {
        name: String,
        problem: &'static str,
        span: Span,
    },

    /// A tuple destructure whose names don't match the tuple's length.
    #[error("{names} names for a `{tuple}`")]
    TupleArity {
        names: usize,
        tuple: Type,
        span: Span,
    },

    /// ctrl.ensure: `return`, or a `break`/`continue` leaving the loops
    /// opened inside it, in an `ensure` body or handler.
    #[error("`{what}` can't leave an `ensure` block")]
    ExitInEnsure {
        what: &'static str,
        span: Span,
    },

    /// ctrl.ranges: a range's bounds are numbers or chars.
    #[error("a range of `{ty}` doesn't count")]
    RangeNotCountable {
        ty: Type,
        span: Span,
    },

    /// A method with no `self` called on a value.
    #[error("`{method}` is a static method of `{ty}`, called on a value")]
    StaticCallOnValue {
        ty: String,
        method: String,
        span: Span,
    },

    /// A method that takes `self`, called on a type: `Meters.show()`,
    /// `T.show()`.
    #[error("`{method}` takes `self`, called on the type `{ty}`")]
    InstanceCallOnType {
        ty: String,
        method: String,
        span: Span,
    },

    /// A block-bodied closure whose last statement is a value, with no
    /// `return` for it: only `return` gives such a closure its result.
    #[error("a block-bodied closure's last value isn't returned")]
    ClosureTailNotReturned {
        found: Type,
        span: Span,
    },

    /// ctrl.flow/CF7: an `if` with no `else`, used for a value.
    #[error("an `if` without `else` has no value")]
    IfWithoutElseValue {
        found: Type,
        span: Span,
    },

    /// One match arm's pattern binding a name twice: `(a, a) => …`.
    #[error("`{name}` is bound twice")]
    RepeatedBinding {
        name: String,
        span: Span,
    },

    /// An `is` or `? as` test binds names nothing can read:
    /// `if a? as x || b?`, `!(s is Circle(r))`, `let ok = a? as v`.
    #[error("{} bound but nothing can read {}", quote_names(names), if names.len() == 1 { "it" } else { "them" })]
    BindingReachesNothing {
        names: Vec<String>,
        why: DeadBinding,
        span: Span,
    },

    /// type.primitives/L9: a literal pattern on a type built from literals.
    #[error("a literal can't be a pattern for `{ty}`")]
    LiteralPatternOnBuiltType {
        ty: String,
        span: Span,
    },

    /// The method is declared only in `extend` blocks whose header this
    /// receiver doesn't fit: `flatten` is on `Sequence<Sequence<U>>`, so a
    /// `Sequence<Vec<i64>>` doesn't have it.
    #[error("no method `{method}` on `{ty}`")]
    MethodNotForReceiver {
        ty: String,
        method: String,
        headers: Vec<String>,
        span: Span,
    },

    /// type.generics/GT7: more than one conformance's method takes the call.
    #[error("this `{method}` call fits more than one of `{ty}`'s conformances")]
    AmbiguousConformanceCall {
        ty: String,
        method: String,
        candidates: Vec<String>,
        span: Span,
    },

    /// type.generics/GT7: no conformance's method takes these arguments.
    #[error("no `{method}` on `{ty}` takes ({})", args.join(", "))]
    NoConformanceTakes {
        ty: String,
        method: String,
        args: Vec<String>,
        candidates: Vec<String>,
        span: Span,
    },

    /// type.primitives/L9: a `FromLiteral`
    /// conversion that isn't a `comptime func`.
    #[error("`{ty}.{method}` builds literals, so it has to be a `comptime func`")]
    LiteralConversionNotComptime {
        ty: String,
        method: String,
        span: Span,
    },

    /// A struct or variant literal that gives one field two values.
    #[error("field `{field}` of `{ty}` is given twice")]
    FieldGivenTwice {
        ty: String,
        field: String,
        span: Span,
    },

    /// A pattern names a variant the matched value can't be: `Size.Big`
    /// against a `Color`, or a `Color.Blue` that `Color` doesn't declare.
    /// `variants` is what the value's enum does declare, empty for a struct.
    #[error("pattern `{pattern}` can't match a `{scrutinee}`")]
    PatternVariantMismatch {
        pattern: String,
        scrutinee: Type,
        variants: Vec<String>,
        /// The pattern's qualifier is another type of the scrutinee's
        /// name; its shown name (`Mood` against a `libpkg.Mood`).
        namesake: Option<String>,
        span: Span,
    },

    /// ER23: `is TypeName as ...` requires the scrutinee to be a Result
    #[error("type pattern `{ty_name}` requires a Result scrutinee, found `{found}`")]
    TypePatternNotResult {
        ty_name: String,
        found: Type,
        span: Span,
    },


    /// E19/E21: a serialization annotation the compiler can't act on — the old
    /// `@skip` spelling, or `@rename` given something that isn't a string.
    #[error("`@{attr}` on field `{field}`: {problem}")]
    BadFieldAnnotation {
        attr: String,
        field: String,
        problem: String,
        fix: String,
        span: Span,
    },

    /// type.annotations/AN1-AN5: a user annotation declared or attached wrong —
    /// reserved name, bad field type, wrong target, unknown/missing/duplicate
    /// argument.
    #[error("annotation `{name}`: {problem}")]
    BadAnnotation {
        name: String,
        problem: String,
        fix: String,
        /// Which annotation rule this violates, in words. One shared reason
        /// can't cover "you can't construct one" and "that's not a type" —
        /// each site says why its own rule exists.
        why: &'static str,
        span: Span,
    },

    /// A bare `@validate` where `validate` is only reachable through a
    /// package binding: `import annpkg` binds the package, not its names.
    #[error("`@{name}` is not in scope — `{binding}` declares it")]
    UnimportedAnnotation {
        name: String,
        binding: String,
        span: Span,
    },

    /// PS2: package-level mutable state goes behind a sync box. A bare `const`
    /// collection is one instance every task can reach, so writing to it from
    /// two of them is a data race out of safe code.
    #[error("`{name}` is package-level state — writing to it needs a lock")]
    MutatePackageState {
        name: String,
        ty: String,
        span: Span,
    },

    /// `@allow(name)` or `@warn(name)` where nothing answers to `name` — a
    /// typo, or a rule id that doesn't exist. Silence here is indistinguishable
    /// from a warning correctly suppressed or correctly absent, so it's an error.
    #[error("`@{attr}({name})` names nothing")]
    UnknownAllowName {
        /// `allow` or `warn`.
        attr: &'static str,
        name: String,
        suggestion: Option<String>,
        span: Span,
    },

    /// `Vec<i64>()`: a runtime handle has no fields to build it from.
    #[error("`{ty}` can't be built from a literal")]
    HandleLiteral {
        ty: String,
        written_args: Vec<String>,
        has_new: bool,
        span: Span,
    },

    /// `i32(x)`: a primitive type's name called like a function.
    #[error("`{target}` is a type, not a function")]
    PrimitiveTypeCalled {
        target: Type,
        /// The argument's type, when it's settled.
        from: Option<Type>,
        conversion: FreeConversion,
        /// The argument as written, when it's a plain name.
        value: Option<String>,
        span: Span,
    },

    /// OPT2/ER2: legacy `Some(x)`/`Ok(x)`/`Err(x)` constructor — migration error
    #[error("`{name}(...)` isn't a constructor in Rask")]
    LegacyWrapperConstructor {
        name: String,
        span: Span,
    },

    /// OPT2/ER2: legacy `Ok`/`Err`/`Some`/`None` pattern — migration error.
    /// `Ok`/`Err`/`Some`/`None` are not pattern names in the no-wrapper spec.
    #[error("`{name}` is not a pattern — use the operator or type-pattern form")]
    LegacyWrapperPattern {
        name: String,
        /// True if the pattern had parens (e.g. `Ok(v)` vs bare `Ok`).
        with_binding: bool,
        span: Span,
    },

    /// type.primitives CV1–CV4, CH5, BL3: an `as` cast that isn't lossless
    /// widening. `class` selects the diagnostic + suggested conversion form.
    #[error("invalid `as` cast from {src_ty} to {dst_ty}")]
    InvalidCast {
        src_ty: Type,
        dst_ty: Type,
        /// Original target spelling (e.g. `usize`), for the suggested fix.
        target_name: String,
        class: InvalidCastClass,
        span: Span,
    },

    /// `as` to a target that is neither a number nor an interface object. There is
    /// no third meaning for `as`, and accepting one silently let
    /// `[1, 2, 3] as Vec<i64>` through as a pointer reinterpretation (#862).
    #[error("`as` doesn't convert to `{target_name}`")]
    AsCastNotConvertible {
        src_ty: Type,
        /// Original target spelling, for the message and the suggested fix.
        target_name: String,
        span: Span,
    },

    /// `x as i128` where `x: T`: `as` must be lossless for every type `T`
    /// may be (CV1), and `could_be` is one it isn't, or `None` when the
    /// bound doesn't even make `T` a number.
    #[error("`as {target_name}` on `{param}` can lose data")]
    TypeParamCast {
        param: String,
        could_be: Option<Type>,
        target_name: String,
        span: Span,
    },

    /// ctrl.comptime/CT40–CT44: the file `@embed_file` names couldn't be read:
    /// missing, outside the package, or over the size limit.
    #[error("can't embed `{path}`: {reason}")]
    EmbedFileUnreadable { path: String, reason: String, span: Span },

    /// `@embed_file` is a `string` or a `Vec<u8>`, and only the slot it fills
    /// says which. `found` is the slot's type when it has one of its own.
    #[error("`@embed_file` needs a `string` or `Vec<u8>` slot")]
    EmbedFileNeedsType { found: Option<Type>, span: Span },

    /// `@embed_file` into a `string` of a file that isn't UTF-8.
    #[error("`{path}` isn't UTF-8, so it can't be a `string`")]
    EmbedFileNotUtf8 { path: String, offset: usize, span: Span },

    /// type.primitives CV5–CV10: a conversion form applied to the wrong
    /// source/target kind (e.g. `floor` on an integer).
    #[error("invalid conversion: {message}")]
    InvalidConvert {
        message: String,
        span: Span,
    },

    /// An integer literal whose value doesn't fit the type it ended up with.
    /// Codegen would keep the low bits, so `let b: u8 = 300` printed 300 in
    /// the interpreter and 44 natively.
    /// `[x; n]` whose count isn't known at compile time. The length is part
    /// of the array's type, so a run-time count has no type to give it.
    #[error("the count of an array repeat isn't known at compile time")]
    ArrayRepeatCount { span: Span },

    /// A lane literal whose length isn't the vector's lane count.
    #[error("`{ty}` has a different number of lanes than the literal gives")]
    LaneCountMismatch { ty: Type, lanes: rask_types::ArrayLen, found: rask_types::ArrayLen, span: Span },

    /// A generic instance gives `Lanes<T, N>` a count that isn't a power of
    /// two from 2 to 64: `splat<f32, 3>`. Only the instance has the number.
    #[error("`{ty}` has {lanes} lanes, which no vector can have")]
    LaneCountInvalid { ty: Type, lanes: usize, span: Span },

    /// A generic instance gives `Lanes<T, N>` a lane type outside
    /// type.simd/T2: `splat<i128, 4>`, or a program's own `Numeric` struct.
    #[error("`{elem}` can't be a SIMD lane")]
    LaneTypeInvalid { ty: Type, elem: Type, span: Span },

    /// type.simd/LA1: `v[4]` on a four-lane vector.
    #[error("lane {index} of `{ty}`, which has {lanes} lanes")]
    LaneIndexOutOfRange { ty: Type, index: i128, lanes: usize, span: Span },

    #[error("`{ty}` is over the 64 KiB a value can take")]
    ValueTooLarge {
        ty: Type,
        /// The exact size, for an array; layout holds anything else at the cap.
        bytes: Option<u64>,
        span: Span,
    },

    #[error("integer literal {literal} is out of range for `{ty}`")]
    IntLiteralOutOfRange {
        /// The literal as written (already signed, with `-` folded in).
        literal: String,
        ty: Type,
        /// Inclusive bounds of `ty`, for the message.
        min: String,
        max: String,
        span: Span,
    },

    /// conc.sync/SH10: a field holds a `Shared` whose payload can hold the
    /// field's own type again, so two boxes can point at each other and
    /// neither refcount ever reaches zero. `path` is the chain of type names
    /// from the payload back to `owner`.
    #[error("`{owner}.{field}` is a `Shared` that can point back at `{owner}`")]
    SharedCycle {
        owner: String,
        field: String,
        payload: Type,
        path: Vec<String>,
        span: Span,
    },

    /// mem.resources/RC5: `clear`, `get` and the like on a `Vec`, `Map` or
    /// `Rack` whose elements must be consumed.
    #[error("`{method}` would lose a `{elem}` in a `{container}`")]
    LinearElementLost {
        container: String,
        method: String,
        elem: Type,
        kind: rask_ast::decl::ElementLoss,
        span: Span,
    },

    /// type.generics/OC1, OC2: a use of the `hash` or `compare` that the
    /// type's written `eq` cancelled.
    #[error("`{ty}` has no `{method}`: its written `eq` cancelled the derived one")]
    EqCancelled {
        ty: Type,
        /// `hash` or `compare`.
        method: &'static str,
        /// What wanted it, for the label: "`hash` is called here", "a Map key is hashed".
        wanted_by: String,
        eq_at: Span,
        /// The package that declares `ty`, when it isn't the one using it:
        /// only it can add the missing method (XC1).
        owner: Option<String>,
        span: Span,
    },

    /// type.generics/HA1, HA4: a Map key, or a Set value, has to be Hashable.
    #[error("`{key}` can't key a {container}")]
    UnhashableKey {
        key: Type,
        /// The type whose parameter is declared `Hashable`: `Map`, `Set`,
        /// `OrderedMap`, or one the program declares.
        container: String,
        /// Which way out to offer — the advice differs per kind of type.
        fix: KeyFix,
        span: Span,
    },

    /// mem.atomics/GA2: `Atomic<T>` needs a payload the hardware can treat as
    /// one word. The reason is carried so the message can say which rule the
    /// payload broke rather than restating the rule.
    #[error("`Atomic<{ty}>` — {reason}")]
    AtomicPayload {
        ty: Type,
        reason: String,
        span: Span,
    },

    /// mem.atomics/AT6: an order the operation has no use for. A load only
    /// reads, so it has no release half to apply; a store only writes, so it
    /// has no acquire half.
    #[error("a `{method}` can't be `{order}`")]
    AtomicOrderDoesNotFit {
        /// Declared `@acquires`: it only reads. Otherwise `@releases`.
        reads: bool,
        method: String,
        order: String,
        span: Span,
    },

    /// mem.atomics/GA3: a fetch the payload has no operation for. The
    /// payload fits the word (a two-`i32` struct is eight bytes), so
    /// `AtomicPayload` isn't the answer; what it lacks is `+`, or bits that
    /// every pattern of is a value. `bitwise` is the and/or/xor/nand family.
    #[error("`{method}` doesn't apply to an atomic {ty}")]
    AtomicFetchOnPayload {
        ty: Type,
        method: String,
        bitwise: bool,
        span: Span,
    },

    /// std.encoding/E16: `Encode`/`Decode` asked of a type whose declaration
    /// says no. Separate from NotSerializable: the fields are usually fine,
    /// which is why "mark the offending field" was the wrong advice.
    #[error("`{ty}` is marked `@{attr}`")]
    SerializationOptedOut {
        /// The type that refused.
        ty: String,
        /// `Encode` or `Decode`.
        interface_name: String,
        /// The annotation as written: `no_encode` or `no_decode`.
        attr: String,
        span: Span,
    },

    /// type.generics/XC3: a second `T implements Interface` for a pair that
    /// already has one. The set this used to be filed in absorbed the second
    /// declaration, so the last block parsed silently supplied the methods.
    #[error("`{ty}` already declares conformance to `{interface_name}`")]
    DuplicateConformance {
        /// The type both blocks extend.
        ty: String,
        /// The interface both blocks claim, base name only.
        interface_name: String,
        /// Where the first declaration is — the one that stays.
        first: Span,
        /// The duplicate, which is what the error points at.
        span: Span,
    },

    /// type.generics/XC1: one of the six auto-derived interfaces declared for a
    /// type by a package that doesn't own it. Four of them decide what happens
    /// to the type's data inside a container and two decide whether it goes on
    /// a wire at all — both are answers a type gets once, from its owner.
    #[error("`{interface_name}` for `{ty}` belongs to whoever declares `{ty}`")]
    ForeignCoreConformance {
        /// The type being extended, as messages name it (`libpkg.Cat`).
        ty: String,
        /// The same type as the block writes it, which is what the suggested
        /// `type MyVec = Vec<i64>` must say to name the same thing.
        written: String,
        /// Its bare name, for the suggested wrapper's name.
        type_name: String,
        /// The interface, spelled as the block writes it.
        interface_name: String,
        /// The package that declares the type. `None` is the standard library,
        /// which owns every builtin — that is what makes `Vec<i64> implements
        /// Hashable` in a program an error rather than a shrug.
        owner: Option<String>,
        /// The package the block is in. `None` is the program itself, in a
        /// build with no packages.
        here: Option<String>,
        /// `Encode`/`Decode`, which say *whether* the data serializes rather
        /// than how — a different message from the container four.
        encoding: bool,
        /// The `extend` header.
        span: Span,
        /// Where the type is declared. `None` for a builtin, which has no
        /// declaration in any source the program can be shown.
        declared_at: Option<Span>,
    },

    /// type.generics/XC3, cross-package half: the code here can see two
    /// packages' declarations of the same conformance, and needs one of them.
    /// Reported at the use rather than at either declaration — neither is wrong
    /// on its own, and a collision nobody uses costs nothing (XC4).
    #[error("two conformances of `{ty}` to `{interface_name}` are in scope")]
    AmbiguousConformance {
        ty: String,
        interface_name: String,
        /// Each declaring package and where its block is, in declaration order.
        sites: Vec<(String, Span)>,
        span: Span,
    },

    /// ctrl.comptime/CT53: `value.(expr)` is rewritten to a direct field access
    /// while compiling, so the name has to be one the compiler knows. A runtime
    /// string has nothing to rewrite to.
    #[error("the field name in `value.(…)` isn't known at compile time")]
    DynamicFieldNameNotComptime {
        span: Span,
    },

    /// std.reflect/R1: `has<A>()`, `get<A>()` and `is<T>()` on a reflect item
    /// are answered while a `comptime for` unrolls, so the item has to be that
    /// loop's binding.
    #[error("`{method}` on a `{info}` only answers inside a `comptime for` over it")]
    ReflectItemNotUnrolled {
        info: &'static str,
        method: String,
        span: Span,
    },

    /// ctrl.comptime: inside a `comptime for`, a `comptime if` is decided per
    /// item while the loop unrolls, so its condition can read the item, module
    /// consts, literals and `reflect` answers, not a value the program only
    /// has at run time.
    #[error("a `comptime if` can't read `{name}`: its value is only known at run time")]
    ComptimeIfReadsRuntime {
        name: String,
        span: Span,
    },

    /// std.collections/V1 (#310): an index expression `c[i]` whose index type
    /// doesn't match what the container accepts.
    #[error("cannot index {container} with {found}")]
    IndexTypeMismatch {
        /// The container being indexed (for the message).
        container: Type,
        /// The index expression's type.
        found: Type,
        /// What the container actually accepts.
        kind: IndexErrorKind,
        span: Span,
    },

    /// std.collections (#901): a length-changing method called on `[T; N]`.
    /// The length is part of the type, so there is nowhere for the element to
    /// go — and the `Vec` method table used to answer these calls anyway.
    #[error("`{method}` doesn't exist on a fixed array")]
    FixedArrayGrowth {
        /// The method that was called — named in the message and the fix.
        method: String,
        /// The receiver's type, so the message can print its length.
        array: Type,
        span: Span,
    },

    /// mem.resources/RC6: a fixed array whose elements must be consumed.
    /// Nothing takes an element out of an array, so it could only be
    /// dropped whole, along with what it holds.
    #[error("`{array}` holds values that must be consumed")]
    ResourceArray {
        array: Type,
        /// The type written, when the array is inside it (`Pair<Conn>`).
        within: Option<Type>,
        span: Span,
    },
}

/// What would have kept a `@temporary` value (type.temporary/TM2).
#[derive(Debug, Clone, PartialEq)]
pub enum KeptBy {
    /// `let`/`mut name = …`.
    Binding(String),
    /// A field of a type that isn't itself temporary.
    Field { owner: String, field: String },
    /// A container that stores its elements: `Vec<StringSlice>`.
    Element(String),
}

/// What went wrong at an index site — drives the E0819 diagnostic.
#[derive(Debug, Clone, PartialEq)]
pub enum IndexErrorKind {
    /// Vec/array/slice/string are position-indexed: the index must be an integer.
    ExpectedInteger,
    /// `Map<K, V>` is indexed by `K` (carried).
    ExpectedKey(Type),
    /// A range was used to slice a container that isn't sliceable (a Map).
    NotSliceable,
    /// A `Sequence<T>` was indexed. It holds no elements — SEQ38/SEQ39 —
    /// so there is no position to read.
    NotPositioned,
    /// A `Rack<T>` was indexed. A rack's nodes are reached through their links
    /// (`h.field`), not by position or by link: `rack[h]` is the pool-and-handle
    /// style a rack is set against (mem.racks).
    NotIndexed,
    /// A range indexed something indexable that isn't a run of elements (a
    /// SIMD vector, a raw pointer): only a Vec, a fixed array, a `[T]` or a
    /// string can be cut (type.arrays/AR1).
    NotCuttable,
    /// A type with no `[…]` at all: a struct, an enum, a scalar, or a
    /// nominal type, which inherits nothing from its underlying type
    /// (type.aliases/T10). Carries the nominal type's underlying type, if
    /// it is one, so the fix can point at `.value`.
    NoIndex { underlying: Option<Type> },
}

/// Where an interface requirement came from — drives the advice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterfaceBoundContext {
    /// A value boxed as `any Interface`, by `as` or by filling a slot of that
    /// type. The box needs a vtable, so the concrete type has to have the
    /// methods.
    Boxing,
    /// `f<T: Interface>(…)` at a call site — the type argument doesn't qualify.
    GenericBound,
    /// The same, for a type argument nobody can declare a conformance on — a
    /// primitive, an optional, a result, a tuple. Suggesting `T implements I`
    /// there names a block that can't be written.
    BuiltinTypeBound,
    /// `T implements Interface { … }` — the block claims a conformance it doesn't
    /// deliver.
    ConformanceHeader,
    /// A bound on one of the numeric interfaces (NT1–NT3). These are sets of
    /// primitive types rather than method lists, so "implement it" is not
    /// advice anyone can act on.
    NumericBound,
    /// `T: Copy` — the copy rule, not a method list, so there is nothing to
    /// implement either.
    CopyBound,
    /// `struct Holder<T: Named>` instantiated with a `T` that isn't — by a
    /// literal, a variant or a written type. No call is involved, so "the type
    /// argument at the call" named nothing the author wrote (#1462).
    /// `declarable` is false where no conformance block can be written.
    TypeParamBound { declarable: bool },
    /// The type that falls short is a type parameter of the body itself:
    /// `func fill<K>(…)` building a `Map<K, i64>`. Nothing can be passed or
    /// declared; the parameter needs the bound written where it is declared.
    /// `where_ok` is false for a struct's or enum's parameter, whose bound
    /// is only written inline.
    ParamLacksBound { where_ok: bool },
    /// `type Fh = Handle implements Cloneable` over a `Handle` that isn't:
    /// the clause runs the wrapped type's methods, so it has to have them.
    NewtypeInherits { newtype: String },
}

/// Why an `as` cast is rejected — drives the diagnostic and suggested fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidCastClass {
    /// CV2: narrowing int→int (target range smaller).
    Narrowing,
    /// CV3: same-width sign reinterpretation (i32→u32).
    SignReinterpret,
    /// CV4: float→int via `as`.
    FloatToInt,
    /// CV4-adjacent: float→float narrowing (f64→f32).
    FloatNarrowing,
    /// CV1: integer→float where the float can't hold every source value.
    IntToFloat,
    /// CH5: integer→char via `as`.
    IntToChar,
    /// BL3: any conversion involving bool.
    Bool,
    /// Fallback: char/other lossy conversion with no obvious form.
    Other,
}

/// Where a miscounted generic was written, for `TypeError::TypeArgCount`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeArgSite {
    /// A bound or conformance header: the arguments are substituted through
    /// the interface's signatures.
    Interface,
    /// A variant naming its enum, where writing none also works: the payload
    /// decides.
    Variant,
    /// Anywhere else a type is written: a parameter, field, annotation, cast,
    /// struct literal.
    Type,
}

impl TypeError {
    /// Place an error from type resolution. A `TypeExpr` carries no position,
    /// so `resolve_type_expr` builds its errors without one and whoever knows
    /// where the type was written puts it there.
    pub fn at(self, span: Span) -> Self {
        match self {
            TypeError::GenericError(msg, _) => TypeError::GenericError(msg, span),
            TypeError::NoSuchInterface { interface_name, known, .. } => {
                TypeError::NoSuchInterface { interface_name, known, span }
            }
            TypeError::TypeArgCount { name, params, expected, found, site, .. } => {
                TypeError::TypeArgCount { name, params, expected, found, site, span }
            }
            TypeError::ValueTooLarge { ty, bytes, .. } => TypeError::ValueTooLarge { ty, bytes, span },
            TypeError::DuplicateSumVariant { ty, variant, .. } => {
                TypeError::DuplicateSumVariant { ty, variant, span }
            }
            other => other,
        }
    }

    /// Rewrite every type this error carries.
    ///
    /// Diagnostics print a `Type`, and `Type::Named(id)` carries no name — the
    /// name lives in the checker's type table. Doing that lookup at each of the
    /// 126 places an error gets built is discipline nobody keeps, and nobody did:
    /// the error side of a `T or E` printed as an internal id in at least three
    /// unrelated messages (#646). One walk, applied once on the way out of the
    /// checker, covers every site — including the ones not written yet.
    ///
    /// Deliberately exhaustive with no catch-all. A new variant that carries a
    /// type won't compile until it's listed here, which is the only thing that
    /// keeps this from drifting back.
    pub(crate) fn map_types(&mut self, f: &dyn Fn(&Type) -> Type) {
        use TypeError::*;
        match self {
            DiscardCopyType { ty, .. }
            | GuardPicksBranch { ty, .. }
            | DiscardResourceType { ty, .. }
            | ErrorInterfaceMissing { ty, .. }
            | InfiniteType { ty, .. }
            | IntLiteralOutOfRange { ty, .. }
            | ConstantOverflow { ty, .. }
            | ValueTooLarge { ty, .. }
            | NoSuchField { ty, .. }
            | NoSuchMethod { ty, .. }
            | NotCallable { ty, .. }
            | ResultNotDisjoint { ty, .. }
            | UnionOwningMember { ty, .. }
            | VariadicArg { ty, .. } => *ty = f(ty),

            FixedArrayGrowth { array, .. } => *array = f(array),
            InCopy { with, inner, .. } => {
                for (_, t) in with.iter_mut() {
                    *t = f(t);
                }
                inner.map_types(f);
            }
            GrowingRecursion { from, to, .. } => {
                *from = f(from);
                *to = f(to);
            }
            ResourceArray { array, within, .. } => {
                *array = f(array);
                if let Some(w) = within {
                    *w = f(w);
                }
            }

            IncomparableOperands { left, right, .. } => {
                *left = f(left);
                *right = f(right);
            }

            LoopItemMismatch { yields, used_as, .. } => {
                *yields = f(yields);
                *used_as = f(used_as);
            }

            AtomicPayload { ty, .. } => *ty = f(ty),
            AtomicFetchOnPayload { ty, .. } => *ty = f(ty),

            CatchOnOptional { found, .. }
            | CoalesceOnNonOptional { found, .. }
            | CoalesceOnResult { found, .. }
            | ForceUnwrapOnNonOptional { found, .. }
            | NotIterable { found, .. }
            | ForMutateReadOnlySource { found, .. }
            | ForMutateOverRack { found, .. }
            | NotOnOptional { found, .. }
            | DerefOptionalPointer { found, .. }
            | PresenceTestOnResult { found, .. }
            | TakeOnNonOptional { found, .. }
            | TryOnFlatShape { found, .. }
            | TryOnNonResult { found, .. }
            | TypePatternNotResult { found, .. } => *found = f(found),

            TryAbsenceIntoResult { return_ty, .. }
            | TryErrorIntoOptional { return_ty, .. }
            | TryInNonPropagatingContext { return_ty, .. } => *return_ty = f(return_ty),

            WrapperMethodCut { receiver, .. }
            | WrapperFieldCut { receiver, .. } => *receiver = f(receiver),

            MissingReturn { expected_type, .. } => *expected_type = f(expected_type),

            PatternVariantMismatch { scrutinee, .. } => *scrutinee = f(scrutinee),
            StructPatternOnBranch { scrutinee, .. } => *scrutinee = f(scrutinee),
            TupleArity { tuple, .. } => *tuple = f(tuple),
            RangeNotCountable { ty, .. } => *ty = f(ty),
            ConstantPatternType { ty, .. } => *ty = f(ty),
            IfWithoutElseValue { found, .. } => *found = f(found),
            ClosureTailNotReturned { found, .. } => *found = f(found),

            LinearElementLost { elem, .. } => *elem = f(elem),
            SharedCycle { payload, .. } => *payload = f(payload),
            RackNodeNotStruct { node, .. } => *node = f(node),
            OwnedLoopOverLinear { container, .. } => *container = f(container),
            TransmuteNeedsTarget { from, .. } => *from = f(from),
            LaneCountMismatch { ty, .. } | LaneCountInvalid { ty, .. } | LaneIndexOutOfRange { ty, .. } => *ty = f(ty),
            LaneTypeInvalid { ty, elem, .. } => {
                *ty = f(ty);
                *elem = f(elem);
            }
            TransmuteSizeMismatch { from, to, .. } => {
                *from = f(from);
                *to = f(to);
            }
            UnhashableKey { key, .. } => *key = f(key),
            EqCancelled { ty, .. } => *ty = f(ty),
            NoEquality { ty, part, .. } => {
                *ty = f(ty);
                *part = f(part);
            }

            DuplicateSumVariant { ty, variant, .. } => {
                *ty = f(ty);
                *variant = f(variant);
            }

            IndexTypeMismatch { container, found, kind, .. } => {
                *container = f(container);
                *found = f(found);
                match kind {
                    IndexErrorKind::ExpectedKey(k) | IndexErrorKind::NoIndex { underlying: Some(k) } => *k = f(k),
                    _ => {}
                }
            }

            EmbedFileNeedsType { found: Some(ty), .. } => *ty = f(ty),
            InvalidCast { src_ty, dst_ty, .. } => {
                *src_ty = f(src_ty);
                *dst_ty = f(dst_ty);
            }

            AsCastNotConvertible { src_ty, .. } => {
                *src_ty = f(src_ty);
            }

            Mismatch { expected, found, .. } | FnParamModeMismatch { expected, found, .. } => {
                *expected = f(expected);
                *found = f(found);
            }

            PointeeMismatch { from, to, .. } => {
                *from = f(from);
                *to = f(to);
            }
            NarrowingNeedsPolicy { from, to, .. } => {
                *from = f(from);
                *to = f(to);
            }
            ErrorUnionNarrowing { from, to, extra, .. } => {
                *from = f(from);
                *to = f(to);
                *extra = f(extra);
            }

            MixedSignednessArithmetic { left, right, .. } => {
                *left = f(left);
                *right = f(right);
            }

            IntFloatArithmetic { left, right, .. } => {
                *left = f(left);
                *right = f(right);
            }

            NoAutoWrapOutsideReturn { value, target, .. } => {
                *value = f(value);
                *target = f(target);
            }

            NominalMismatch { expected, found, .. } => {
                *expected = f(expected);
                *found = f(found);
            }

            ResultNotDisjointAtInstantiation { arg, other, .. } => {
                *arg = f(arg);
                *other = f(other);
            }

            // Carry no types.
            DynamicFieldNameNotComptime { .. }
            | GuardElseMustDiverge { .. }
            | GuardNeverFails { .. }
            | ReflectItemNotUnrolled { .. }
            | ComptimeIfReadsRuntime { .. }
            | DuplicateConformance { .. }
            | ForeignCoreConformance { .. }
            | AmbiguousConformance { .. }
            | SerializationOptedOut { .. }
            | UnresolvedType { .. }
            | UnsettledInstance { .. }
            | ArityMismatch { .. }
            | ArgPlacement { .. }
            | StructPatternByPosition { .. }
            | ArgumentChangedLater { .. }
            | UnimplementedStdlibMethod { .. }
            | NoSuchModuleFunction { .. }
            | NoSuchModuleMember { .. }
            | PrivateModuleFunction { .. }
            | NotDisplayable { .. }
            | NotDisplayableInInstance { .. }
            | UnboundedTypeParamMethod { .. }
            | UnknownTypeName { .. }
            | UnknownCScalar { .. }
            | SingleLetterTypeName { .. }
            | LowercaseTypeName { .. }
            | TryErrorMismatch { .. }
            | AmbiguousErrorWrap { .. }
            | TryOutsideFunction { .. }
            | TakeOnImmutablePlace { .. }
            | GenericError(..)
            | AliasingViolation { .. }
            | MutateReadOnlyParam { .. }
            | ReplaceLentInterface { .. }
            | MutateConst { .. }
            | StrategyAsContainer { .. }
            | SharedAccessClosure { .. }
            | SharedStrategyMismatch { .. }
            | NonOptionalLink { .. }
            | OpaqueByValue { .. }
            | RecursiveTypeHasNoSize { .. }
            | LinkNotOrderable { .. }
            | CollectionNotOrderable { .. }
            | TakeSelfThroughLink { .. }
            | MutateWithBinding { .. }
            | MutateBoundName { .. }
            | MutateThroughChain { .. }
            | WriteThroughForce { .. }
            | StringIsImmutable { .. }
            | StringNewRemoved { .. }
            | TemporaryKept { .. }
            | ReadsAsNoField { .. }
            | ReadsAsWrite { .. }
            | WithGuardEscapes { .. }
            | BareSharedWith { .. }
            | StagedOnLocal { .. }
            | StagedNotCloneable { .. }
            | StagedOutsideWith { .. }
            | TornLockUpdate { .. }
            | UnreachableCode { .. }
            | UnreachableArm { .. }

            | NoAllocViolation { .. }
            | UnexpectedAnnotation { .. }
            | MissingDeletingMarker { .. }
            | MissingMutateMarker { .. }
            | OverlappingArgumentBorrow { .. }
            | CopiesTooBig { .. }
            | CopiesFieldMoves { .. }
            | CopiesResource { .. }
            | KeepsLentItems { .. }
            | ZipOfLentItems { .. }
            | RepeatNotCopy { .. }
            | OwningStoreThroughPointer { .. }
            | PointeeReadMoves { .. }
            | CCallbackCaptures { .. }
            | ClosureCrossesToC { .. }
            | OverAlignedCArgument { .. }
            | WithNeedsElementOrBox { .. }
            | WithOverCall { .. }
            | UnsafeRequired { .. }
            | UnsafeWithoutContract { .. }
            | LayoutAttribute { .. }
            | InterfaceObjectSelfMethod { .. }
            | NoEquality { .. }
            | MethodlessBox { .. }
            | InterfaceObjectGenericMethod { .. }
            | ErrorInterfaceMember { .. }
            | InterfaceCalled { .. }
            | ExpectTextMisuse { .. }
            | MatchNeedsWildcard { .. }
            | BreakValueFromStatementLoop { .. }
            | ComptimeFieldNameNotString { .. }
            | InterfaceNotSatisfied { .. }
            | NoSuchInterface { .. }
            | ConformanceSignatureMismatch { .. }
            | DebugSignatureMismatch { .. }
            | CloneSignatureMismatch { .. }
            | OverlappingInterfaceConformance { .. }
            | MethodOutsideInterface { .. }
            | StaticCallOnInterface { .. }
            | DuplicateMethod { .. }
            | BinaryMethodClash { .. }
            | BuiltinMethodClash { .. }
            | TypeArgCount { .. }
            | TypeArgKind { .. }
            | MissingAssocType { .. }
            | UnknownAssocType { .. }
            | InherentMethodOnPrimitive { .. }
            | BlockOnLanes { .. }
            | NoOperatorConformance { .. }
            | AmbiguousLiteralOperand { .. }
            | NotSerializable { .. }
            | ExcludedFieldNeedsDefault { .. }
            | BadCustomWire { .. }
            | EncodeSkipsDecode { .. }
            | StringAddForbidden { .. }
            | PublicDuckInterface { .. }
            | ResourceInterfaceWithoutTake { .. }
            | PublicInferredError { .. }
            | NonExhaustiveMatch { .. }
            | LetPatternCanFail { .. }
            | UndefinedName { .. }
            | FieldPatternExactType { .. }
            | NameNotBoundByTypePattern { .. }
            | TypeNameAsValue { .. }
            | ConstantOverflow { .. }
            | EmptyRangePattern { .. }
            | FormatSpecNeedsNumber { .. }
            | UnknownContext { .. }
            | CyclicTypeAlias { .. }
            | CallableFieldNotAMethod { .. }
            | TakeOnCopyType { .. }
            | ArrayViewWrite { .. }
            | RepointArrayView { .. }
            | WithCutSourceUsed { .. }
            | FieldMethodCollision { .. }
            | FieldNotVisible { .. }
            | MethodNotVisible { .. }
            | MissingFields { .. }
            | UnionMemberCount { .. }
            | NotCCallable { .. }
            | AddressOfValue { .. }
            | CMacroCall { .. }
            | TypeCalledAsFunction { .. }
            | PublicMissingAnnotation { .. }
            | NoReturnFinishes { .. }
            | NoReturnReturns { .. }
            | ValueFromTest { .. }
            | ZeroStep { .. }
            | StepDirectionMismatch { .. }
            | UnusedResult { .. }
            | BareSyncAccess { .. }
            | NotAPlace { .. }
            | CloneLinear { .. }
            | CloneNewtypePart { .. }
            | InterfaceCloneOtherBox { .. }
            | CloneHandle { .. }
            | CloneMissing { .. }
            | TakeFromSharedBox { .. }
            | MultipleSyncAccesses { .. }
            | BadFieldAnnotation { .. }
            | BadAnnotation { .. }
            | UnimportedAnnotation { .. }
            | UnknownAllowName { .. }
            | MutatePackageState { .. }
            | MixedDiscriminants { .. }
            | DiscriminantWithPayload { .. }
            | DuplicateDiscriminant { .. }
            | TagOnUnnamedPayload { .. }
            | TagCollidesWithField { .. }
            | ElseBindingNotResult { .. }
            | TypeTestOnOptional { .. }
            | PatternNameNotVariant { .. }
            | ConstantPatternType { .. }
            | PatternHidesConstant { .. }
            | ValueTestWithIs { .. }
            | NegatedAbsenceTest { .. }
            | TryInEnsure { .. }
            | TryInUnwrapMessage { .. }
            | LegacyWrapperConstructor { .. }
            | PrimitiveTypeCalled { .. }
            | HandleLiteral { .. }
            | LegacyWrapperPattern { .. }
            | InvalidConvert { .. }
            | TypeParamCast { .. }
            | EmbedFileUnreadable { .. }
            | EmbedFileNeedsType { found: None, .. }
            | EmbedFileNotUtf8 { .. }
            | ArrayRepeatCount { .. }
            | AtomicOrderDoesNotFit { .. }
            | FieldGivenTwice { .. }
            | LiteralConversionNotComptime { .. }
            | NoConformanceTakes { .. }
            | AmbiguousConformanceCall { .. }
            | MethodNotForReceiver { .. }
            | LiteralPatternOnBuiltType { .. }
            | EntrySignature { .. }
            | ExitInEnsure { .. }
            | StaticCallOnValue { .. }
            | InstanceCallOnType { .. }
            | RepeatedBinding { .. }
            | BindingReachesNothing { .. } => {}
        }
    }
}

/// What's wrong with a call's labels.
#[derive(Debug, Clone, PartialEq)]
pub enum ArgProblem {
    /// A label no parameter has.
    UnknownLabel(String),
    /// A label for a parameter another argument already fills.
    Repeated(String),
    /// An unlabeled argument after a labeled one.
    PositionalAfterLabel,
    /// A label on a callee whose parameters have no names.
    NoNames(String),
    /// Labels that place fine, on a kind of call the checker matches by
    /// position only. A compiler gap, reported rather than miscompiled.
    NotReordered,
}

/// Where a type that holds itself does so: in a field or variant payload, or
/// as the type a nominal `type X = …` wraps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldsItself {
    Field,
    Wraps,
}

/// Why a test's binding reaches nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadBinding {
    /// One side of `||`: when the other side held, the name has no value.
    EitherSideOfOr,
    /// Under `!`: the code that runs is the code where the test failed.
    UnderNot,
    /// Not in an `if`/`while` condition or match guard, or last in an `&&`
    /// chain nothing follows.
    NotACondition,
}

/// "`a` is" / "`a` and `b` are" / "`a`, `b` and `c` are".
fn quote_names(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    match quoted.as_slice() {
        [one] => format!("{one} is"),
        [init @ .., last] => format!("{} and {last} are", init.join(", ")),
        [] => "a name is".to_string(),
    }
}

/// What grows in a call a function checked per call makes to itself.
#[derive(Debug, Clone, PartialEq)]
pub enum Growing {
    /// A parameter without a written type.
    Param(String),
    /// A type argument of the method's receiver, by the block's name for it.
    Receiver(String),
}

/// How a program tried to write through a `[T]` (type.arrays).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayViewWriteKind {
    /// `s[i] = v`, or a write into an element's field.
    Assign,
    /// `for mutate x in s`.
    ForMutate,
    /// `with s[i] as e { … }`, which writes `e` back at the end.
    With,
    /// `func f(take s: [T])`.
    TakeParam,
}

/// What a `for` loop was handed instead of something it can walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotIterableShape {
    /// A plain value, a number or a program's own type.
    Value,
    /// A channel end: asked for its next value, not walked.
    ChannelEnd,
    /// A `Heap<C>`: the loop walks the payload, named with `*`. `source`
    /// is the loop's source as written (`hp`, `b.h`), when it's a path.
    Heap { source: Option<String> },
    /// A generic function's type parameter: whatever it stands for, the
    /// body can only walk a collection it was handed as one. `source` as
    /// for `Heap`.
    TypeParam { source: Option<String> },
}
