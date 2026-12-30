<!-- id: type.generics -->
<!-- status: decided -->
<!-- summary: Nominal interface conformance via extend...with, operator-to-method expansion, verified clone/equal/comparable, code specialization per type -->
<!-- depends: types/structs.md, types/enums.md, types/interfaces.md -->
<!-- implemented-by: compiler/crates/rask-check/ -->

# Generics and Interfaces

Interface conformance is declared — `Type implements Interface` says the type satisfies the interface, and the compiler checks the signatures against the declaration. `duck interface` opts individual interfaces into shape-matching, but only inside a package: a duck interface can never be `public`, and the tooling keeps reminding you it's a sketch (DT1–DT4). Operators like `a + b` expand to method calls. The compiler generates specialized code for each concrete type you use (this is called *monomorphization*). For mixed-type collections, opt into runtime dispatch with `any Interface`.

## Core Principles

| Rule | Description |
|------|-------------|
| **G1: Declared conformance** | A type satisfies an interface through a declared `Type implements Interface` block, checked against the interface's signatures. `duck interface` opts an interface into shape-matching (no declaration needed) within its own package — see DT1–DT4. The four core interfaces (Equal, Hashable, Comparable, Cloneable) are auto-derived for eligible types — compiler-provided conformance, overridable per EQ2/HA2/CO2 and subject to OC1. `Debug` (all types), `Encode`/`Decode` (markers), and `Error` (enums, `type.errors/ER6`) are also auto-derived. `Decode` is withheld from a type with a `private` field and no default for it, since a decoder never fills a private field (`std.encoding/E13a`). A type that protects an invariant writes `T implements Decode { func decode(wire: W) -> Self or E { … } }`, which every decoder then calls wherever the type appears (`std.encoding/E12b`) and which builds the whole value. `Encode` is withheld from a type with its own `decode`, for the matching reason: the fields a derived one writes aren't what `decode` reads (`std.encoding/E12e`). `T implements Encode { func encode(self) -> W { … } }` writes it as `W` wherever the type appears (`std.encoding/E12d`), and `@no_encode` says it isn't written. An empty `T implements Encode { }` on such a type is an error, since it writes the fields. Of those, the four plus `Encode`/`Decode` may be overridden only by the package that declares the type (XC1) |
| **G1a: `Copy` bound** | `T: Copy` holds where a value of `T` copies (`mem.value/VS1`): a primitive, `string`, a payload-free enum, a struct or enum declared `@copies`, or an optional of one of these. A tuple or a fixed array never satisfies it. Nothing to implement, so no conformance block. In the body a `T` copies, so a borrowed `value: T` can be stored or handed to a `take` parameter without `take` on the parameter. Without the bound a `T` is assumed to move |
| **G1b: Copy-ness checked per call** | A `@copies` generic type whose fields copy in the body (each type parameter in them is bounded `Copy` or `Numeric`), an optional of one, or a `Lanes<T, N>`, copies in the body as written, and satisfies a `Copy` bound there. The body is checked again for each type it is called with. Where a call makes it a type that moves (`mem.value/CP5`, `type.simd/T6`: `Pair<i128>` is 32 bytes), any error that move causes is an error at that call, naming the type and pointing at the line in the body: a use after it was handed on, giving away a borrowed one, a task carrying a borrowed one, handing on an element a container still holds. A method of such a type (G6a) is checked the same way. No bound says "fits in 16 bytes", so this is what lets a generic math type be `@copies` and still be used twice in generic code. A type that moves at every argument (no `@copies`, or a field that moves) moves in the body too |
| **G2: Checked at use site** | The compiler verifies interface matching when you call a generic function, not when you define it |
| **G3: Untyped private parameters** | A non-public function may omit parameter types; it is checked once per set of argument types it's called with. See [Gradual Constraints](gradual-constraints.md) |
| **G4: Operator expansion** | `a + b` becomes `a.add(b)` before interface checking |
| **G5: Verified clone** | Compiler ensures clone produces deep copy; an owning pointer lives in a `@resource`, which has none (`mem.unsafe/UT4`) |
| **G6: Code specialization** | Each `<T>` usage generates specialized code (monomorphization) — fast calls, but increases binary size |
| **G6a: Methods specialize with their type** | A method declared in `extend One<A>` is specialized per receiver instantiation, same as a generic function: `One<i64>.get()` and `One<Big>.get()` are two bodies. That's what lets each instantiation have a layout that fits its type argument — a struct or tuple argument *is* its bytes, so one shared body couldn't take both an 8-byte and a 24-byte `self`. A method with its own parameters specializes on the receiver's arguments and then its own |
| **G7: Runtime polymorphism opt-in** | `any Interface` for heterogeneous collections; dispatch through function pointer table (vtable) |

## Interface Definition

| Rule | Description |
|------|-------------|
| **TD1: Module-scoped** | Interfaces must be module-scoped |
| **TD2: Default methods** | Interfaces may contain default implementations |
| **TD3: Composition** | Interfaces may compose using `:` syntax |
| **TD4: Members** | An interface body holds methods and associated types (`type Out`). Anything else — a `const`, a nested `struct` — is an error at the line that wrote it |

| Interface Form | Meaning |
|------------|---------|
| `interface Comparable` | Nominal (default) — types conform via `Type implements Comparable` |
| `duck interface Frobber` | Shape-matched — any type with the right methods satisfies it, no declaration. Package-internal: never `public` (DT1), and flagged as a sketch by lint (DT3) |
| `interface Hashable: Equal` | Composition (requires all methods from Equal plus Hashable's own) |

```rask
interface Name {
    func method_name(self, params...) -> ReturnType
    func another_method(self) -> OtherType

    // Default implementation (optional)
    func helper(self) -> bool {
        self.another_method() != OtherType.empty()
    }
}
```

Nominal is the default because conformance is a semantic claim, not just a shape: `compare()` existing doesn't make it a total order. The declaration states intent, gives the compiler a place to check signatures, and gives readers and tools a place to look.

## Interface Type Parameters

An interface can take type parameters, and the conformance says what they are:

```rask
interface Scale<Rhs> {
    func scale(self, k: Rhs) -> Self
}

Meters implements Scale<f64> {
    func scale(self, k: f64) -> Meters {
        return Meters(v: self.v * k)
    }
}
```

The header binds `Rhs` to `f64`, so what the conformance owes is `scale(self, k: f64) -> Meters` — `Self` and `Rhs` are both substituted before the signature is checked.

| Rule | Description |
|------|-------------|
| **GT1: Parameters on the declaration** | `interface Scale<Rhs>` — one or two parameters, the same cap generic types carry. `Self` is always in scope and is not one of them |
| **GT2: The header applies them** | `T implements Scale<f64>` substitutes through every required signature. A header that gives the wrong number of arguments is an error naming the interface's arity |
| **GT3: The applied interface is the conformance** | `Mul<f64>` and `Mul<Meters>` are different conformances of one interface, each with its own signatures and its own associated types (`type.associated-types/AT8`). A bare `T: Mul` bound means the defaulted instantiation, not "some instantiation". Both of them on one type is fine: GT7 says which a call reaches |
| **GT4: Declared defaults** | `interface Mul<Rhs = Self>` lets `Mul` be written bare and mean `Mul<Self>`. Without a default the argument is required, in a bound and in a conformance header alike |
| **GT5: Bounds on the parameter** | `interface Scale<Rhs: Numeric>` is checked where the conformance names its argument, the same as a bound on a generic struct's parameter |
| **GT7: Arguments pick the conformance** | A type may conform to one generic interface more than once, and each conformance keeps its own methods. A call picks by its argument types: `report.render(Html(…))` reaches `Render<Html>`'s `render`, `Fixed.from_literal(0.5)` reaches `FromLiteral<f64>`'s. An argument converts the way it would in any call (an integer literal into an `f64`, a value into its `T?`). An unsuffixed literal tries a primitive of its own kind first, then for an integer a float, then a type built from literals; an integer only reaches integer types that hold it (`300` isn't a `u8`), and a tie goes to the literal's own default (`2` against `Scale<i32>` and `Scale<i64>` is the `i32`, against `f32` and `f64` the `f64`). A tie with no default on offer is E0973. A bound names the conformance itself: `T: Render<Html>` calls that one. No conformance taking the arguments is E0972; more than one is E0973 (`s.feed(none)` against `Feed<Html>` and `Feed<Json>`), with the fix being to give the argument a type of its own. This is the operator rule (`type.operator-resolution/OR1`) for every generic interface, and the only place one name has several bodies: free functions and inherent methods still have one each |

Associated types are the other half of this: a parameter is what the *conformance* chooses, an associated type is what the conformance *reports*. See [associated-types.md](associated-types.md).

## Duck Interfaces Are Package-Internal

`duck interface` is a sketching tool, and the compiler treats it as one. It is not a lighter-weight way to write an interface — it's a placeholder for a contract you haven't decided on yet, and it can't leave the package it was sketched in.

| Rule | Description |
|------|-------------|
| **DT1: Never public** | `public duck interface` is a compile error. A duck interface also may not appear in any public signature — not as a bound, not as `any Interface`, not in a public type alias, and not in a `public extend ... with` header (TV2 already caps that). A duck interface's methods may still be `public` on the types that match it; the *interface* is what stays package-internal |
| **DT2: Reported at publish** | `rask publish` reports duck interfaces the package declares, as a warning with a count (`struct.build/PB8`). Not a gate — DT1 already means they can't reach a consumer, so there's nothing for a release check to protect |
| **DT3: Flagged by lint** | `rask lint` warns on every `duck interface` declaration and names the harden step (`tool.lint/I3`). Suppressible with `@allow(idiom/duck-interface)` when the sketch is deliberate |
| **DT4: Hardening is mechanical** | Deleting the `duck` keyword turns it nominal. The compiler already knows every type matching by shape, so it lists them and a quick-fix inserts the `Type implements Interface {}` declarations. Nothing else about the interface changes |

Declare an interface duck while sketching: no conformance declarations, methods move freely between types, nothing to keep in sync. Declaring conformance to a duck interface anyway is legal and harmless — documentation plus a signature check at the declaration instead of the use site. The stdlib ships zero duck interfaces.

DT1 is the rule that carries the weight, and the reason is versioning. Structural conformance across a package boundary is a trap: adding a public method to your type could silently make it satisfy a duck interface in a package you've never read, and removing one could break code you've never seen. Neither shows up in your diff, and neither is something semver can describe. Keeping the interface package-internal means every type that matches it is a type the same author owns, so a shape change and its consequences land in the same review.

Inside a package, that hazard doesn't exist. Consumers can't see a private duck interface, can't name it, and can't have their types satisfy it. If you drop a method and one of your own types stops matching, that's a compile error in your own build — the same as any other internal break. So DT2 and DT3 tell you the sketch is still there and leave the decision with you. A published package whose internals are genuinely still in flux is a legitimate thing to ship; blocking it would be ceremony with no victim, which is the same line `type.gradual/GC11` draws for inferred private signatures.

```
ERROR [type.generics/DT1]: `duck interface` cannot be public
   |
4  |  public duck interface Frobber {
   |  ^^^^^^ ^^^^
   |
WHY: shape-matching across a package boundary is a versioning trap — a
     stranger's type could start or stop satisfying `Frobber` without either
     author changing a line they'd notice.

FIX: drop `duck` to make it a real interface (the compiler will list the types
     that already match and generate the conformance declarations):

  public interface Frobber {

     ...or drop `public` to keep it a package-internal sketch.
```

The publish-time warning (DT2) is in [build.md](../structure/build.md#publishing) under `struct.build/PB8`.

## Generic Functions

| Rule | Description |
|------|-------------|
| **GF1: Public bounds explicit** | Public generic functions must declare interface constraints explicitly |
| **GF2: Private bounds may be omitted** | A non-public function whose parameters have no type needs no bounds: each copy is checked at concrete types (`type.gradual/GC1`) |
| **GF3: Caller constraints** | Calling a constrained function requires the argument's type to meet the constraints: a type parameter with the same or stronger bounds, or a concrete type that conforms (a gradual copy's types are concrete, `type.gradual/GC19`) |
| **GF4: Disjointness travels with the signature** | A signature writing `T or E` with a type parameter on either side carries an implicit "these must stay distinct" obligation, checked at the call site once `T` is known. Not spelled as a bound — the `or` already says it. See [error-types.md](error-types.md) ER3a |
| **GF5: Methods too** | A method declares type parameters the same way a function does, and they're independent of the receiver's. `Holder<T>` can have `func other<U>(self, u: U) -> U` — `T` is fixed by the receiver, `U` is chosen per call |
| **GF6: A type's bounds hold in its methods** | `struct Holder<T: Named>` means every method in `extend Holder<T>` may call `Named`'s methods on a `T`. The bound is declared on the type and only there; the `extend` header names the parameters by position and may rename them |
| **GF6a: A written type meets its bounds where it's written** | `Holder<U>` in a field, a payload, a parameter, a return type or a local needs `U: Named` there, read against the enclosing declaration's own bounds: `struct Wrap<U> { h: Holder<U> }` is E0333 until it says `Wrap<U: Named>`. A local's inferred type counts once inference settles it (`mut m = Map.new()` keyed on `K`), and `Self` in a method is the receiver type (`Set<Self>` in `extend Wrap<T>` needs what `Wrap<T>`'s `hash` needs). A struct can't take a `where`, so the advice there is the `<U: Named>` form. The generic is checked once, so no instance of it has to be |
| **GF7: Functions on the parameter itself** | `T.zero()` calls a function `T`'s bounds require and that takes no `self`: `interface Zero { func zero() -> Self }` lets `func fresh<T: Zero>() -> T { return T.zero() }`. Each instance calls its own type's function, as `Meters.zero()` would. Through a type, `T` or a concrete one, only a function without `self` is called; a method with `self` is called on a value (E0967), and a function without one through the type (E0946) |

```rask
// Public: bounds MUST be explicit
public func process<T: Hashable>(items: Vec<T>) { ... }

// Private: no type, no bound. Checked once per type it's called with
func helper(item) { item.hash() }
// helper("a") checks a copy at string; helper(7) one at i64

// GF7: a function the bound requires, called on the parameter
interface Zero {
    func zero() -> Self
}
func fresh<T: Zero>() -> T { return T.zero() }

// GF5: a method's own parameters, alongside the receiver's
extend Holder<T> {
    func mine(self) -> T { return self.item }
    func other<U>(self, u: U) -> U { return u }
}
```

Each distinct set of type arguments gets its own compiled body, same as a
generic function (see Code Specialization below) — so a method used at two
types is two bodies, not one that guesses.

See [Gradual Constraints](gradual-constraints.md) for inference rules, smart error messages, and edge cases.

## How Conformance Is Checked

A conformance declaration provides the interface's methods (or inherits them from methods already on the type):

```rask
Point implements Comparable {
    func compare(self, other: Point) -> Ordering {
        // Custom implementation
    }
}
```

An empty `Point implements Comparable {}` declares conformance using methods the type already has. Either way, the compiler checks each required method:
1. Method exists on the type (not a free function)
2. Parameter types match exactly
3. Return type matches exactly
4. Self parameter matches (value/mut/none)

| Type has | Interface requires | Satisfied |
|----------|----------------|-----------|
| `func compare(self, other: T) -> Ordering` | `compare(self, other: T) -> Ordering` | Yes |
| `func compare(self, other: T) -> i32` | `compare(self, other: T) -> Ordering` | No (return type mismatch) |
| `func compare(a: T, b: T) -> Ordering` | `compare(self, other: T) -> Ordering` | No (free function, not method) |

For `duck interface`, the same signature check runs at the use site against the type's own methods — no declaration involved. Errors point at the declaration for nominal interfaces and at the use site for duck ones.

## Conformance Declarations

| Rule | Description |
|------|-------------|
| **CD1: One interface per block** | `T implements I { ... }` declares that `T` conforms to `I`. A block names exactly one interface; a second name after `implements` is a parse error, so the block is the whole contract a reader sees. The signature check runs against the block plus the type's existing methods. Modifiers (`public`, `unsafe`) go in front of the type name and apply to the block |
| **CD2: The block is the contract** | An `implements` block holds only the methods its interface declares (its parent interfaces' included). Any other method in it is an error (E0893): a plain method belongs in `extend T { }`, so reading the block shows exactly what the interface asks of the type |
| **CD3: Composite chain** | Declaring a composite (`T implements HashKey {}`) checks the full parent interface chain (TD3); auto-derived parent interfaces satisfy automatically, missing methods error at the declaration |

<!-- test: skip -->
```rask
// One block per interface, and only that interface's methods in it
LogSource implements Reader {
    func read(mutate self, buf: Buffer) -> usize or IoError { ... }
}
extend LogSource {
    func rewind(mutate self) { ... }            // plain method, own block
}
LogSource implements Displayable {
    func to_string(self) -> string { ... }
}
LogSource implements Error {
    func message(self) -> string { ... }
}
```

## Method Namespace

One type, one method name, one meaning. A collision gets a second type, not a second meaning.

| Rule | Description |
|------|-------------|
| **MN1: Single namespace** | Methods defined in `T implements Interface { }` are ordinary methods of T, same namespace as plain `extend T` blocks |
| **MN2: Shared implementation** | Two conformances requiring the same method name share the one implementation — legal iff both signatures match it. One implementation means one definition: two blocks each defining `label` on the same type is a duplicate method (E0898), whichever interfaces they name, plain `extend` blocks included. Blocks whose headers share no instance define separate methods (`extend Opt<i64>` and `extend Opt<string>`); two that share one are a duplicate (`extend Opt<T>` and `extend Opt<string>` meet at `Opt<string>`), unless a `where` clause keeps them apart. The standard library's methods count too, since it is part of every program: `f64 implements Rooty { func sqrt(self) -> string { … } }` is E0806, because `f64` already has `sqrt`. A nominal type takes the second one (MN3) |
| **MN3: Conflict means a second type** | If the signatures disagree, the second conformance is a compile error (E0889) naming both interfaces. The way out is a nominal type of its own: `type Loud = Doc` then `Loud implements Tagged { ... }`, one line, same layout. Two applied forms of one generic interface are the exception GT7 makes: their methods may differ, as long as their parameters do, since that's what a call picks by. Two that take the same arguments (`Make<Html>` and `Make<Json>` each with `make(self)`) are E0889, and so are two that could for some instantiation: `Boxed<T> implements Render<T>` and `Render<Html>` meet at `Boxed<Html>`. `Render<T>` and `Render<Vec<T>>` never do. It is a rule about one name, not about ownership: who declared the type or the interface never matters here (XC2), and there is no orphan rule anywhere in Rask |

<!-- test: skip -->
```rask
interface Labeled { func label(self) -> string }
interface Tagged  { func label(self) -> i64 }

Doc implements Labeled {
    func label(self) -> string { ... }               // doc.label()
}

type TaggedDoc = Doc                                 // its own name, same bytes
TaggedDoc implements Tagged {
    func label(self) -> i64 { ... }                  // TaggedDoc(doc).label()
}
```

## Override Coherence

The core-interface family carries cross-interface contracts (`a == b` implies `hash(a) == hash(b)`; `compare` agrees with `eq`) that data structures physically rely on. Auto-derive keeps them consistent by construction; overrides must not silently break that.

| Rule | Description |
|------|-------------|
| **OC1: Override cancels dependents** | Overriding `Equal` cancels auto-derived `Hashable` and `Comparable` for that type. Overriding `Hashable` alone is safe (hashing fewer fields than eq compares costs collisions, never correctness) and cancels nothing |
| **OC2: Loud, with the fix** | Using a cancelled conformance is a compile error at the use site naming the override and the fix: declare the dependent interface consistent with the new eq |
| **OC3: Canonical order only** | `Comparable` is the type's one canonical order. The OC diagnostics steer one-off orderings ("sort by salary") to `sort_by` |

## Cross-Package Conformance

There is no orphan rule. Any package may declare `T implements Interface` for a type and an interface it doesn't own — except for six auto-derived interfaces that decide what happens to the type's data, which belong to its owner and nobody else.

| Rule | Description |
|------|-------------|
| **XC1: Contract interfaces belong to the owner** | `T implements Equal`, `Hashable`, `Comparable`, `Cloneable`, `Encode` or `Decode` is legal only where `T` is declared. From anywhere else it's a compile error, the empty-body form included. A builtin's declarer is the standard library, so `Vec<i64> implements Hashable` in a program is the same error as extending a sibling package's type. All six are auto-derived for every eligible type (EQ1/HA1/CO1/CL1, `std.encoding/E12`), so nobody else ever needs one |
| **XC2: Everything else is open** | For every other interface, `T implements Interface` is legal wherever both names are visible. No newtype wrapper, no forwarding methods, no ceremony for the case that has no conflict |
| **XC3: Two conformances never resolve silently** | Two declared conformances for the same (type, interface) pair are a compile error, never a pick. The pair is the *applied* interface, so two different applied forms of one generic interface are two conformances, not one declared twice — that they can still collide on a method name is MN3's, reported once and not twice. Both in one package: the error is at the second declaration. In two packages: at the place that needs the conformance, so a collision nobody uses costs nothing |
| **XC4: Visibility is the user's, not the build's** | A conformance is visible to a package iff the declaring package is in *that* package's dependency graph. A library keeps using its own conformance even when the program linking it also pulls in someone else's |
| **XC5: Conformance is part of the instantiation** | A generic instance is keyed by its type arguments *and* the conformances resolved for its bounds. `show<Doc>` under two different `Labeled` conformances is two instances, so neither can silently get the other's code |
| **XC6: Disambiguation is a nominal type** | Nothing names a conformance, so there is no syntax for choosing between two. `type MyDoc = Doc` is a distinct type (`type.aliases/T2`) that carries its own conformance (`T13`) |

### Why these six are carved out

The hazard worth a language rule isn't two packages disagreeing about behavior — it's a third party changing what happens to data the owner is responsible for. Two shapes of that, and both are silent.

**The four, by disagreeing.** Package D fills a `Map` keyed by `Json` using its own `Hashable`, package E probes that map with a different one, and entries that are plainly there can't be found. Nothing errors, nothing crashes, the lookup just says no. Every container in the stdlib rests on these four, every eligible type already has the one version the compiler derived (G1), and only the owner may replace it (EQ2/HA2/CO2, OC1).

**`Encode`/`Decode`, by overruling.** These two can't disagree: they're markers with no methods (`std.encoding/E11`), so a conformance block has no body, and the encoding is derived from the type's fields either way. What a third-party marker *can* do is widen what's serializable — a type whose owner wrote `@no_encode` because putting this value on a wire is meaningless or unsafe (`std.encoding/E16`) gets serialized anyway, decided by a package the owner has never read. `@no_encode` is the owner saying no about their own type's data. Someone else's `extend` is not the place that gets overturned.

`Debug` and `Error` are auto-derived too and are *not* carved out. Nothing is stored, keyed or transmitted on their say-so; a third-party `Debug` changes what a log line says, which is the ordinary ambiguity XC3 covers. The six are a closed list: an interface that turns out to decide what happens to someone else's data gets its own design round, not a quiet addition here.

### What XC3 does and doesn't buy

XC3 makes a collision loud in the program that has it. What it can't do is see a collision no single program has: two packages that never depend on each other each use their own conformance, nothing is ambiguous from either side, and nothing errors.

XC1 empties that of consequence for the stdlib's contracts — a hash can't be third-party, so two packages keying the same type are keying it the same way. What's left is a user interface carrying a contract of its own: a user-written sorted container instantiated under two different orderings. XC5 keeps the instantiations apart so neither runs the other's code, but a value built by one and probed by the other still misbehaves, and no diagnostic in this design catches it.

That residual is the price of having no orphan rule, and it's bounded: it takes two packages that independently conform the same foreign type to the same foreign interface, *and* a value crossing between them. Rust charges every user a newtype wrapper to rule it out. Rask charges the one user who hits it, and charges the same wrapper (XC6) — one line, where it's actually needed.

### Resolving a collision

In order of what to reach for:

1. **Drop one dependency.** Two packages conforming the same foreign type to the same foreign interface usually means they overlap in more than this.
2. **Move the use down.** Put the code that needs the conformance in a package that depends on one of the two. XC4 means it sees one conformance and compiles.
3. **Wrap it.** `type MyDoc = Doc` plus your own `MyDoc implements Labeled { ... }`.

Step 3 gives you a type that compiles; it does not give you liba's behavior. Nothing names a conformance, and where both are in scope the method name collides too (MN1 puts conformance methods in the type's inherent namespace), so the wrapper can't delegate to either — it writes its own body. Keeping one of the two implementations is what step 2 is for: a package that sees one conformance also sees exactly one `label`.

### Error Messages

**Third-party contract-interface conformance [XC1]:**

The owner is a package here. Against a builtin it is the standard library,
which reads the same way — `only the standard library can declare `Hashable`
for `Vec<i64>`` — and matters more, because `Vec`, `Map` and `string` are the
types a program actually puts in containers.

```
error[E0409]: only `interfacepkg` can declare `Hashable` for `interfacepkg.Doc`
   |
4  |  public Doc implements Hashable {
   |  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ this block is in `liba`
   |
7  |  public struct Doc {
   |  ----------------- `interfacepkg.Doc` belongs to `interfacepkg`

FIX: put the behaviour you want on a type of your own:
       type MyDoc = interfacepkg.Doc
       MyDoc implements Hashable { … }

WHY: `Hashable` is one answer per type — `Map`, `Set` and every sort built
     on them assume `interfacepkg.Doc` answers the same way everywhere. A second
     answer from another package doesn't conflict loudly; it makes lookups
     miss entries the container holds. Only `interfacepkg` can change the one
     `interfacepkg.Doc` already has (type.generics/XC1).
```

`Encode`/`Decode` are the same rule and a different sentence — there is no
second encoding to conflict with, only someone else's `@no_encode` being
overruled, so the message says that instead. It doesn't wait for the
annotation: the rule is who decides, and a type with no annotation is one
whose owner hasn't decided yet.

```
error[E0409]: only `interfacepkg` can make `interfacepkg.Secret` encodable
   |
4  |  public Secret implements Encode {
   |  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ this block is in `liba`
   |
5  |  public struct Secret {
   |  -------------------- `interfacepkg.Secret` belongs to `interfacepkg`, which
   |                       decides whether its data goes on a wire

FIX: if you need these fields on a wire, carry them in a type `liba` owns:
       struct SecretWire { … }

WHY: `Encode` has no methods — declaring it doesn't change how
     `interfacepkg.Secret` serializes, it changes whether it does. That is the
     declaring package's call, and a type its owner marked `@no_encode`
     would be overruled from outside (type.generics/XC1).
```

**Two conformances in scope [XC3]:**
```
ERROR [type.generics/XC3]: two conformances of `Doc` to `Labeled` are in scope
   |
9  |  println(show(d))
   |          ^^^^ `show` needs `Doc: Labeled`, and two packages declare it
   |
   = liba/defs.rk:5   declared by `liba`
   = libb/defs.rk:5   declared by `libb`

WHY: Picking one would come down to link order. Which `label()` runs has
     to be something the source says.

FIX: Give the collision a type of its own, and say what it does:

  type MyDoc = interfacepkg.Doc
  MyDoc implements Labeled {
      func label(self) -> string { return "doc {self.value.n}" }
  }

     To keep one of the two implementations instead, move the code that
     needs it into a package that depends on `liba` or on `libb`, not both.
```

That's E0410, and it is what ships: two blocks in one package are reported at
the second declaration, two packages at the place that needs the conformance,
and a collision nobody asks for costs nothing.

XC4 decides who counts as seeing both. `liba` sees one and compiles; the
program that depends on `liba` and `libb` sees two and gets the error above.

That only means anything because XC5 keeps the two bodies apart underneath. A
conformance more than one package declares carries the declaring package in its
symbol — `Doc_label` becomes `Doc_label_liba` — the checker records which one
each call resolved to, and monomorphization emits both. Without it there is one
`Doc_label` and the block read last wins, so `liba` calling its own function
ran `libb`'s body and printed `b:7`.

## Conditional Conformance

| Rule | Description |
|------|-------------|
| **CC1: Conditional conformance** | Conformance on a generic type holds exactly for instantiations satisfying its condition, checked at monomorphization like every other bound (G2/G6) |
| **CC2: Explicit condition** | Conformances on generic types state the condition with `where` — public and package-private alike. Inferring the clause from the conformance body (gradual-constraints machinery) is deferred; relaxing to inference later is purely additive |
| **CC3: One condition per block** | A `where` clause applies to the whole block. Interfaces needing different conditions split into separate blocks |

<!-- test: skip -->
```rask
Ring<T> implements Displayable where T: Displayable {
    func to_string(self) -> string {
        return self.items.map(|x| x.to_string()).join(", ")
    }
}
```

This is the same conditionality auto-derive has always applied implicitly ("Vec of Cloneable is Cloneable" — CL1), with syntax for user interfaces. The clause only exists on generic types conforming to interfaces; concrete types never write it.

## Operator Expansion

The compiler expands operators into method calls before type checking (G4), then verifies the method exists.

| Operator | Desugars To | Interface Requirement |
|----------|-------------|-------------------|
| `a + b` | `a.add(b)` | `add(self, other: T) -> T` |
| `a - b` | `a.sub(b)` | `sub(self, other: T) -> T` |
| `a * b` | `a.mul(b)` | `mul(self, other: T) -> T` |
| `a / b` | `a.div(b)` | `div(self, other: T) -> T` |
| `a == b` | `a.eq(b)` | `eq(self, other: T) -> bool` |
| `a < b` | `a.compare(b) == Less` | `compare(self, other: T) -> Ordering` |

| Rule | Description |
|------|-------------|
| **OP1: Concrete operators are authored sugar** | Operator expansion on concrete types is method-call sugar — no conformance involved. The method being called was deliberately written on that type; nothing is matched, so the accidental-conformance hazard nominal conformance addresses doesn't exist here. Generic operator use goes through nominal bounds (`Numeric`, `Comparable`) like any other generic call |

## Compiler-Verified Cloneable

The compiler auto-derives Cloneable where all fields implement Cloneable (G5). A raw pointer clones by copying its address. A struct that owns what its pointer points at is a `@resource`, which has no clone (`mem.unsafe/UT4`).

| Rule | Description |
|------|-------------|
| **CL1: Auto-derive** | Primitives, structs with all Cloneable fields, arrays/Vec of Cloneable, `Map<K, V>` and `Set<T>` of Cloneable parts, handles: auto-derived. A derived clone clones each part by calling that part's own `clone`, in order: a `Vec<Tag>` whose `Tag` writes `clone` runs it once per element, the same as a struct with a `Tag` field. Where no part's clone runs program code, the copy is the runtime's, with the same result |
| **CL2: Own clone** | A type's own `clone` is `func clone(self) -> Self`, wherever it's written: `x.clone()` is a copy of `x`, and CL1's derived clones call it that way. It also fills an interface's `func clone(self) -> any I` (`type.interfaces/TR11`), whose box's `clone` boxes the copy. Any other `clone` on a type is a compile error (E1013); give the method another name |

```rask
interface Cloneable {
    func clone(self) -> Self
}
```

| Type | Cloneable Status |
|------|------------------|
| Primitives (i32, bool, f64) | Auto-derived (bitwise copy) |
| Function value (`func(…) -> R`) | Cloneable: a carried capture is cloned, a pointed-at one pointed at again (`mem.closures/CV2`) |
| Struct with all Cloneable fields | Auto-derived (deep copy) |
| Struct with raw pointer | Auto-derived (address copy). One that owns what it points at is a `@resource`: no clone, no copy |
| Array/Vec of Cloneable | Auto-derived (element-wise clone) |
| `Map<K, V>`, `Set<T>` of Cloneable | Auto-derived (entry-wise clone) |
| Handle types | Auto-derived (handle copy, not referent). A channel end's clone is another end of the same channel: a cloned `Receiver` competes for values (`conc.async/CH5`) |

## Compiler-Verified Equal

The compiler auto-derives Equal where all fields implement Equal — same pattern as Cloneable.

| Rule | Description |
|------|-------------|
| **EQ1: Auto-derive** | Primitives, structs with all Equal fields, enums (tag + payload equality): auto-derived |
| **EQ2: Override** | `Type implements Equal { ... }` overrides the auto-derived version |
| **EQ3: Enum equality** | Variants compared by tag, then field-wise payload equality |
| **EQ4: Vec** | `Vec<T>` is Equal when `T` is: same length, and equal element by element through `T`'s own `eq` |
| **EQ4a: Map and Set** | `Map<K, V>` is Equal when `K` and `V` are: same keys, equal values. `Set<T>` is Equal when `T` is: same values. Insertion order doesn't count. Neither is Hashable or Comparable, which can be added later if a program needs one |
| **EQ5: One definition** | A derived `eq` is a method like a written one: `==`, `.eq()` and a `Map` key all call it, on both backends. A field compares through its own type's `eq`, so an override (EQ2) holds wherever the type ends up: a field, a `Vec` element, a tuple element, an optional's payload, a key. Tuples, `T?` and `T or E` compare part by part the same way |

```rask
struct Point {
    x: i32
    y: i32
}

// No extend block needed — Point is Equal because i32 is Equal
let a = Point(x: 1, y: 2)
let b = Point(x: 1, y: 2)
// a == b → true (field-wise comparison)
```

| Type | Equal Status |
|------|--------------|
| Primitives (i32, bool, f64, string) | Auto-derived |
| Struct with all Equal fields | Auto-derived (field-wise) |
| Enum with all Equal payloads | Auto-derived (tag + payload) |
| Struct with `any Interface` field | NOT Equal unless manually implemented |
| Struct with closure field | NOT Equal (closures have no equality) |

## Compiler-Verified Hashable

The compiler auto-derives Hashable where all fields implement Hashable. Since Hashable requires Equal (parent interface), auto-derive applies only when both are satisfied.

| Rule | Description |
|------|-------------|
| **HA1: Auto-derive** | Primitives, structs with all Hashable fields, enums (tag + payload hash): auto-derived |
| **HA2: Override** | `Type implements Hashable { ... }` overrides the auto-derived version |
| **HA3: Hash combine** | Field-wise hash uses deterministic combine (order matches declaration order) |
| **HA3b: Vec** | `Vec<T>` is Hashable when `T` is, combining its elements' hashes in order. `Map` and `Set` aren't Hashable (EQ4a) |
| **HA3c: Map keys** | A `Map` buckets a key by its type's `hash` and finds it by its type's `eq`, derived or overridden. Never by the key's bytes: a struct holding a string has a pointer in them |
| **HA3a: What a scalar's hash is** | `x.hash()` on an integer, a `bool`, a `char` or a `string` is FNV-1a over the value's little-endian bytes at its own width — the same function an int-keyed Map buckets with, so a value and the same value used as a key agree. Unseeded: a hash is as stable as `==`. The width counts, so `5u32` and `5u64` don't hash alike |
| **HA4: Float exclusion** | `f32` and `f64` are NOT Hashable (NaN != NaN violates Hashable contract). So `Map<f64, V>` is a compile error — including nested, as in `Vec<Map<f64, V>>`. A float *value* is fine; only the key position is excluded. `Map<K: Hashable, V>`, `Set<T: Hashable>` and `OrderedMap<K: Hashable, V>` declare it as a bound, so a generic keying one on its own parameter writes the bound too (`func count<K: Hashable>`, GF6a), and any type whose parameter is declared `Hashable` gets the same float advice |
| **HA5: Bits as the hatch** | `x.to_bits()` reinterprets a float's bit pattern (`u32` for an `f32`, `u64` for an `f64`, `std.bits/B4`), so a caller who wants a float-keyed Map spells out what "the same key" means. Distinct values get distinct keys, and every NaN is one key that can be looked up again |

| Type | Hashable Status |
|------|-----------------|
| Integer primitives, bool, char, string | Auto-derived |
| `f32`, `f64` | NOT Hashable (NaN breaks equality) |
| Struct with all Hashable fields | Auto-derived (field-wise hash combine) |
| Enum with all Hashable payloads | Auto-derived (tag + payload) |
| Tuple / fixed array of Hashable elements | Auto-derived, element-wise (`type.tuples/TU11`) |
| Handle types | Auto-derived (hash of index + generation) |
| Nominal newtype (`type Id = u64 implements …`) | Only when the clause lists `Hashable` — a newtype inherits nothing it doesn't name (`type.aliases/T11`) |

## Compiler-Verified Comparable

The compiler auto-derives Comparable where all fields implement Comparable — lexicographic by declaration order. Since Comparable requires Equal (parent interface), auto-derive applies only when both are satisfied.

| Rule | Description |
|------|-------------|
| **CO1: Auto-derive** | Primitives, structs with all Comparable fields, enums (variant order, then payload): auto-derived |
| **CO2: Override** | `Type implements Comparable { ... }` overrides the auto-derived version |
| **CO3: Lexicographic** | Fields compared in declaration order — first field is most significant |
| **CO4: Floats included** | `f32`/`f64` are Comparable. `compare()` is a total order so `sort`, `min`, `max` and every `T: Comparable` helper work on them; the operators `<`, `>`, `<=`, `>=` stay IEEE, so a comparison against `NaN` is `false`. See `type.operators/ORD3` |

```rask
interface Comparable: Equal {
    func compare(self, other: Self) -> Ordering
}

enum Ordering { Less, Equal, Greater }
```

| Type | Comparable Status |
|------|-------------------|
| Integer primitives, bool, char, string | Auto-derived |
| `f32`, `f64` | Comparable through the total order; `<` stays IEEE (CO4) |
| Struct with all Comparable fields | Auto-derived (lexicographic by field order) |
| Enum with all Comparable payloads | Auto-derived (variant order, then payload) |
| `Vec<T>`, `[T; N]` | NOT Comparable — shorter-first and element-by-element are both reasonable, so `<` has no one meaning. Equal and Hashable through `T` (EQ4, HA3b) |
| `Map<K, V>`, `Set<T>` | NOT Comparable — no order of their own to start from. Equal through their parts (EQ4a) |

<!-- test: skip -->
```rask
struct Version {
    major: u32
    minor: u32
    patch: u32
}

// No extend block needed — Version is Comparable because u32 is Comparable
// Compares major first, then minor, then patch (lexicographic)
let a = Version(major: 1, minor: 2, patch: 0)
let b = Version(major: 1, minor: 3, patch: 0)
// a < b → true (minor field differs)
// a.compare(b) → Ordering.Less
```

## No Default Interface

There is no `Default` interface and no `.default()` method. Declared field defaults (`type.structs`) are the mechanism: a field with a declared default may be omitted at construction, and a struct whose fields all have defaults constructs with zero fields — `Config()` *is* the default value. A struct with any defaultless field has no empty construction; the compiler names the missing field instead of inventing `""`/`0`. Universal zero-defaults were rejected as Go zero-values by another name.

## Comptime Generics

```rask
func dot<comptime N: usize>(a: [f32; N], b: [f32; N]) -> f32
```

Compiler infers `N` from array literals (`N = 2`) or known types (`arr: [f32; 5]`).

Errors if lengths differ, inference ambiguous, or non-literal const without explicit parameter.

## Must-Consume Types in Interfaces

Must-consume resource types (`@resource`) can be generic parameters. Narrowing over a `Resource?` must bind the value — wildcards are forbidden because that would silently drop the resource.

| Pattern | Resource content | Valid |
|---------|-----------------|-------|
| `if opt? as f` | Binds f | Yes, f must be consumed |
| `if opt?` (no bind, single-payload implicit) | Wildcard | No, compile error |
| `opt is none` branch | No value | Yes, nothing to consume |
| `if r? as f` on `Resource or E` | Binds f | Yes, f must be consumed |

## Interface Composition

Composition via `:` is additive (TD3). `T: HashKey` requires `hash`, `eq`, AND `clone`.

Compiler collects all methods from the full parent interface chain, deduplicates identical requirements, errors on conflicts.

```rask
interface Hashable: Equal {
    func hash(self) -> u64
}

interface HashKey: Hashable + Cloneable {}
// Requires: eq (from Equal), hash (from Hashable), clone (from Cloneable)
```

## Code Specialization (Monomorphization)

When you call `sort<i32>` and `sort<string>`, the compiler generates two separate `sort` functions — one optimized for `i32`, one for `string` (G6). Interface matching is verified at each call site. No whole-program analysis.

| Aspect | Behavior |
|--------|----------|
| Code size | Each type usage generates its own copy of the function |
| Type checking | Performed per usage with concrete types |
| Error location | Reported at the call site |
| Compilation | Incremental per compilation unit |

## Numeric Literals in Generics

Integer literals auto-coerce to T when `T: Numeric`. Compiler inserts `T.from_int()`. IDE shows ghost text.

```rask
interface Numeric {
    func add(self, other: Self) -> Self
    func zero() -> Self
    func one() -> Self
    func from_int(n: i64) -> Self
}

func increment<T: Numeric>(val: T) -> T {
    val + 1  // Compiler inserts: val + T.from_int(1)
}
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Zero usages | G2 | Function body syntax-checked; type errors may be deferred |
| Recursive generics | G6 | `Vec<Vec<T>>` allowed; compiler prevents infinite expansion |
| Interface visibility | TD1 | Package-visible by default, `public interface` exports — same rule as structs and functions (`struct.modules/V1`) |
| Same method required by two interfaces | MN2/MN3 | Same signature: shared implementation. Different: error; conform a nominal newtype instead |
| Third party declares `Hashable` or `Encode` for a foreign type | XC1 | Compile error (E0409) at the `extend`, whatever the body. Wrap in a nominal type instead |
| Third party declares any other interface for a foreign type | XC2 | Legal, no wrapper needed |
| Two packages declare the same (type, interface), nobody uses it | XC3 | Not an error — the check is where the conformance is required |
| One package declares the same (type, interface) twice | XC3 | Compile error at the second declaration |
| A library and the program linking it see different conformances | XC4/XC5 | Each uses the one its own dependencies give it; the two bodies are separate symbols |
| Interface evolution | TD2 | Adding a required method with a default body is non-breaking; without one it breaks every conformer (major version) |
| Generic struct fields | G1 | `struct Foo<T: Comparable>` requires T: Comparable at every usage |
| Negative constraints | — | Not in MVP; workaround via naming convention or separate functions. `T or E` disjointness is the one exception and needs no syntax (GF4) |
| `f<T>() -> T or E` called with `T = E` | GF4 | Compile error on the call, naming the parameter (`type.errors/ER3a`) |
| `f<T>() -> T?` called with `T = U?` | — | Legal — optionals nest, layers stay distinct (`type.optionals/OPT28`) |
| Associated types | `type.associated-types/AT1`–`AT10` | Promoted. Read off a unique conformance; equality constraints (`where T.Out == U`) stay out (AT7) |
| More than 2 type params | — | Not in MVP; interfaces limited to 1-2 parameters |
| Omitted bounds (private) | GF2 | Checked per copy; see [Gradual Constraints](gradual-constraints.md) |
| Container method access | GF1 | Methods on containers (like `Vec<T>.len()`) don't require constraints on T |

---

## Appendix (non-normative)

### Rationale

**G1 (declared conformance):** This flipped. The original design matched by shape by default, with `explicit interface` as the opt-out — chosen to avoid global impl tracking. Two things overturned it: accidental conformance is silent-wrong (a `compare()` that isn't a total order satisfies `Comparable` structurally and misbehaves instead of erroring), and the declaration's cost dropped — one line that states intent is cheap, especially when most code is machine-written and human-reviewed. Checking stays local: a declaration is checked where it's written, and bounds are still checked at the use site — no whole-program analysis either way. `duck interface` keeps shape-matching available for sketching, package-internal by DT1.

**MN1–MN3 (single namespace):** Under shape-matching, one method satisfied every matching interface by construction; nominal conformance created the "which interface owns this method" question. Single namespace matches how people think ("Dog has a greet method") and keeps `dog.greet()` working when `greet` was defined inside a conformance block. The collision case is rare, and the answer is the one Rask already gives for a cross-package collision: a nominal type of its own. A `scoped` modifier and an interface-qualified call (`Announcer.greet(dog, 5)`) were specced for this and never built; two features for a case the corpus never hit, so they went (#1303). None of this is an orphan rule: the newtype is for two methods wanting one name, never for who owns what.

**OC1 (override cancels dependents):** Auto-derive keeps the eq/hash/compare contracts consistent by construction; a declared Equal override paired with an untouched auto-derived hash is the one guaranteed-inconsistent state (Map entries silently vanish). Cancellation plus a loud error removes it. The compiler can't verify a hand-written hash is consistent — no compiler can — but it can refuse to pair your eq with a hash you never looked at.

**OP1 (operators stay authored):** The flip's hazard — being *matched* against a contract you never claimed — requires a bound satisfied by accident. Concrete operator use has no bound; it calls a method someone deliberately wrote. The generic path was already nominal. Watch-item: if public generic code over-constrains through `Numeric` when it only needs `add`, split Numeric from usage evidence — not preemptively.

**Default (removed):** Zero corpus usage, and DF-style universal zeros were Go zero-values by another name — a back door around Rask's all-fields-required construction. Declared field defaults replaced the interface; `Config()` is the default value when every field declares one. No spec API used `T: Default` as a bound at removal time; a constructible-empty bound can return from usage evidence if ever needed.

**G4 (operator expansion):** Makes numeric code ergonomic — `a + b` reads naturally while the interface system handles dispatch.

**G5 (verified clone):** Compiler-verified Cloneable prevents aliasing bugs. The compiler can't tell an owning pointer from a borrowed one by looking, so the author says which: an owning one is a `@resource`, which neither copies nor clones at any size, and must be released. A rule that only refused `clone` missed the 16-byte struct, which copies on `let b = a` anyway.

**G6 (code specialization):** Keeps costs transparent and compilation fast. Each usage generates specialized code — no hidden function-pointer overhead.

**`duck interface`:** The opt-in that replaced `explicit interface` when the default flipped, renamed from `structural` (jargon). The register is deliberate — the keyword reading as unserious *is* the signal that the contract is loose by design. Sketch with it, delete the keyword to harden (the compiler generates the missing declarations). The stdlib ships zero duck interfaces; docs note the concept is known elsewhere as structural typing.

**XC1–XC6 (cross-package conformance):** Rust's orphan rule is the most-hated restriction in the language, and it exists for a real reason — two crates defining conflicting impls that then link together. What's wrong with it isn't the goal, it's the billing. Every user pays a newtype wrapper and a wall of forwarding methods, forever, as insurance against a conflict that almost never happens.

Rask inverts that because it can. The conflicts that actually corrupt data go through interfaces that are already auto-derived with one canonical version per type (G1) — so forbidding third-party versions of exactly those costs nobody anything and removes the corruption class outright. What's left is ambiguity, not corruption, and ambiguity can be reported. XC3 reports it, at the place that has it, naming both packages. The common case pays nothing; the rare real collision pays a newtype — the same thing Rust charges everyone.

The carve-out started at four — the interfaces the stdlib's containers key on — on the reasoning that a duplicate `Encode` is only ambiguity. That was right about `Encode` not disagreeing and wrong about it being harmless, and the rest of the reasoning had to change with it. `Encode` and `Decode` are markers (`std.encoding/E11`): there is no second implementation to conflict, because there is no implementation. What a third party gets by declaring one is the *decision*, and the decision `@no_encode` records is that this type's data does not go on a wire. A package that never wrote the type shouldn't be the one to reverse that, so XC1 covers all six.

Which makes the rule less "these interfaces get baked into data structures" and more "these interfaces decide what happens to data whose owner is someone else". `Debug` decides what a line of a log looks like and stays out.

XC5 is the part that makes XC3 more than a slogan. Two conformances in one build, resolved per instantiation (XC4), means the same generic at the same type argument can need two bodies. If the monomorphization key were just the type arguments, one of them would silently win and which one would depend on link order — the exact regression this design exists to prevent, reintroduced at the back.

That turned out to be true of plain methods as well, not just generic instances. Two `Doc implements Labeled` blocks in two packages both put a `label` on one `Doc`, and both mangled to `Doc_label`: `liba` called its own function, which called `d.label()`, and ran `libb`'s body.

So a block on a type its package doesn't own carries that package in the symbol its methods get — `Doc_label~liba` — and a call asks for its own package's version, falling back to the plain name when that package has no block of its own. Two rules, each about one thing at a time, and the collision case falls out: `liba` and `libb` get separate symbols without either being told the other exists.

Deciding it per block rather than per collision is what makes the rest work. A rule that fires only when *someone else* also declared the method has to be computed over the whole program, renames symbols when a dependency is added or removed, and — the reason it was wrong rather than merely awkward — has no answer inside a generic body, where the receiver is a type parameter and there is no concrete type to look a collision up against. `func shown<T: Labeled>(x: T) { x.label() }` in `liba` is exactly the case this rule is named for, and it emitted the unsuffixed name, so `liba`'s and `libb`'s instantiations both ran whichever body was read last. Asking "which package is this source in" instead has an answer everywhere.

The separator is `~` because nothing else in a generated name uses it. `_` already means "qualified by a package" (`Doc` in `interfacepkg` is `Doc_interfacepkg`), so `Doc_label_liba` is also what a method *named* `label_liba` would produce; `$` is the type-argument separator, so `Doc_label$liba` reads as an instantiation. A Rask identifier can't contain `~`, so nothing a program declares can collide with it.

XC6 admits what it can't do: there is no syntax for "use liba's". Adding one would mean naming conformances, which means a second identity for something that already has a type and an interface. The cases that need it are served by structure — put the use in a package that sees one conformance — and the case that doesn't want either writes its own. I'd rather ship the gap than the naming scheme.

**DT1 (why a hard error):** The first cut said "prototype with it, harden later" and left later up to the author. That's fine advice and a bad guarantee — it stops being advice the moment a duck interface crosses a package boundary, where the shape-matching turns into a versioning hazard nobody can see from either side. DT1 turns it into a check, and it's a check the type system can do locally at the declaration: no whole-program analysis, no notion of "package intended for publication," just `public` plus `duck` on one line.

**Why DT2 isn't a gate too:** the first draft of this rule banned duck interfaces from published packages outright. That was harsher than the problem. Trace a private duck interface in a published package and the hazard doesn't survive: a consumer can't see the interface, can't name it, and can't have their own types satisfy it. Drop a method and one of your own types stops matching — a compile error in your own build, caught where every other internal break is caught. The versioning trap needs two parties, and DT1 already guarantees there's only one.

What's left for a publish gate is a discipline claim — "a published package isn't a scratchpad" — and that's not enough to block a release over. It would also forbid a legitimate shape: a small package whose internals are honestly still in flux. `type.gradual/GC11` declines to gate inferred private signatures for exactly this reason, and a private duck interface is the same shape; gating one and not the other would have been inconsistent. So DT2/DT3 report and DT4 makes acting on the report cheap. The line across both features: hard error where it can break someone else, a warning where it can only affect you.

### Patterns & Guidance

**Generic sorting:**

```rask
public func sort<T: Comparable>(items: Vec<T>) {
    for i in 1..items.len() {
        mut j = i
        while j > 0 && items[j] < items[j - 1] {
            swap(mut items[j], mut items[j - 1])
            j = j - 1
        }
    }
}
```

**HashMap with verified clone:**

```rask
interface HashKey: Hashable + Cloneable {}

public struct HashMap<K: HashKey, V> {
    buckets: Vec<Bucket<K, V>>
}

public func insert<K: HashKey, V>(map: HashMap<K, V>, key: K, val: V) {
    let idx = key.hash() % map.buckets.len()
    map.buckets[idx].add(key.clone(), val)  // Cloneable is compiler-verified deep copy
}
```

### Integration Notes

- **Memory model**: Generic ownership rules same as non-generic; move/copy determined per concrete type
- **Type system**: Conformance declared and checked locally at the `extend` block; bounds checked at use site. The one thing that isn't local is the (type, interface) table XC3 reads to spot a second conformance — a lookup, not an analysis pass. `duck interface` checks shape at use site, and DT1 is a declaration-local visibility check
- **Build system**: `rask publish` scans the package for `duck interface` declarations and warns (DT2, `struct.build/PB8`) — a syntactic check over the package's own sources, no dependency analysis, no effect on whether the release proceeds
- **Concurrency**: Generic tasks can send owned generic values; interfaces verified per concrete type
- **Compiler**: Specialization happens per compilation unit; no cross-unit analysis. The instance key carries the resolved conformances alongside the type arguments (XC5)
- **C interop**: Generic functions cannot be exported to C (no stable ABI); specialized wrappers required
- **Error handling**: Generic functions with `T or E` work normally; must-consume tracking per concrete type
- **Closures**: Generics in closures capture by value; interfaces verified at closure usage
- **Runtime polymorphism**: `any Interface` enables heterogeneous collections; see `type.interfaces`

### Standard Library Interfaces

| Interface | Methods | Auto-Derived? |
|-------|---------|---------------|
| `Equal` | `eq(self, other: Self) -> bool` | Yes — all Equal fields (EQ1) |
| `Comparable`: Equal | `compare(self, other: Self) -> Ordering` | Yes — all Comparable fields, lexicographic (CO1) |
| `Hashable`: Equal | `hash(self) -> u64` | Yes — all Hashable fields, no floats (HA1) |
| `Cloneable` | `clone(self) -> Self` | Yes — all Cloneable fields, no raw pointers (CL1) |
| `Error` | `message(self) -> string` | Yes — enums, from variant names + payloads (`type.errors/ER6`); structs declare |
| `Displayable` | `to_string(self) -> string` | No — opt-in (user-facing output is intentional) |
| `Debug` | `debug(self) -> string` | Yes — all types |
| `Numeric` | `add, sub, mul, div, neg, zero, one, from_int` | No |
| `Convert<From, To>` | `convert(self: From) -> To` | No |
| `Encode` | Marker — no required methods; a type may write `encode(self) -> W` (`std.encoding/E12d`) | Yes — all-Encode public fields, unless the type has its own `decode` and no `encode` (`std.encoding/E12`, E12e) |
| `Decode` | Marker — no required methods; a type may write `decode(wire: W) -> Self or E` (`std.encoding/E12b`) | Yes — all-Decode serialized fields, each excluded one with a default, unless the type writes its own `decode` (`std.encoding/E12`, E13a) |

Six of these decide what happens to a type's data: `Equal`, `Hashable`, `Comparable`, `Cloneable` get baked into the data structures holding it, and `Encode`/`Decode` say whether it may be serialized at all. All six are auto-derived, owner-overridable, and never third-party (XC1).

### See Also

- [Interfaces](interfaces.md) — Interface definitions and `any Interface` polymorphism (`type.interfaces`)
- [Structs](structs.md) — Struct definitions and methods (`type.structs`)
- [Enums](enums.md) — Enum types (`type.enums`)
- [Gradual Constraints](gradual-constraints.md) — Untyped private parameters, checked per copy
- [Resource Types](../memory/resource-types.md) — Must-consume types (`mem.resource-types`)
