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

## Now: release v0.7 — Each fact has one owner

**The gate is met and nothing is tagged.** `one_owner_sites` reads every
ratchet at its target: 4 sites, 0 to go, down from 215 a week ago. The latest
tag is still v0.6.1. By the cadence rule, v0.7 ships today; notes are in
`release-notes/v0.7.0.md`.

What closed it: #1555 (closed 11-27) deleted codegen's hand-written dispatch
table. Lowering now names each runtime call by its C symbol with its calling
convention on the call, and codegen declares it from the header. #1568's pass
entry points went from 13 to the 4 that are meant to stay (`1f256967`: one
function per pass, the old choice of function is now an argument).

Ships open, outside the gate: #1568 itself (the CLI, LSP and others still
assemble the pipeline by hand, and `rask-mir` and `rask-codegen` still depend
on `rask-check`), #1564 (closure escape analysis reads callee bodies, waiting
on whether a function may keep a closure it only borrowed), #1566, #1567,
#1569, and the umbrella #1570.

## Next: v0.8 — Comptime runs the code the program runs

**Proposed, no gate yet.** [#1556](https://github.com/rask-lang/rask/issues/1556):
compile-time values come from `rask-comptime`, a 3,540-line AST evaluator with
its own copy of the language and stdlib. The program runs from MIR. When the two
disagree the result is a silently wrong constant. The plan is to run comptime on
the MIR interpreter (`rask-miri`, 1,977 lines, used by nothing today) and delete
the AST evaluator.

It leads because #1555 was the one thing it waited on, and it removes a whole
second implementation rather than a class of sites. 50 suite files use
`comptime` and are the corpus it has to keep green.

The gate needs a number before work starts. My candidate: suite files whose
comptime values come from the MIR interpreter, out of the 50, with
`rask-comptime` deleted at 50 of 50.

**Beside it:** #1568's remaining half (one driver crate the tools call; take the
`rask-check` edge out of MIR and codegen) is a good second lane and doesn't
block #1556.

## What came off this list since the last pass

- **#1555 is closed** and its 209-row table is gone; the ratchet that counted it
  was deleted with it. This was the item that led v0.7.
- **#1568's entry point ratchet hit its target** (13 → 4). The issue stays open
  on the driver crate and the crate graph, which no ratchet counts.
- **The last registered leak, #1609, is closed.** A server task answering a
  request no longer leaks its headers (`817af296`).

Ordering changed: v0.7 moved from "in progress" to "release it", and #1556 moved
from "likely v0.8" to next, because the one thing it waited on is done.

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

Don't plan past the next two versions. v0.9's contents are fiction today.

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

**The five validation programs stay green.** An HTTP JSON API server, a grep
clone, a game loop, a text editor with undo, an embedded sensor processor. Each
is in a gate with its output compared across both backends. When one of these
gets worse, that outranks whatever version is in flight.

## Post-1.0

LLVM if the benchmarks ask for it · macros / `format!` · comptime debugger ·
fuzzing · code coverage · `std.reflect` · inline assembly · pointer provenance ·
`compile_cpp()` · cbindgen wrapper generation · platform-specific deps and
multi-target builds
