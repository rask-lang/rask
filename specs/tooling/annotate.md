<!-- id: tool.annotate -->
<!-- status: in-progress -->
<!-- summary: rask annotate — ghost text materialized as a read-only report for diffs, review, and terminals -->
<!-- depends: compiler/effects.md, memory/parameters.md, memory/closures.md, concurrency/io-context.md, types/gradual-constraints.md, tooling/describe-schema.md -->

# Annotate

`rask annotate` renders source with compiler-inferred information set beside each line — the same information IDEs show as ghost text, for the surfaces that have no ghosts: diffs, PR review, pastebins, grep output, terminals.

This closes the gap principles 7 and 9 leave open: the compiler knows, tooling shows — but code is mostly *reviewed* in places where "tooling" meant only the IDE. One command, one renderer, three outputs: annotated source (default), annotated diff (`--diff`), machine-readable sidecar (`--json`).

Annotations are computed when displayed and stored nowhere — the same lifecycle as ghost text. Nothing is run "before" a PR and nothing annotate produces lives in the repository.

## The Command

| Rule | Description |
|------|-------------|
| **AN1: View, not state** | Output goes to stdout, computed at display time. `rask annotate` never writes files, and its output is never an input to anything but eyes and the `--json` consumers |
| **AN2: Report, not source** | Output is a line-numbered report (diagnostics-formatter style) with annotations in a right-hand gutter. It is deliberately **not** valid Rask — it cannot be committed, hand-edited, or left to go stale, and no comment form is reserved for it |
| **AN3: One renderer** | Label text is shared with the IDE ghost layer, verbatim, from one layer both read: `[blocks]` from `comp.effects`, `[moves: x (T)]` from `mem.closures`, `moves x` from `mem.parameters`, the copies from `type.gradual/IS3`. Annotate introduces no vocabulary of its own |
| **AN4: Deterministic** | Same source + same compiler → byte-identical output. Multiple annotations on one line render in fixed order — call-site modes, captures, match modes, inferred signature/context, effects, pause — joined with ` · `. Labels on different expressions of one line go in source order |
| **AN5: Clean check required** | Annotation data comes from the type-check, ownership, and effect passes. A file that doesn't check prints diagnostics instead |

```
$ rask annotate src/round.rk

src/round.rk
   1 | func damage(p, amount) {                     « damage: (Link<Player>, i32)
   2 |     p.hp -= amount
   3 | }
   4 |
   5 | func run_round(seed: i32) -> void or Error { « [blocks]
   6 |     mut player = Player.new(seed)
   7 |     apply_damage(mutate player, 10)
   8 |     let report = try http.post(STATS_URL, player.encode())
   9 |     finish(report)                           « moves report
  10 |     spawn { archive(player) }.detach()       « [moves: player (Player)]
  11 | }
```

## What Gets Annotated

Not every ghost earns a place in a diff. The cut:

| Rule | Description |
|------|-------------|
| **TR1: Review tier (default)** | Information where a wrong assumption changes what the code does to data or to the outside world: consumption, I/O, what a closure carries off, hidden dependencies |
| **TR2: Full tier (`--all`)** | Everything the IDE ghosts, including pure comprehension aids — types, scopes, optimizer decisions |
| **TR3: Proved only** | Annotate shows what the compiler proved, never what it guessed. `type.gradual/IS3` applies verbatim: an untyped function renders as the copies that exist, never as an interface name guessed from shape |

| Information | Rendering (source spec) | Tier |
|-------------|------------------------|------|
| a move at a take call site | `moves user` (`mem.parameters`; `mutate` is in source per PM4 — never annotated) | review |
| Effects on function definitions | `[blocks]`, `[blocks, async]`, … (`comp.effects` Ghost Text Format) | review |
| Carrying closure captures | `[moves: name (T)]`, `[copies: name (T)]` (`mem.closures`) | review |
| Consuming match arms | `[takes]` on a `match` whose arm hands the variable or field it matches on, or a payload bound from it, to a new owner (`type.enums`). One word for one fact: whether the value was linear or `self` changes nothing a reviewer does with it | review |
| Inferred private signatures | the copies on the `func` line: `count: (Vec<i32>) -> usize, (string) -> usize` (`type.gradual/IS3`), sorted by their text so reordering calls changes nothing. An untyped function nobody calls has no copies (`type.gradual/GC17`) and shows `count: no callers`. A method whose bare `self` was inferred as `mutate self` or `take self` (`type.gradual/GC9`) shows it first: `damage: (mutate self, i32)`. A function whose parameters are all typed, whose `self` (if any) is written or only read, and whose inferred return type is exactly `void` isn't a sketch (`func main()`), so it gets no label; nor does a conformance method, which takes the interface's types (`type.gradual/GC24`). `-> T or _` leaves the error type out (`type.errors/ER39`), so it is labelled | review |
| `[pure]` | (`comp.effects`) — on every function it is noise; a function that stops being pure shows in a diff as `[pure] → [blocks]` | full |
| Pause points while a lock is held | `⟨pauses⟩` on a call that can pause inside a `with` block that locks a `Shared` (any strategy but `Local`, which takes no lock), not counting closures written there (`conc.io-context`) | review |
| Other pause points | `⟨pauses⟩` (`conc.io-context`) | full |
| Inferred binding types | `: Vec<string>` | full |
| Pointing closure captures | `[borrows: …]`, `[inline]` (`mem.closures`) | full |
| Borrowing match arms | `[borrows]`, `[mutates]`, `[reads]` (`type.enums`) | full |
| Borrow scopes / views | `[view: until line N]`, `[bound: lines N-M]` (`mem.borrowing`) | full |
| Optimizer decisions | `[clone elided → move]`, `[rc elided]`, `[fused loop]` | full |
| Parameter names at positional calls | `name:` ghosts (`SYNTAX.md`) | full |

The tier line is the same rule that keeps CORE_DESIGN's visibility bands honest: anything that mutates, consumes or does I/O must be recoverable without an IDE, and so must a pause with a lock held — so it's review tier here. A mutated argument needs no label: `mutate` is written at the call. A mutated receiver isn't marked at the call (PM4 marks arguments), so an inferred `mutate self` is labelled on the method.

## Diff Mode

The PR-review case. `rask annotate --diff <rev>` takes a git revision and annotates the change, not the whole tree.

| Rule | Description |
|------|-------------|
| **DF1: Changed lines** | Output renders the diff hunks against `<rev>` with review-tier annotations in the gutter on added and context lines. A function whose effects or copies differ from `<rev>` shows `before → after` on its `func` line, or on the hunk's header when the hunk edits the body without showing the `func` line |
| **DF2: Drift** | After the diff, a `drift:` section lists functions whose effects or copies *changed* though no hunk touches their body: a caller whose effects moved because a callee changed, or a function with a new copy because a caller passes a new type. `via` names the functions it calls directly whose effects changed too; a copy's cause is a caller, so it has none |
| **DF4: Both sides check** | The code at `<rev>` is checked as well. If it doesn't check, the hunks still print and the drift section says it wasn't computed. A file new since `<rev>` has nothing to drift from |
| **DF3: Diffable elaboration** | Because output is deterministic (AN4), CI can also diff two full `rask annotate --all` runs directly — the "elaborated view" is this command's output, not a separate artifact |

```
$ rask annotate --diff main src/

src/config.rk @@ -12,4 +12,5 @@
 -12  | func load_defaults() -> Config {
 +12  | func load_defaults() -> Config or Error {    « [pure] → [blocks]
 -13  |     return Config.builtin()
 +13  |     let data = try fs.read_text(DEFAULTS)
 +14  |     return try Config.parse(data)
  15  | }

drift: unchanged lines whose meaning changed
  src/server.rk:41  handle_request — [pure] → [blocks]  (via load_defaults)
```

DF2 is the piece even an IDE reviewer doesn't get: the IDE ghosts the buffer you have open, not the callers three files away whose behavior your change just altered.

### Report sections

A reviewer also asks questions that aren't about one line: did the public API change, did this add a way for the task to die, did it add `unsafe`, does the package now touch the disk, the network or another program, did someone loosen a claim while changing the code it checks. Each already has a command that answers it for one revision. Diff mode answers it for the change, in a section after the drift. A section with nothing in it isn't printed. All five are review tier: each is something a wrong assumption ships past review.

| Rule | Description |
|------|-------------|
| **DS1: API** | `api:` lists the lines of the package's public API (`tool.describe/AF1`, the text `rask api --write` keeps in `rask.api`) that the change removes or adds, as `rask check` reports a stale `rask.api`. Both sides are worked out from the code at the two revisions, so a stale or missing `rask.api` changes nothing here. A loose file has no API and no section |
| **DS2: Panics** | `panics:` lists the sites the change adds that end the task on purpose: `x!`, `panic()`, `todo()`, `unreachable()` (`ctrl.panic/S1`, `S2`). Sites at the two revisions are matched on kind and source text (whitespace collapsed), wherever they are, so moving, re-indenting or renaming a function adds none. A site with no match at `<rev>` is added; of several alike, the ones on lines a hunk adds are the added ones. Each shows the line it is reported at (`ctrl.panic/S6`: the `!` for a force), its function and its source text. `*_test.rk` files don't count: their code runs only under `rask test`. Panics the code doesn't write (overflow, an index out of bounds) and callers that newly reach a site wait on panic tracking as an effect (#2128) |
| **DS3: Unsafe** | `unsafe:` lists the unsafe operations (`mem.unsafe`) the change adds, matched as DS2 matches, each with its function, category and source text. The categories: `pointer dereference`, `pointer write`, `pointer arithmetic`, `pointer method` (a raw pointer's own methods, like `read` or `offset`), `extern call`, `unsafe function call`, `transmute`, `union field access`, `unchecked arithmetic` |
| **DS4: Reach** | `reach:` lists, per package, the first use of the disk, the network, a subprocess or C: an import of `fs` (disk), of `net` or `http` (network), `os.Command` or an import of it (process), or an `extern` or `import c` (C), where the package at `<rev>` had none of that kind. It shows where it now happens first in file order. The rest of `os` isn't counted: nearly every program reads its arguments or environment. `*_test.rk` files don't count. A new dependency's reach isn't followed: the dependency is its own package, and `rask.toml` shows it in the diff |
| **DS5: Claims** | `claims:` lists what the change edits or removes in the package's claims, when the same change also edits the package's code (a `.rk` file outside the claims sources): a claim (`type.claims`) in its own claims sources (`claims.rk` and the `[claims]` entries given by `path`), a helper function in those sources (a generator or a shared check, `type.claims/CL3`), or a `[claims]` entry given by `git`, whose new `rev` or `branch` swaps every claim in it (`type.claims/W3`). A claim edited on its own is the operator changing what is promised and isn't listed; a new claim only adds a check |
| **DS6: Needs both sides** | Every section compares against `<rev>`. When it doesn't check (DF4), DS1 and DS4 say they weren't computed, as the drift does. DS2 and DS3 fall back to the sites on lines a hunk adds, which a moved function's sites are too. DS5 parses the claims sources and doesn't need them to check |

```
api: public API changed
  - func load_defaults() -> Config
  + func load_defaults() -> Config or Error

panics: added sites that end the task
  src/config.rk:21  port — cfg.get("port").parse<u16>()!

unsafe: added unsafe operations
  src/ring.rk:40  Ring.peek — pointer dereference: *self.buf.offset(i)

reach: the package's first use of the disk, the network, a subprocess or C
  src/config.rk:3  disk — import fs

claims: edited in the same change as the code they check
  claims.rk:12  defaults_parse — edited
  claims.rk:4  helper small_config — edited
```

DS5 is CL2's other half. Keeping claims in their own files lets a repo protect them, but a reviewer who isn't watching the path sees a code change and a claims change side by side and nothing says that one loosened the other. The section says it. Whether the loosening was right is still the reviewer's call.

## JSON Output

| Rule | Description |
|------|-------------|
| **JS1: Versioned schema** | `--json` emits `{version, files: [{file, annotations: [...]}]}` following `tool.describe` conventions (version field, empty arrays over null). A directory has many files. Diagnostics go to stderr, so stdout is the one document |
| **JS2: Annotation record** | `{line, span: [start, end], kind, text, tier}`. Kinds: `param_mode`, `pause`, `effects`, `captures`, `match_mode`, `inferred_signature`, `binding_type`, `borrow_scope`, `optimization`, `param_name` |
| **JS3: Drift record** | `drift: [{file, line, function, kind, before, after, via: [...]}]` beside `files`. Empty without `--diff` |
| **JS4: Section records** | Beside `drift`: `api: [{change, text}]` with `change` `removed` or `added`; `panics: [{file, line, function, kind, text}]` with `kind` `force`, `panic`, `todo` or `unreachable`; `unsafe: [{file, line, function, category, text}]`; `reach: [{file, line, package, kind, text}]` with `kind` `disk`, `network`, `process` or `c`; `claims: [{file, line, kind, name, change}]` with `kind` `claim`, `helper` or `source` and `change` `edited` or `removed`. `compared` is `false` when `<rev>` didn't check: `drift`, `api` and `reach` are then empty for that reason, not because nothing changed, and `panics` and `unsafe` hold DS6's fallback. Without `--diff` none of these keys, nor `compared`, are present |

```json
{
  "version": 1,
  "files": [
    {
      "file": "src/game.rk",
      "annotations": [
        {"line": 3, "span": [40, 44], "kind": "param_mode", "text": "moves user", "tier": "review"},
        {"line": 8, "span": [190, 260], "kind": "effects", "text": "[blocks]", "tier": "review"}
      ]
    }
  ]
}
```

The sidecar is the CI integration point: a PR bot consumes it to decorate the diff the way the IDE decorates the buffer. The bot is a consumer of this schema, not part of this spec.

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Multiple annotated calls on one line | AN4 | Annotations grouped per call, in call order |
| Annotation wider than the gutter | AN2 | Continuation line below (` | « …`), never truncated |
| Generic function effects | TR1 | Definition shows the union across instantiations (`comp.effects/INF1` is per-instance; the union is the honest definition-site summary) |
| Borrow-scope line numbers | TR2 | Source line numbers, which the report already shows — full tier only |
| File doesn't typecheck | AN5 | Print diagnostics, exit nonzero, no partial annotation |
| Hover-only payloads (comptime values, struct layout, loop modes, reflection dumps) | — | Out of scope: point queries, not line facts. They stay IDE/hover territory |

## Error Messages

```
<normal rask check diagnostics>

error: can't annotate src/game.rk: 2 errors above. Annotations come from the type, ownership and effect passes, so the code has to check first
```

---

## Appendix (non-normative)

### Rationale

**This is not "the language needs generated comments to be readable."** The source is readable for what it says — intent, the irreversible actions (`take` in signatures), error flow (`try`), cost (`.clone()`, `spawn`). What annotate recovers is the layer the language *deliberately* keeps out of source (`mem.parameters`, `comp.effects`): call-site mutation, effects, pause points. A reviewer who never runs annotate is exactly where the standing rationale put them — "the signature is one jump away." Annotate removes the jump; it isn't a prerequisite for reading. If practice shows reviewers genuinely can't live without this layer inline, the fix is the syntax door in `mem.parameters` (optional call-site markers), not more tooling.

**Why a report and not comments in the source (`rask fmt --explicit`)?** First draft of this spec emitted valid Rask with `//~` ghost comments appended. Review killed it, correctly, three ways: valid source invites saving, and saved output is a set of claims the compiler no longer checks — stale the moment code changes; hand-edited annotations lie with the compiler's voice; and the marker becomes a reserved comment form policed by a lint. A report format (AN2) forecloses all three structurally instead of by lint — there is nothing to commit, nothing to edit, nothing to reserve. The whole point of the ghost layer is that it's *recomputed*; annotate is a lens you hold up to the code, never a state the code is in.

**Why not call-site markers in the language instead?** That's the standing decision in `mem.parameters` (appendix, "Why no call-site markers"): mark what the checker can't backstop (`mutate`), not what it can (a move), and don't pay per-call ceremony for per-definition contracts. Annotate is the missing half of that argument — the recovery path for the reviewer that rationale used to wave at the IDE for.

**Why fold the "elaborated view" in?** An elaborated module view that reviewers diff instead of raw source was a candidate direction. But a canonical elaboration is exactly what `annotate --all` on a full file already is, given determinism (AN4). A second artifact with its own format would drift from the first.

**The tier cut (TR1).** The review tier is derived from what a reviewer must not be wrong about: does this call destroy my data (`moves`, `[takes]`), touch the outside world (`[blocks]`), or depend on something not in the parameter list (`using`)? Types and scopes help you read faster; getting them wrong doesn't ship a bug past review the same way "didn't know that call was I/O" does.

**Why most pause points are full tier.** A first draft put every `⟨pauses⟩` beside mutation. But a task can be preempted at any safe point (`conc.runtime/P1`), and cancelling a task asks it to stop rather than killing it at a pause (`conc.async/H4`), so a pause marker says nothing about atomicity or cleanup that a reviewer could act on; `[blocks]` on the function already says it does I/O. The one case where it matters is a pause with a lock held: `with` exists to make how long a lock is held visible, and an added `audit(k)` inside it stretches that across I/O with nothing on the line. So that case stays in the review tier until a warning covers it (#528).

**Drift (DF2) is the feature.** Annotated changed lines are convenience — the reviewer could have chased signatures by hand. Effect and signature drift on *untouched* lines is information no reading of the diff can produce, with any tooling, because the affected lines aren't in the diff. It's also cheap: effect inference is already transitive with fixed-point propagation (`comp.effects/FX2`), so "which functions' summaries changed between two revisions" falls out of comparing two effect maps.

**Explicit capture lists on cross-task closures** (the "surface it in source instead" direction): deferred, door open. the escape decision is the compiler's and a carried capture is consumed at its name, `mutate x` captures are already explicit — what's invisible is only capture *membership* and per-variable copy-vs-move, which the review tier covers. Adding explicit capture-list syntax stays possible without breaking anything (it would be optional annotation on existing syntax, same shape as the call-site-marker door in `mem.parameters`).

### Implementation Notes

The span→label layer is the `rask-annotate` crate. `rask annotate` (`rask-cli/src/commands/annotate.rs`) lays its labels out as a report, a diff or JSON; the LSP's `inlay_hints.rs` places the same labels in the editor. Diff mode checks `<rev>` from `git archive` in a temporary directory and compares the two label sets per function.

### Implementation Status

| Label | Status |
|-------|--------|
| Effects, `[pure]` under `--all` | Implemented, report, diff, drift, JSON, editor |
| Inferred private signatures and receiver modes | Implemented, including drift when a copy is added, removed or retyped |
| `moves x` at `take` calls and `take self` receivers | Implemented |
| Carrying closure captures | Implemented |
| `⟨pauses⟩`, review tier with a lock held and full tier elsewhere | Implemented for calls to a known function and for a function handed to a call by name; a call through a closure value isn't seen |
| `[takes]` on consuming matches | Implemented |
| The full-tier rows other than `[pure]` and `⟨pauses⟩` | Not implemented |
| Diff report sections (DS1–DS6) | Implemented. DS2 covers written panic sites only, until #2128 |

### See Also

- `tool.describe` — declared API surface (`rask api`); annotate covers what it deliberately excludes ("Type inference results — only explicitly written types")
- `comp.effects` — effect inference and the ghost label format
- `mem.parameters` — the call-site-marker decision this spec completes
- `mem.closures` — capture list ghost format
- `conc.io-context` — pause point rules
- `type.gradual` — inferred signatures, IS3 honesty rule
