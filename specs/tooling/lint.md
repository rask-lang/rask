<!-- id: tool.lint -->
<!-- status: decided -->
<!-- summary: Convention enforcement for naming, idioms, and style -->
<!-- depends: tooling/warnings.md, compiler/effects.md -->

# Lint

`rask lint` checks naming conventions, idiomatic patterns, and style rules. Operates on the AST after parsing and type checking — not formatting (that's `rask fmt`), but semantic checking.

## Naming Conventions

Enforce the naming table from [canonical-patterns.md](../canonical-patterns.md#required-naming-patterns-stdlib). The linter reads method signatures and validates names match behavior.

| Rule | Check | Severity | Scope |
|------|-------|----------|-------|
| **N1: from** | `from_*` returns `Self` or `Self or E` | warning | extend blocks |
| **N2: into** | `into_*` has `take self` (consuming) | warning | extend blocks |
| **N3: as** | `as_*` doesn't allocate (heuristic: returns reference or primitive) | warning | extend blocks |
| **N4: to** | `to_*` doesn't consume the source — `take self` makes it `into_*` | warning | extend blocks |
| **N5: is** | `is_*` returns `bool` | error | extend blocks, standalone funcs |
| **N6: with** | `with_*` returns `Self` | warning | extend blocks |
| **N7: try** | `try_*` returns `T or E`, or `T?` when there is no error to report | error | extend blocks, standalone funcs |
| **N8: or_suffix** | `*_or(default)` returns `T` (not `T?` or `T or E`) | warning | extend blocks |

<!-- test: skip -->
```rask
extend User {
    // N5 violation: is_valid returns i32, expected bool
    func is_valid(self) -> i32 {
        return self.score
    }

    // N2 violation: into_string doesn't take self
    func into_string(self) -> string {
        return self.name.to_string()
    }

    // N7 violation: try_parse returns string, expected T or E
    func try_parse(s: string) -> string {
        return s
    }
}
```

## Idiomatic Patterns

Common mistakes the canonical patterns address.

| Rule | Check | Severity |
|------|-------|----------|
| **I1: force-unwrap-production** | `x!` force unwrap outside `test` blocks | warning |
| **I2: missing-ensure** | `@resource` type created without matching `ensure` in same scope | warning |
| **I3: duck-interface** | Any `duck interface` declaration (`type.generics/DT3`) — names the harden step and the types that already match | warning |
| **I4: inferred-signature** | A non-public function `rask annotate` labels as an inferred signature (`tool.annotate/AN3`): a parameter type, a return type other than exactly `void`, a bound, or an error type (`or _`, `type.errors/ER39`) left out, or a private method whose `mutate self` or `take self` was inferred (`type.gradual/GC9`). A fully typed function returning nothing (`func main()`) and a conformance method (`type.gradual/GC24`) aren't sketches. The message lists the copies that exist (`type.gradual/GC11`) | warning |
| **I5: equality-absent-check** | `x == none` / `x != none` on an optional — the branch test is `x is none`, presence is `x?` (`type.optionals/OPT15`) | warning |

I6 is a style limit, not a language one. Context clauses bubble: every callee's
contexts appear on its callers, so a deep call chain accumulates them until the
signature stops saying what the function takes and starts listing what the
program owns. Four is sometimes the honest shape, which is why it's a lint —
the three ways out (group them into a struct, pass the fields the body actually
uses, split the function) are a choice the author has to make.

I3 and I4 both say "this was a sketch — is it still?" Neither is about correctness: the code type-checks fine either way, and neither blocks anything. They fire on the two constructs whose whole point is being temporary, so that "we'll harden it later" has something reminding you. Both are suppressible per SU1 when the sketch is deliberate.

Neither rule is scoped to a kind of package. A lint only speaks when someone runs `rask lint`, so a throwaway directory is already quiet; scoping I4 to libraries would also keep it quiet in every application, which is most of the code anyone reviews. A project that runs `rask lint` in CI is saying it wants sketches out of main, and gets that.

## Style

| Rule | Check | Severity |
|------|-------|----------|
| **ST1: snake-case-func** | Function names are `snake_case` | warning |
| **ST2: pascal-case-type** | Type/enum/interface names are `PascalCase`. The first letter is a compile error already (`type.structs/S1a`); this is the rest of the casing. An empty struct is exempt — it declares no data, so it's a namespace (`struct net { }`, which `extend net { … }` hangs off) or a compiler-provided type spelled to match a builtin (`cstring`) | warning |
| **ST3: public-return-type** | Public functions have explicit return type annotations | error |

## Suppression

| Rule | Description |
|------|-------------|
| **SU1: Item suppress** | `@allow(rule_id)` on any item suppresses that rule for the item |
| **SU2: Block suppress** | `@allow(rule_id)` on an `extend` block suppresses for all methods inside |

<!-- test: skip -->
```rask
@allow(naming/is)
func is_custom_check() -> i32 {
    return 42
}

@allow(naming/into)
extend LegacyAdapter {
    func into_string(self) -> string {
        return self.data.to_string()
    }
}
```

## Rule Selection

| Rule | Description |
|------|-------------|
| **RS1: Filter** | `--rule <pattern>` runs only matching rules (e.g., `naming/*`, `naming/is`) |
| **RS2: Exclude** | `--exclude <rule_id>` skips specific rules |
| **RS3: Strict** | An error fails the run (exit 1); a warning doesn't. `--strict` fails it on warnings too, for CI that keeps a rule's findings out of main |

## Fixing

| Rule | Description |
|------|-------------|
| **FX1: Fix what needs no choice** | `rask lint --fix` rewrites the source for every finding whose fix is mechanical, and prints the rest as usual. It never stops at the first finding it can't fix |
| **FX2: One copy, one signature** | For I4, a function with exactly one copy gets that copy's types written: each untyped parameter's type, the return type unless it's exactly `void`, the error union in place of `_`, and the inferred mode (`mutate` or `take`) before `self`. It reads the same type data `rask annotate` shows (`tool.annotate/AN3`), printed as source in the function's scope: a type the file doesn't import gets its import added, and a type parameter the copy has from a generic caller (`type.gradual/GC23`) is declared on the function with the caller's bound |
| **FX3: Several copies, one generic** | A function with several copies gets a type parameter wherever the copies' types differ. The copies' parameter types are lined up part by part, so `Vec<i64>` and `Vec<string>` give `Vec<T>`. Each differing part gets its own parameter first, since two parts that happen to vary together in today's callers aren't a contract; they share one only when separate parameters can't be written (the return type differs like both) or don't check. A part the return type or error union differs in takes the parameter that differs the same way; when none does, or several do, the function is listed. Each type parameter's bound is chosen by `type.gradual/IS2`: the interfaces that cover what the body calls on it, and the bounds of any generic function it's passed to, are tried from the one that claims least, then each again with `+ Copy` when every copy's type copies (a body that returns a parameter it also read needs it), and the first that checks is written; none when the body calls nothing on it. `--fix` runs in rounds until a round writes nothing, so a caller of a function the last round made generic picks up that function's bound When no candidate checks, or two that claim equally little both do, the function is listed with the methods the body needs and the candidates, and a person picks. A function nothing calls has no copy to write (`type.gradual/GC17`); it's listed as uncalled |
| **FX4: A fix keeps the program** | The package is checked again with the fixes in before anything is written, and a fix that stops it checking is left out while the others are kept. A generic that doesn't check is listed with the error: the copies checked at types the bound doesn't say enough about (a literal the body builds, a method no interface requires), and a person writes it. A single copy whose written signature doesn't check is listed the same way, with the error |

```
$ rask lint --fix src/
fixed src/game.rk:12  func damage(p: Link<Player>, amount: i32)
fixed src/game.rk:30  func heal(mutate self, amount: i32) -> i32
fixed src/game.rk:41  func largest<T: Comparable + Copy>(a: T, b: T) -> T
warning[idiom/inferred-signature]: `count` needs a decision: no interface requires `len`
  count: (Vec<i32>) -> usize, (string) -> usize
3 fixed, 1 needs a decision
```

## Error Messages

```
ERROR [tool.lint/N5]: `is_valid` must return `bool`
   |
3  |     func is_valid(self) -> i32 {
   |          ^^^^^^^^ returns `i32`, expected `bool`

FIX: change return type to `bool`, or rename to remove the `is_` prefix
```

```
WARNING [tool.lint/N2]: `into_string` should take ownership of self
   |
8  |     func into_string(self) -> string {
   |          ^^^^^^^^^^^ `into_*` methods consume the value

FIX: change `self` to `take self`, or rename to `to_string`
```

```
WARNING [tool.lint/I3]: `Frobber` is a duck interface
   |
12 |  duck interface Frobber {
   |  ^^^^ matched by shape — no conformance declarations anywhere
   |
WHY: duck interfaces are for sketching — nothing states this contract, so a
     type can start or stop matching it silently.

FIX: delete `duck`. 3 types already match by shape; the "harden duck interface"
     quick action generates their conformance declarations. Or keep the
     sketch — `@allow(idiom/duck-interface)` silences this.
```

## JSON Output

`rask lint --format json` produces structured diagnostics:

```json
{
  "version": 1,
  "file": "src/user.rk",
  "success": true,
  "diagnostics": [
    {
      "rule": "naming/is",
      "severity": "error",
      "message": "`is_valid` must return `bool`, found `i32`",
      "location": {
        "line": 3,
        "column": 10,
        "source_line": "    func is_valid(self) -> i32 {"
      },
      "fix": "change return type to `bool`, or rename to remove the `is_` prefix"
    }
  ],
  "error_count": 1,
  "warning_count": 0
}
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| `is_*` on standalone func | N5 | Still checked (not just extend blocks) |
| `try_*` on standalone func | N7 | Still checked |
| `@allow` on item overrides block | SU1 | Item-level wins over block-level |
| Private `from_*` method | N1 | Still checked — conventions apply regardless of visibility |
| `into_*` with `mutate self` | N2 | Violation — must be `take self` |

---

## Appendix (non-normative)

### Rationale

**N2 (into consumes):** `into_*` implies conversion that destroys the original. If it borrows `self`, the caller might think the original is consumed when it isn't. Flagging this prevents subtle ownership confusion.

**N5/N7 as errors, not warnings:** `is_*` returning non-bool and `try_*` answering neither way are strong enough contract violations that they should block — callers rely on these naming conventions for correctness assumptions.

**N4 tests consumption, not the type.** It used to warn when `to_*` returned
`Self`, which reads plausibly and is wrong: the prefix family is about cost and
ownership, not about changing type — `as_*` is free, `to_*` allocates, `into_*`
takes the source away. `canonical-patterns` gives `to_lowercase()` as its
example of a `to_*`, and a string's lowercase is a string. The old rule fired on
all six case mappings in the stdlib and on nothing else. What the canon does
call a violation is a `to_*` that consumes its source, and that is what the rule
checks now.

**N7 accepts `T?`.** It demanded `T or E` for a while, and reported `Shared.try_read` — which the sync spec defines as yielding `none` when contended (`conc.sync/R3`) — as an error for following its own spec. A `try_*` that fails for exactly one reason has nothing to put in the `E`: an error type carrying "someone else holds the lock" tells the caller what they already know from the shape of the call. `type.errors` draws the line there, and the rule follows it now. What it still catches is the case worth catching, a `try_*` that answers a bare `T` or a bool and makes the caller guess.

**ST3 (public return type):** Public API signatures are documentation. Forcing explicit return types makes the API surface readable without hovering or inference.

**No purity lint.** There used to be four rules here (P1–P4) checking an `@pure` claim on a Rask function against its inferred effects. Nothing ever built them, and nothing needs them: the IDE already shows every function's effects (`comp.effects/IDE1`), so a hand-written claim beside the inferred one adds nothing but a second thing to keep right. The only purity mark left is `@memory_only` on a C declaration, where there is no body to infer from (`comp.effects/INF5`).

### Patterns & Guidance

**Lint vs warnings:** Lint rules (`naming/is`, `idiom/force-unwrap-production`) enforce conventions. Compiler warnings (`unused_variable`, `unreachable_code`) flag likely bugs. Both use `@allow` for suppression but different ID namespaces.

**CI usage:**
```
rask lint src/                        # all rules
rask lint src/ --rule naming/*        # naming only
rask lint src/ --rule naming/is       # single rule
rask lint src/ --exclude idiom/force-unwrap-production
rask lint src/ --rule idiom/inferred-signature --strict   # no sketches in main
```

### Future

- **Custom rules** — project-level lint configuration in `rask.toml`
- **More fixes** — FX1 for the syntactic rules with one obvious fix

### See Also

- `tool.warnings` — compiler warnings (`rask check`)
- `tool.describe` — module API schema
- `comp.effects` — effect inference, shown as IDE ghost text
- [canonical-patterns.md](../canonical-patterns.md) — naming convention source
