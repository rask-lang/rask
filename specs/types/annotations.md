<!-- id: type.annotations -->
<!-- status: proposed -->
<!-- summary: User-defined annotations — declared data records attached to declarations, read back through reflect at comptime -->
<!-- depends: control/comptime.md, stdlib/reflect.md, analysis/macro-story.md -->

# User Annotations

Libraries can declare their own annotations — pure data records attached to types,
fields, and functions, read back through reflect at comptime. This is the
`#[serde(...)]`-grade extensibility other languages get from derive macros, riding the
same `comptime for` residue mechanism that already powers encoding. Design history:
[analysis/macro-story.md](../analysis/macro-story.md).

## Declaration and Attachment

| Rule | Description |
|------|-------------|
| **AN1: Declaration** | `annotation @name { field: T, field: T = default }` — a keyword, a sigiled name, a field body, nothing else. The name keeps its `@` so the declaration spells exactly what attachment sites write. Field types are limited to the const-representable set (`ctrl.comptime/CT58`): primitives, `string`, enums and fixed arrays of these. No methods, no `extend` blocks |
| **AN3: Attachment checks as construction** | `@name(args)` type-checks exactly like the struct literal `name { args }` — non-defaulted fields required, names checked, values must be comptime constants |
| **AN4: No duplicates** | Attaching the same annotation twice to one item is a compile error. Repetition wants are served by an array field: `@alias(names: ["a", "b"])` |
| **AN5: Reserved names** | Compiler-known annotations (`@rename`, `@default`, `@no_serialize`, `@native`, `@test`, `@resource`, `@call_text`, `@call_location`, …) are reserved. User annotations resolve by normal name resolution — module-scoped, importable. A dependency's is written the way any of its names is: `@liba.validate(…)` after `import liba`, `@v.validate` after `import liba as v`, or `@validate` after `import liba.validate`, and `has<liba.validate>()` reads it |

<!-- test: skip -->
```rask
annotation @validate { min: i64 = 0, max: i64 }

struct Order {
    @validate(max: 100)
    quantity: u32
}
```

**AN2 is deleted** — it was an `on struct, field, …` targets clause making misplacement a compile error. Placement is not the compiler's call: an annotation is data, and which items a reader cares about is the reader's business (Principle 5, *Information Without Enforcement*). The clause also cost a bespoke sub-grammar — `on` plus six target words that mean nothing anywhere else in the language. If misplaced metadata proves to be a real problem it returns as a lint, not syntax. The ID is not reused.

## Reading

| Rule | Description |
|------|-------------|
| **AN6: Two operations** | On reflect items (fields, variants, methods, the type itself), both comptime-only: `item.has<A>()` → `bool`, and `item.get<A>().field`, which reads one field of the attached value. Both name the annotation as a type argument — a reader asks about an annotation it knows |
| **AN7: Pure data** | Annotations carry no behavior — no conformances, no dispatch, no processor hooks. Whatever an annotation "does" is ordinary code in the library that walks it |
| **AN8: A projection, not a value** | An annotation name is not a type: `indexed` in a parameter, field, return, `let` or type-argument position is a compile error. `get<A>()` therefore has no result you can bind — only `.field` on it, which splices as a constant. Reading an annotation an item doesn't carry is an error at the read, naming `has<A>()` as the guard |

**The third operation is cut.** AN6 used to also list `item.annotations`, a
comptime array of everything attached, "for generic tooling". It can't do
anything. Enumerating gives you names, and a name can't be turned back into the
type argument `has`/`get` need — types reach comptime code only as generic
arguments (`ctrl.comptime/CT66`), which is what keeps reflection answers stable
while evaluation runs. So a walker gets a list of handles it cannot dereference;
the only thing left is printing the names. Acting on an enumerated annotation
needs the loop to bind a *type* per iteration and re-check the body against it —
comptime dispatch, Gap 3 in [macro-story.md](../analysis/macro-story.md). If the
enumeration is ever wanted it arrives with that, not before. AN6 keeps its ID;
it's a narrower rule, not a retired one.


<!-- test: skip -->
```rask
func check<T>(value: T) -> void or ValidationError {
    comptime for field in reflect.fields<T>() {
        comptime if field.has<validate>() {
            let max = field.get<validate>().max
            if value.(field.name) as i64 > max {
                return ValidationError.new("{field.name} over {max}")
            }
        }
    }
    return void
}
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Annotation on a generic struct's field | AN3 | Values are constants — identical across instantiations, read per monomorphized type (`std.reflect/R5`) |
| A module `const` as an argument | AN3 | A comptime constant, so it fills a field of its own type: `@validate(max: LIMIT)` with `const LIMIT: i64 = 100`, a dependency's public const too. An untyped const reads like the literal it folds to; one with no type whose value the compiler can't fold is an error. `get<A>().max` reads the constant's value |
| `comptime if` around an attachment | AN3 | Not allowed — annotations are source-declared facts (`ctrl.comptime/CT65` spirit), not conditional |
| `comptime if item.has<A>()` guarding a `get<A>()` | AN6 | The guard has to be *comptime* — a runtime `if` on the same test leaves the untaken branch's reads to be resolved, and a field without `A` has nothing to read |
| Two packages declare `validate` | AN5 | Two annotations. `@liba.validate(max: 3)` and `@libb.validate(min: 1)` can sit on the same field, and `has<liba.validate>()` answers only for the first |
| `@validate` after a plain `import liba` | AN5 | Compile error — `import liba` binds the package, not its names (`structure.modules/IM1`). The fix is `@liba.validate`, or `import liba.validate` |
| `@x.validate` where `x` names no package exporting it | AN5 | Compile error at the attachment |
| `get<A>()` on an item without `A` | AN8 | Error at the read — guard with `comptime if item.has<A>()`. Not catchable when the item is written: which item a `comptime for` binding is on is only known once the loop unrolls |
| `let r = field.get<A>()` | AN8 | Compile error — there is no type to bind it to. Project a field instead: `field.get<A>().max` |
| Annotation field of annotation type | AN1 | Compile error — not in the CT58 set |
| Annotation declared `public` in a dependency | AN5 | Importable, attachable and readable, defaults included. The dependency's own attachments of it, and its own `has<validate>()`, mean its declaration too |

## Error Messages

**Unknown or missing field [AN3]:**
```
ERROR [type.annotations/AN3]: missing field `max` in `@validate`
   |
4  |  @validate(min: 1)
   |  ^^^^^^^^^^^^^^^^^ `max` has no default and must be given

FIX: @validate(min: 1, max: 100)
```

---

## Appendix (non-normative)

### Rationale

**AN1 (one shape, no clauses):** The declaration reads like a struct because it
is one. Every extra clause is a word someone has to learn for this construct
alone — the first draft was `annotation name on field`, four bare words where
only context told you which two were keywords. The sigiled name fixes that
ambiguity; deleting AN2's targets clause removes the rest. The CT58 field-type
limit is what lets attached values splice as constants and read identically in
every instantiation, and forbidding methods keeps annotations inert — a method
on an annotation is behavior sneaking back in.

**AN8 (why there is no annotation value):** AN3 says you can't construct one, so
a variable of annotation type is a slot nothing can ever fill — the type checker was
happily accepting `func peek(a: indexed)`, a function that could never be called. Two
ways out: let annotations materialize as ordinary structs, or let them not exist at
runtime at all. Materializing them means a type users can't construct but can copy,
store in a Vec and return — the non-construction rule would be a formality. So they
don't exist: `get<A>()` is a projection, `field.get<A>().max` splices the constant `3`,
and the annotation itself never reaches MIR. This also matches how `field.name` already
works — no FieldInfo struct is ever built natively either; the members splice.

**AN7 (not interfaces, no processors):** An interface is a behavior contract; an annotation is a
data record. Java's annotation processors put behavior in the metadata layer and got a
second compilation model for it. Here the reader owns the behavior — the whole checking
story is AN3's construction check, done by machinery that already exists.

**Semver note:** Removing a public annotation from a public type is an API change —
downstream walkers silently change behavior. Same class as removing a field; release
tooling should flag it.

### See Also

- [Comptime](../control/comptime.md) — `comptime for` residue, CT58 splice set
- [Reflect](../stdlib/reflect.md) — the items annotations hang off (`std.reflect`)
- [Encoding](../stdlib/encoding.md) — the compiler-known field annotations this generalizes
- [Macro story](../analysis/macro-story.md) — the gap analysis this came from
