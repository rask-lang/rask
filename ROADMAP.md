# Rask Roadmap

**A version ships when a number a script prints hits its target.** Not when a
list feels done.

Bugs are [GitHub issues](https://github.com/rask-lang/rask/issues). Unscheduled
work is in [TODO.md](TODO.md).

## Why this shape

The old roadmap answered "what next" and never "when is this finished", so
everything was 60–90% done and nothing was shippable. It also kept two
scoreboards — "no tracked bugs" counted the suite's registered backlog, which
was five, while forty bug issues were open — and the status line quoted the
flattering one.

The thing that has actually worked here is making a claim measurable. The leak
gate reported zero for months because it grepped output `rask test` was throwing
away; once it measured honestly it said 173, and 173 became 31 within a release.
A macOS job that compiles the runtime found three bugs on its first morning. The
book gate stops chapters rotting. Every time a claim became a number, the number
moved.

So each version below is one theme and one number. Nothing else goes in it.

**The rule that makes it finish:** a bug found inside the current version's theme
joins that version. A bug outside it goes to the backlog and does **not** delay
the release. The theme has to be narrow enough to close and wide enough that
closing it means something.

## Where things stand

Measured 2026-11-30 on `dfca0cb4`. Re-measure these rather than trusting them;
each line names the command.

| Measure | Now | Command |
|---------|-----|---------|
| Suite programs agreeing on both backends | 1071 green, 9 registered red (4 fail on both backends) | `tests/differential.sh` |
| Programs that leak | 0, with 0 deferred; 6 not measured (build fails) | `tests/leak_gate.sh` |
| Matrix cells clean on both backends | 281 of 281, 0 red, 25 pairs skipped | `tests/matrix/run.sh` |
| Programs memcheck finds an error in | 1 known-bad (#1588), 0 new, 6 not measured | `tests/memcheck_gate.sh` |
| Concurrency files TSan reports a race in | 0 of 141 | `tests/tsan_gate.sh` |
| Soak programs within their thread budget | 6 of 6 | `tests/soak_gate.sh` |
| Concurrency files clean under sim | 141 of 141 at 20 seeds locally (CI runs 100), 49 exempt | `tests/sim_gate.sh` |
| Examples with a pinned golden | 38 of 38 | `tests/examples_gate.sh` |
| Runtime builds under the other compiler | clean (3 warnings) | `tests/clang_gate.sh` |
| Stdlib items a spec promises that exist and run on both backends | 873 of 873 | `tests/stdlib_coverage_gate.sh` |
| v0.7 restated-fact sites | 4, 0 to go | `cargo test --release -p rask-cli --test one_owner_sites` |
| Open bugs | 188 labelled `bug`, of 286 open issues | issue search |
| Open design questions | 18 labelled `design` | issue search |

Prototypes (9 agree), projects (25 ok), formatter round-trips, the HTTP server,
the agent benchmark (19 green) and `cargo test --release` (1737 passed, 0
failed) were re-run too. All green. The tour, book and spellings gates were not
re-run this pass.

**The bug count fell for the first time in three passes.** 197 became 188: 31
filed since 2026-11-23, 40 closed. The leak ledger is empty: #1609 closed on
11-24 and `known_leaks.txt` has no entries.

The six "not measured" programs are registered red files that don't build. The
gates can't see them until they do.

## Shipped

Each version shipped the day its gate hit its target. The full story of each is
in git history and its issues; what's worth carrying forward is below.

- **v0.3, memory is settled** (2026-09-18). `tests/leak_gate.sh` at 0. The gate
  runs suite files as `test` blocks, so a leak that only shows in `main` is
  invisible to it (#1213 lived there). `tests/memcheck_gate.sh` came with it and
  found a live bug in its first minute. #882 stays open for one cell: a resource
  crossing a task boundary when the task panics.
- **v0.4, a value works in every position** (2026-09-22). `tests/matrix/run.sh`
  green. The lesson: the holes were never a wrong rule, always a position nobody
  had listed, and crossed cells were caught by fixing uncrossed ones.
- **v0.5, concurrency you can trust** (2026-09-30). Fibers, sim on fibers,
  preemption, TSan, soak. Shipped open: #1218 (rare double free, two tasks over
  one `Shared`, won't reproduce on demand) and macOS, which runs tasks on
  threads until it has a kqueue poller. Neither has moved; there is still no
  kqueue code in `compiler/runtime/`.
- **v0.6, the stdlib matches its own spec** (2026-10-22). Coverage gate at 100%
  with an empty gap registry. It has grown since, from 855 promised items to 873,
  and stays at 100%.
- **v0.7, each fact has one owner** (2026-11-30). `one_owner_sites` at its
  target: 4 sites, 0 to go, down from 215 a week before. #1555 deleted codegen's
  hand-written dispatch table. Shipped open, outside the gate: #1568's driver
  crate and crate graph, #1564, #1566, #1567, #1569 and the umbrella #1570.
  #1564 and #1566 are now part of v0.8.

## Now: v0.8 — Ownership is decided once, on MIR, and everything runs from MIR

[#2123](https://github.com/rask-lang/rask/issues/2123) has the full case and
the list of open issues each part should close.

**Why this and not more patching.** About 130 of the 185 open bugs come from
three causes, and patching holds the count level without shrinking it: 198, 225
and 248 bugs were filed in September, October and November.

- Who owns a value is decided twice. The checker proves it on the syntax tree
  and the answer is thrown away. MIR has no moves and no parameter modes, so
  native guesses the frees again in five passes, one per kind of value. 65
  issues, 47 of them high.
- Every feature is built three times: the tree interpreter, the comptime
  evaluator and native each handle the whole surface syntax. The reference
  backend can't see a free, so the differential suite is blind to the largest
  bug class.
- Things are found by spelling. Left over from v0.7.

**Three parts, in order. Each has its own number, and the release is cut after
any part whose number stops moving** (see Cadence).

**A. Native frees what the declarations say.** A MIR call carries its callee's
identity and parameter modes (#1564), and each use of a value says whether it
moves or copies. One pass places every free: an owned value is dropped where
its scope ends unless it moved. The per-kind passes (`container_drop.rs`,
`interface_drop.rs`, the drop half of `closures.rs`, the ownership half of
`rc_insert.rs`) and the body-reading that feeds them are deleted.
*Number:* suite programs clean under the leak and memcheck gates with the old
passes switched off, out of all of them. Baseline 2026-12-03: **250 of 1080**.
**Done** 2026-12-03 at **1074**, the other six being ledgered failures, and the
old passes are deleted.

**B. The ownership check runs on the same MIR.** MIR gets built for every
function before generics are expanded, which is the hard part: lowering is tied
to concrete layouts today. The check then reads the same moves the free pass
reads, so the two can't disagree, and a move in a `catch` arm or a match guard
is just a move. The syntax-tree walk in `rask-ownership` is deleted.
*Number:* programs in `tests/suite` and `tests/compile_errors` where the MIR
check gives the verdict the fixture expects. Baseline 2026-12-04, with only the
move rule ported: **1081 of 1170** (suite 1078 of 1078, compile_errors 3 of 92;
29 of 422 ownership markers answered). 2026-12-05: **1230 of 1230**, and
`rask check` gives the MIR verdict. 2026-12-10: the facts the walk still worked out for lowering
moved into the checker, and `rask-ownership` is gone (#2171).

**C. Comptime and `rask run` execute MIR.** Folds in #1556. Decided
2026-12-16: `rask-miri` grows into a MIR interpreter that works on real memory
and calls the C runtime, not a JIT of the native code. It can compute comptime
values with the target's layouts, it can be built for wasm so the playground
keeps an in-browser engine, and it tracks allocations, so a double free is a
named error on the reference path. Comptime moves first, then `rask run`, then
the playground. `rask-interp` and `rask-comptime` are deleted.
*Number:* suite programs whose `rask run` output comes from MIR.
*Cost, accepted:* no independent second implementation. A lowering bug is wrong
on both paths and only an assertion catches it.
**Done** 2026-12-18: comptime, `rask run --interp` and the playground all run
MIR through `rask-miri`, so every suite program's interpreted output comes from
MIR. The playground is `rask-miri` and the C runtime built for wasm64, with
`spawn` tasks taking turns on the browser's one thread (#2344). `rask-interp`
and `rask-comptime` are deleted.

**All of it ships as v0.8**, parts C and identity included (decided
2026-12-16). The corpus in #2123 is part of the gate: each issue there closes
when a suite file holds it, and 2026-12-16's sweep found 32 that A and B had
fixed and nobody closed.

**Beside it:** identity. #1564's other half, #1566, #1856, and packages told
apart by declaration id instead of by renaming `Cat` to `Cat_libpkg`.

**Not in it:** speed. See the LLVM position below.

## Cadence

A version ships the day its gate hits its target. Not on a date, and not when
the list feels done.

If the gate number stops moving across a run of merged work, the theme was too
wide. Cut what's green, ship it, carry the rest into the next version. A theme
that can't close is a planning mistake, not a work mistake.

**Release more often than feels necessary.** Nobody depends on this yet, so a
release costs nothing — and it buys the only end-to-end test there is. v0.2.0's
smoke step caught five bugs that twelve green gates had missed, and every one of
them had been sitting in `main` for months.

**Run the release build nightly, and throw the artifacts away.** Not a published
nightly — there's nobody to download it. This is a gate: the `build` job's two
legs on a schedule, each binary compiling a hello-world from an empty directory,
nothing uploaded.

It earns its place on a narrow but real gap. Of the five breaks that held v0.2.0
up, three are now caught on every PR — two by the macOS runtime job, one by the
clang gate. The other two only showed up when a packaged binary *linked a
program* on macOS, and nothing does that outside the release workflow. So they
waited for release day, having sat in `main` for months.

macOS runners bill at 10×, so this is a real cost — roughly an hour of billed
macOS time a night. Yesterday cost five pull requests and a day.

A published rolling `nightly` prerelease is the obvious next step once someone
wants to try `main` without building it. Not yet.

## v1.0

Years away, and it isn't a date — it's a promise that what's in `specs/` won't
change under you.

[CLAUDE.md](CLAUDE.md) currently says the opposite: nothing is stable, backward
compatibility is never a reason for anything. That's the right setting for now,
and v1.0 is exactly when that sentence has to change. Which is why it can't be
scheduled — only earned. What has to be true first:

- **`specs/` has stopped moving.** No normative change across several
  consecutive releases, measured with `git log specs/` rather than by feel. This
  is the real gate and the others are downstream of it: a language is 1.0 when
  it has stopped changing, not when it is popular.
- Every design question closed rather than deferred. Eighteen are open, and each
  one is a spec that hasn't stopped moving yet.
- The stdlib at 100% of its own spec, measured.
- No untracked bugs, and nothing registered red without an issue and a decision.

Adoption is not on that list. Zig has Bun, TigerBeetle and Ghostty built on it
and is still 0.x, which settles the question: people shipping real work on a
language says nothing about whether the language is finished. What adoption does
buy is *discovery* — you find out a spec is wrong because someone hit it. Until
there is someone, the validation programs, the agent benchmark and the corpus are
standing in for that, and they are a weaker instrument. Spec stability measured
against a language nobody exercises is stability by neglect.

**The minor number is a counter, not a measure.** Don't try to land v1.0 at a
tidy number, and don't slow down to keep it low. Ship monthly through the years
v1.0 needs and you arrive in the dozens; ship weekly and it's the hundreds.
That's arithmetic, not ambition — 0.50 says nothing bad about a language, and
0.9 would say nothing good.

Don't plan past the next version. v0.9's contents are fiction today.

## Not in any version

**Design questions**: eighteen open issues. They're upstream of features, they
have no gate, and putting them in a version is how a version stops closing. Work
them between releases, or when one blocks a scheduled feature, and say which.

**Patch releases** — a bug that makes the shipped binary unusable gets an x.y.z
off the release branch and doesn't wait for a theme.

## Positions that aren't changing

**No LLVM backend until something measures slow.** The largest class of bug in
this project is the two backends disagreeing — 39% of open bugs when
[#724](https://github.com/rask-lang/rask/issues/724) was written. A third thing
that produces an answer is a third thing that can disagree. Cranelift already
reaches ARM and WASM, so "more targets" isn't the argument; generated-code speed
is, and that's a decision for a benchmark to make.

Until then Rask doesn't claim to be fast. Cranelift's optimizer is light by
design, so matching Go, Rust or Zig on generated code is out of reach on this
backend, and no version before an LLVM one has speed as its theme. v0.8 is what
makes that backend cheap when its turn comes: once MIR states every move and
every free, a backend only translates.

**The five validation programs stay green.** An HTTP JSON API server, a grep
clone, a game loop, a text editor with undo, an embedded sensor processor. Each
is in a gate with its output compared across both backends. When one of these
gets worse, that outranks whatever version is in flight.

## Post-1.0

LLVM if the benchmarks ask for it · macros / `format!` · comptime debugger ·
fuzzing · code coverage · `std.reflect` · inline assembly · pointer provenance ·
`compile_cpp()` · cbindgen wrapper generation · platform-specific deps and
multi-target builds
