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

Gates measured 2026-12-28 on `f3c3c37`, issue counts on `c8ac4c8` the same
morning. Re-measure these rather than trusting them;
each line names the command.

| Measure | Now | Command |
|---------|-----|---------|
| Suite programs agreeing on both backends | 1273 green, 2 registered red (both pending features, failing on both backends), 0 known divergences | `tests/differential.sh` |
| Programs that leak | 0, with 0 deferred; 2 not measured (the two pending files don't build) | `tests/leak_gate.sh` |
| Matrix cells clean on both backends | 275 of 275, 0 red, 31 pairs skipped | `tests/matrix/run.sh` |
| Programs memcheck finds an error in | 0 known-bad, 0 new, 2 not measured | `tests/memcheck_gate.sh` |
| Concurrency files TSan reports a race in | 0 of 170 | `tests/tsan_gate.sh` |
| Soak programs within their thread budget | 6 of 6 | `tests/soak_gate.sh` |
| Concurrency files clean under sim | 170 of 170 at 20 seeds locally (CI runs 100), 49 exempt | `tests/sim_gate.sh` |
| Examples with a pinned golden | 38 of 38 | `tests/examples_gate.sh` |
| Runtime builds under the other compiler | clean (5 warnings) | `tests/clang_gate.sh` |
| Stdlib items a spec promises that exist and run on both backends | 873 of 874; the gap is `HttpClient.with_timeout` (#2301, no socket timeouts) | `tests/stdlib_coverage_gate.sh` |
| Open bugs | 51: 25 labelled `bug` plus 26 filed since 2026-12-27 with no label at all. 122 open issues | issue list, not the label |
| Open design questions | 22 labelled `design` | issue search |

Prototypes (9 agree), projects (25 ok), packages (47 ok), formatter round-trips
(1345 files, 0 failures), the HTTP server, the agent benchmark (65 green, 0
quarantined), the tour, book, spellings and lint gates, and
`cargo test --release` (1748 passed, 0 failed) were re-run too. All green.

**The `bug` label stopped counting bugs.** By label they fell from 53 to 25 in a
week. The 26 newest carry no label, so the real count is 51: 45 issues closed
since 2026-12-21, 36 filed. Fixing one ownership hole keeps turning up its
neighbours.

**Green gates don't mean sound.** Three of the new reports (#2394, #2426, #2430)
are programs the checker accepts that then use freed memory. All three were
re-run on `c8ac4c8` and still compile and run. The suite doesn't exercise those shapes,
so leak and memcheck stay clean.

## Shipped

Each version shipped the day its gate hit its target. The full story of each is
in git history and its issues; what's worth carrying forward is below.

- **v0.3, memory is settled** (2026-09-18). `tests/leak_gate.sh` at 0. The gate
  runs suite files as `test` blocks, so a leak that only shows in `main` is
  invisible to it (#1213 lived there). `tests/memcheck_gate.sh` came with it and
  found a live bug in its first minute.
- **v0.4, a value works in every position** (2026-09-22). `tests/matrix/run.sh`
  green. The lesson: the holes were never a wrong rule, always a position nobody
  had listed, and crossed cells were caught by fixing uncrossed ones.
- **v0.5, concurrency you can trust** (2026-09-30). Fibers, sim on fibers,
  preemption, TSan, soak. Shipped open: macOS, which runs tasks on threads
  until it has a kqueue poller. There is still no kqueue code in
  `compiler/runtime/`.
- **v0.6, the stdlib matches its own spec** (2026-10-22). Coverage gate at 100%
  with an empty gap registry. It has grown since, from 855 promised items to 874.
- **v0.7, each fact has one owner** (2026-11-30). `one_owner_sites` at its
  target: 4 sites, 0 to go, down from 215 a week before. #1555 deleted codegen's
  hand-written dispatch table. Shipped open, outside the gate: #1568's driver
  crate and crate graph, #1564, #1566, #1567, #1569 and the umbrella #1570.
  #1564 and #1566 are now part of v0.8.

## Now: v0.8 — Ownership is decided once, on MIR, and everything runs from MIR

[#2123](https://github.com/rask-lang/rask/issues/2123) has the full case and
the list of open issues each part should close.

**Why this and not more patching.** About 130 of the 185 open bugs on 2026-12-02 came from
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

**C. Comptime and `rask run` execute MIR.** Decided 2026-12-16: `rask-miri`
is a MIR interpreter over real memory that calls the C runtime, not a JIT.
*Number:* suite programs whose `rask run --interp` output comes from MIR.
2026-12-18 (#2300): `--interp`, comptime, build scripts and the manifest loader
all run on `rask-miri`, so it is every suite program the differential gate runs
— 1273 of 1275, the other two being pending features that fail on both. Not
deleted yet: `rask-interp` and `rask-comptime` (30,766 lines) stay for the
browser playground only, because neither libffi nor the C runtime builds for
wasm32 (#2344).
*Cost, accepted:* no independent second implementation. A lowering bug is wrong
on both paths and only a test's expected output catches it.

**Identity.** #1564, #1566 and #1856 are closed. Since 2026-12-28 (#2393) a MIR
call names a program function by id, not by a string. What's left of #2282:
packages are still told apart by renaming `Cat` to `Cat_libpkg`
(`package_scope.rs`). #2433 ends that for functions and consts; types wait on
#2437.

**All of it ships as v0.8**, parts C and identity included (decided
2026-12-16).

**What's left, in order:**

1. **Land #2353, the playground on `rask-miri`.** It's written, and CI passed
   on its branch apart from one cancelled job. It deletes `rask-interp` and
   `rask-comptime`, closes #2344, #2355, #2303 and #2304, and leaves #1556,
   #1575 and #1758 with no code to be about. It conflicts with main in
   five files, all in codegen, MIR and `rask-miri`, where the bug fixes land,
   so waiting makes it worse.
2. **The ownership holes.** Freed memory first: #2394 (fix open in #2422),
   #2426 and #2430, which have no fix up. Then the double releases (#2395,
   #2396, #2411), then the rest. Each fix adds its shape to the suite.
   They're the theme itself, so by the rule they join v0.8.
3. **#2282 and #2437, packages without renaming.** In progress, and nothing
   else waits on it. #2298 belongs here: filed as an interpreter bug, but on
   `c8ac4c8` both backends refuse its program, because the checker confuses the
   program's `IoError` with `io.IoError`.

The playground was second last week because it was a large job. Now it's a merge,
and the only step here that deletes a whole second implementation.

**What came off this list since 2026-11-30:**

- The 2026-12-17 ownership, codegen and MIR bugs: 31 were open on 2026-12-21, 6
  carry those labels now. The two soundness holes, #2333 and #2335, closed
  2026-12-28 (#2391).
- Calls named by string: done 2026-12-28 (#2393).
- Part A (native frees from declarations): done 2026-12-03, old passes deleted.
- Part B (ownership check on MIR): done 2026-12-05; `rask-ownership` deleted
  2026-12-10.
- Part C's number: done 2026-12-18; only the playground's deletion remains.
- The #2123 corpus: closed except #1556, #1575 and #1758, which #2353 removes.
- #1218, the v0.5 double free: closed 2026-12-18 after 80,000 handoffs and
  valgrind came back clean; `t_shared_two_tasks_channel.rk` now holds the shape.
- #882, v0.3's one open linearity cell: closed 2026-12-19 with part B.
- #1588, the one program memcheck knew was bad: closed 2026-12-04.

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

**The nightly release build is dropped.** It was never built, and its reason has
gone: it was for breaks that only showed when a binary linked a program on
macOS, and the `macos-build` job in `test.yml` now builds the compiler, links a
program and runs it on every PR. What only `release.yml` still checks is the
packaged binary compiling from an empty directory, with no checkout to lean on.
That's one more step in `macos-build`, not a nightly job.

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
- Every design question closed rather than deferred. Twenty-two are open, and each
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

**Design questions**: twenty-two open issues. They're upstream of features, they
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
