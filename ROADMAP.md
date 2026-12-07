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

Measured 2026-12-07 on `5f55d458`. Re-measure these rather than trusting them;
each line names the command.

| Measure | Now | Command |
|---------|-----|---------|
| Suite programs agreeing on both backends | 1086 green, 9 registered red (4 fail on both backends) | `tests/differential.sh` |
| Programs that leak | 0, with 0 deferred; 6 not measured (build fails) | `tests/leak_gate.sh` |
| Programs memcheck finds an error in | 0 known-bad, 0 new, 6 not measured | `tests/memcheck_gate.sh` |
| Matrix cells clean on both backends | 281 of 281, 0 red, 25 pairs skipped | `tests/matrix/run.sh` |
| Concurrency files TSan reports a race in | 0 of 143 | `tests/tsan_gate.sh` |
| Concurrency files clean under sim | 143 of 143 at 20 seeds locally (CI runs 100), 49 exempt | `tests/sim_gate.sh` |
| Soak programs within their thread budget | 6 of 6 | `tests/soak_gate.sh` |
| Examples with a pinned golden | 38 of 38 | `tests/examples_gate.sh` |
| Runtime builds under the other compiler | clean (3 warnings) | `tests/clang_gate.sh` |
| Stdlib items a spec promises that exist and run on both backends | 873 of 873 | `tests/stdlib_coverage_gate.sh` |
| v0.7 restated-fact sites | at target | `cargo test --release -p rask-cli --test one_owner_sites` |
| Open bugs | 181 labelled `bug`, of 293 open issues | issue search |
| Open design questions | 20 labelled `design` | issue search |

Prototypes (9 agree), projects (25 ok), formatter round-trips (1163 files, 0
failures), the HTTP server, the agent benchmark (65 green), tour (32 steps),
book (18 chapters), the unshaped-call gate and `cargo test --release` (1708
passed, 0 failed) were re-run too. All green. The red registries hold 7 known
divergences and 2 pending features, each with an issue.

**v0.8's first two parts are at their targets and nothing has been released.**
v0.7.0 was cut 2026-11-30; A landed 12-03 and B 12-06. By the Cadence rule
below, that is a release overdue.

**The bug count overstates what's open.** 181 is down from 188 (11 filed, 15
closed since 12-01), but 46 of the 47 issues #2123 lists for part A are still
open, and 20 of those 46 are named by a suite file that is now green. They look
fixed and unclosed. A closing pass comes before the next count means anything.

## Came off this list

- **Memcheck's one known-bad program.** #1588 (a fixed array's clone freeing
  the source's strings) closed 12-04. The gate's ledger is empty.
- **The per-kind free passes.** `container_drop.rs`, `interface_drop.rs` and
  `rc_insert.rs` are gone; one pass in `rask-mir/src/frees.rs` places frees.
- **The syntax-tree ownership walk as the judge.** `rask check` gives the MIR
  verdict, `rask ownership` is deleted, and the walk is cut to the part that
  feeds facts to lowering.
- **Part B's counting script.** `tests/mir_ownership_count.py` went with the
  old walk: the differential suite and the `compile_errors` marker test in
  `cargo test` now hold that number on every PR.
- **"The reference backend can't see a free" as C's reason.** Leak and memcheck
  now run every suite program through the new free pass and find nothing. C is
  still worth doing, for the deletion, not for visibility.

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
  #1564 and #1566 wait behind v0.9.

## Now: cut v0.8.0, then part C

[#2123](https://github.com/rask-lang/rask/issues/2123) has the full case and
the issues each part should close.

**v0.8 — ownership is decided once, on MIR.** Parts A and B are done. Ship it.

**A. Native frees what the declarations say.** Done 2026-12-03: every suite
program clean under leak and memcheck with the old passes deleted. Left
behind, outside the number: an ordinary function's call still names its callee
by string and carries no shape, so `callee_keeps.rs` reads the callee's body
for what it keeps (#1564 stays open).

**B. The ownership check runs on the same MIR.** Done 2026-12-05/06: 1230 of
1230 fixtures give the expected verdict, and that's what `rask check` reports.
15 of the 18 checker-hole issues it listed are closed.

**v0.9 — `rask run` and comptime execute MIR.** This was v0.8's part C. Folds
in #1556. `rask-miri` is a 2,000-line sketch with no memory model and nothing
calls it; whether this runs MIR over real memory against the C runtime or runs
the native code in-process is decided when it starts. Either way there is one
runtime. `rask-interp` (27.5k lines) and `rask-comptime` (3.5k) are deleted.
*Number:* suite programs whose `rask run` output comes from MIR. Baseline 0;
nothing has started.
*Cost, accepted:* no independent second implementation. A lowering bug is wrong
on both paths and only an assertion catches it.

**Why C before identity.** C deletes the surface the most open issues sit on:
15 interpreter-only and 10 comptime issues close by deletion, and the 10
match-lowering ones get one implementation instead of three. Identity work done
first would land in a pipeline C then halves. Identity (#1564's other half,
#1566, #1856, packages by declaration id instead of renaming `Cat` to
`Cat_libpkg`) has 44 issues behind it and none closed, so it is next after C,
not beside it.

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
- Every design question closed rather than deferred. Twenty are open, and each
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

Don't plan past the version after the one in flight. v0.10's contents are fiction today.

## Not in any version

**Design questions**: twenty open issues. They're upstream of features, they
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
backend, and no version before an LLVM one has speed as its theme. v0.8 and
v0.9 are what make that backend cheap when its turn comes: once MIR states every move and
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
