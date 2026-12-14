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

Measured 2026-12-14 on `3892edb9`. Re-measure these rather than trusting them;
each line names the command.

| Measure | Now | Command |
|---------|-----|---------|
| Suite programs agreeing on both backends | 1095 green, 9 registered red (4 fail on both backends) | `tests/differential.sh` |
| Programs that leak | 0 of 1098, 0 deferred; 6 not measured (build fails) | `tests/leak_gate.sh` |
| Matrix cells clean on both backends | 281 of 281, 0 red, 25 pairs skipped | `tests/matrix/run.sh` |
| Programs memcheck finds an error in | 0 of 1098, 0 known-bad; 6 not measured | `tests/memcheck_gate.sh` |
| Concurrency files TSan reports a race in | 0 of 146 | `tests/tsan_gate.sh` |
| Soak programs within their thread budget | 6 of 6 | `tests/soak_gate.sh` |
| Concurrency files clean under sim | 146 of 146 at 20 seeds locally (CI runs 100), 49 exempt | `tests/sim_gate.sh` |
| Examples with a pinned golden | 38 of 38 | `tests/examples_gate.sh` |
| Runtime builds under the other compiler | clean (3 warnings) | `tests/clang_gate.sh` |
| Stdlib items a spec promises that exist and run on both backends | 873 of 873 | `tests/stdlib_coverage_gate.sh` |
| Restated-fact sites | 3, 0 to go | `cargo test --release -p rask-cli --test one_owner_sites` |
| Open bugs | 207 labelled `bug`, of 305 open issues | issue search |
| Open design questions | 21 labelled `design` | issue search |

Prototypes (9 agree), projects (25 ok), packages (35 ok), formatter round-trips
(1172 files), the HTTP server, the agent benchmark (65 green), the tour, the
book (18 ok), the spellings gate and `cargo test --release` (1710 passed, 0
failed) were run too. All green. The 32-bit and C ABI gates were not run this
pass.

**Every gate is green and the bug count went up, 188 to 207.** That is not
bugs arriving faster: 46 were filed in the first half of December against 119
in the first half of November. It is closing that slowed, 24 this month, while
the work went into the rework. And at least 23 of the open ones look fixed and
were never closed (see v0.8 below), so the count currently overstates.

The six "not measured" programs are registered red files that don't build. The
gates can't see them until they do. Of the nine registered red, seven are bugs
(`known_divergences.txt`) and two are unbuilt features (`pending_features.txt`).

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

**Why this and not more patching.** About 130 of the 185 bugs open on
2026-12-02 came from three causes, and patching held the count level without
shrinking it:

- Who owns a value was decided twice: proved by the checker on the syntax tree,
  thrown away, then guessed again by native in five passes.
- Every feature is built three times: the tree interpreter, the comptime
  evaluator and native each handle the whole surface syntax. The reference
  backend can't see a free, so the differential suite is blind to the largest
  bug class.
- Things are found by spelling. Left over from v0.7.

The first cause is dealt with. The other two haven't been started.

### Done

**A. Native frees what the declarations say** (2026-12-03). A MIR call carries
its callee and parameter modes, and one pass (`frees.rs`) places every free.
The per-kind passes are deleted. The gate went from 250 of 1080 programs clean
with the old passes off to all of them; today it is 1098 of 1098 measured.
Not quite what was promised: `callee_keeps.rs` (400 lines) still reads callee
bodies where a declared mode can't answer, such as a `for` body that keeps its
item.

**B. The ownership check runs on the same MIR** (2026-12-05; `rask-ownership`
deleted 2026-12-10, #2171). The MIR check gives the expected verdict on every
suite and compile-error fixture, and `rask check` reports it.

### Next, in this order

**1. Close out A and B.** The gates say done and the issue list doesn't, and
until they agree the bug count can't show whether the rework worked.

- 45 of the 47 issues #2123 lists under part A are still open. Replaying their
  repros on 2026-12-14: 23 run clean under the leak check and valgrind, 1 still
  reads freed memory (#2042), and 21 couldn't be replayed as written (no code
  block, no `main`, or a snippet the compiler now rejects). Only 19 of the 45 are named by a suite file. Each
  needs its repro in the suite and then closing, or a reason it stays.
- Part B's list is nearly closed (3 of 18 open: #882, #1757, #2049), but the
  new check has a tail. 39 bugs filed since 2026-12-03 are open, 20 of them
  labelled `ownership`: `ensure`, `mutate` parameters refilled after a hand-on,
  closures. They are inside the theme, so they are v0.8's.

*Number:* open issues on #2123's part A and part B lists, plus open `ownership`
bugs filed since. Today 45 + 3 + 20 = **68**. Target 0, or a written reason
per issue.

**2. Identity.** #1564's other half, #1566, #1856, and packages told apart by
declaration id instead of by renaming `Cat` to `Cat_libpkg`
(`package_scope.rs` still does). This used to sit "beside" the parts. I moved
it ahead of C for two reasons. It is the biggest block left: all 44 issues on
#2123's identity and generic-instance lists are open. And C is cheaper after
it: `rask-miri` looks a callee up by its name string today, so building C
first means writing the spelling guesswork a third time and then deleting it.

*Number:* open issues on those two lists. Today **44 of 44**.

**3. C. Comptime and `rask run` execute MIR.** Not started: `rask-miri` is the
same 2,000-line sketch with no memory model, and `rask-interp` (27,600 lines)
and `rask-comptime` (3,500) are untouched. Folds in #1556. Whether it runs MIR
over real memory against the C runtime or runs the native code in-process is
decided when it starts. Either way there is one runtime, and it tracks
allocations, so a double free is a named error on the reference path. Both old
crates are deleted. All 35 issues on its lists (interpreter-only, comptime,
match lowering) are open, 15 of which close by deletion.
*Number:* suite programs whose `rask run` output comes from MIR. Today 0.
*Cost, accepted:* no independent second implementation. A lowering bug is wrong
on both paths and only an assertion catches it.

**Cutting the release.** By the Cadence rule below, A and B hit their numbers
and v0.8 could ship now as "ownership is decided once", leaving identity and C
to v0.9. I'd cut it after step 1, so the release notes can say which bugs it
closed.

**Not in it:** speed. See the LLVM position below.

### What came off this list

- **Native guessing the frees.** Was the cause behind 65 issues. One pass
  places them now and the five guessing passes are gone.
- **Two ownership answers.** The syntax-tree walk is deleted; the check and the
  free pass read the same moves.
- **The known memcheck failure.** #1588 closed 2026-12-04; `known_memcheck.txt`
  and `known_leaks.txt` are both empty.
- **macOS link breaks waiting for release day.** `macos-build` links and runs
  a program through ld64 on every PR (see Cadence).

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

**The nightly release build is no longer needed as written.** It was proposed
because two of the five breaks that held v0.2.0 up only showed when a binary
linked a program on macOS, and nothing did that outside the release workflow.
The `macos-build` job now does it on every PR: runtime, compiler, a program
linked through ld64 and run, the debug info checked, and the spawning suite
files. What still waits for release day is the packaged binary finding its
runtime from an empty directory. That is one step in `release.yml`, and
releasing often covers it.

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
- Every design question closed rather than deferred. Twenty-one are open, and each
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

Don't plan past the next version. v0.9 is whatever v0.8 doesn't close.

## Not in any version

**Design questions**: twenty-one open issues. They're upstream of features, they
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
