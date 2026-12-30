# agentbench

The same tasks, the same model, in Rask, Go and Rust. It measures how often
the model gets the program right, how many compile-and-retry rounds that took,
how many tokens it spent, and how many bugs got past the tests the model could
see.

NORTH_STAR says decisions get made by measurement: "have models write Rask
against the compiler, measure convergence, and read the failure transcripts."
This is that instrument. Go and Rust are the yardstick: a model has read
millions of lines of both and none of Rask, so the gap between the columns is
what the language costs a newcomer that learned it from one page.

## Running it

```bash
cd compiler && cargo build --release -p rask-cli   # the benchmark needs a compiler

agentbench/bench.py tasks                          # what's in the set
agentbench/bench.py selftest                       # free: do all the references still pass?
agentbench/bench.py run --model mock:solves@2      # free: exercises the whole loop
agentbench/bench.py run --model cli:<model> --yes-spend
agentbench/bench.py report agentbench/runs/<run>   # re-score old transcripts, no new spend
agentbench/bench.py spread runs/a runs/b runs/c     # repeated runs: mean and range per metric
```

One run is a sample: a task the model solves on Monday it can miss on
Tuesday. `spread` puts repeated runs side by side, and a gap between languages
smaller than one language's own range across runs is noise. Three runs per
language is the minimum before a number goes in a decision.

A real model spends something, so `run` prints an estimate and refuses without
`--yes-spend`. `--langs rask`, `--select day`, `--limit 3` and
`--max-attempts 2` are the knobs for a cheap partial run. Go needs `go` on the
PATH and Rust needs `rustc`; a missing one is reported, not scored.

## Running it on a Claude subscription

`cli:<model>` shells out to `claude -p` and reuses whatever login the machine
has. On a Pro/Max plan that login *is* the subscription, so a run spends plan
quota and no API credit — no key, no billing setup, nothing to buy:

```bash
claude auth login      # once, if the machine isn't logged in
agentbench/bench.py run --model cli:claude-sonnet-5 --yes-spend
```

`run` asks `claude auth status` before spending anything and stops with the
login command if the machine isn't signed in — a hundred and fifty tasks each discovering
the same missing login makes for a confusing report. That's also where the
billing label comes from: `authMethod: oauth_token` is a plan, and a key reached
through `apiKeyHelper` is metered even with nothing in the environment.

Three things make this work rather than half-work.

**An API key silently wins over the subscription.** If `ANTHROPIC_API_KEY` is
exported, `claude` bills the key and the plan sees nothing. The adapter drops
it (and `ANTHROPIC_AUTH_TOKEN`) from the child's environment, so a run on a
developer machine with a key lying around still spends plan quota. Set
`RASK_BENCH_CLI_API_KEY=1` to keep the key and bill it instead. The run header
says which one it used.

**The child gets nothing from this machine.** `--safe-mode --tools ""` and
friends: no CLAUDE.md, no skills, hooks, plugins, MCP servers, or settings, and
no tools at all — the model writes Rask from the card or it doesn't. That's
required for the measurement to mean anything, and it's also 24k tokens of
plan quota per call that would otherwise go on Claude Code's own system prompt
and tool definitions. Measured: 24,288 tokens per call before, 243 after.

**A usage limit is not a failed task.** Hitting the rolling window mid-run used
to record `model_error` and score the task as unsolved, so a plan limit read as
"the language is hard". Now a rate limit is waited out with backoff (a wait
never consumes an attempt), and a task the provider never answered for is
marked *not scored*, listed separately in `report.md`, and left out of every
denominator. The first task to conclude the window is gone trips a shared latch
so the rest abort immediately instead of each grinding through its own backoff:
the partial run is scored and written in seconds. `--model-retries`,
`--retry-wait` and `--max-wait` tune it.

For a subscription the report says *list-price equivalent* rather than *cost* —
the CLI prices every call at API rates, which is a useful number, but no money
changed hands. Token counts include cached input, because cached reads come off
the plan window too.

`run` prints its own token estimate before it spends. The last measured
figure is from the old Rask-only set: eighteen tasks at three attempts was about
335k tokens. Rask's prompts carry the card (32 KB, about 8k tokens) on every call, so
its column costs several times what Go's or Rust's does.

Everything a run produces lands in `agentbench/runs/<stamp>-<model>/`, which is
gitignored: `run.json` (everything, machine-readable), `report.md` (the scores),
and `transcripts/<task>.md` (one readable log per task — prompt, every attempt,
every diagnostic).

## What the model gets

Every language gets the same prompt and writes the same function: `solve`
takes the whole input as a string and returns the whole output as a string.

| language | signature | system prompt |
|---|---|---|
| Rask | `func solve(input: string) -> string` | `LANGUAGE_CARD.md`, unedited |
| Go | `func solve(input string) string` | none |
| Rust | `fn solve(input: &str) -> String` | none |

Rask gets the one-page card, not `specs/`. The full specs are about 700k
tokens, which no model call can carry. The card is the spec as far as the
benchmark is concerned, and where it is wrong the model believes it and burns
an attempt. That is part of the measurement, so the card doesn't get patched to
make the numbers look better.

Go and Rust get nothing: the model already knows them.

## What a task is

A directory under `tasks/`:

| file | what it is |
|---|---|
| `task.toml` | title, horizon (day/week/month), concepts, the prompt |
| `cases.toml` | `[[visible]]` and `[[hidden]]` input/output pairs |
| `reference.rk`, `.go`, `.rs` | hand-written solutions, one per language |
| `starter.rk`, `.go`, `.rs` | optional: a working program to change, one per language |
| `reference/<lang>/`, `starter/<lang>/` | the same, for a task that spans several files |

A task with a starter is a change task. The prompt shows the program as it is
today and asks for a change; the model replies with the whole changed file.
`selftest` checks that each starter builds and fails at least one case, so the
model is never handed a broken file or a change that was already made.

A multi-file task keeps a package per language in `reference/` and `starter/`.
The prompt shows every file under its name, and the model replies with each file
it changed, under a `// file: <name>` line; files it leaves out stay as they
were. Rask builds the directory as a package, Go as one `package main`, Rust
with `main.rs` as the crate root. `change_warehouse_reserve` is the one there
is: six files, where reserving stock means passing a mutable order book and the
bins through parse, stock, orders and report.
`run_limit` in `task.toml` caps how long the compiled program may run, which is
how a task that asks for work done in parallel fails a program that does it one
job at a time.

The prompt shows the visible cases. Each attempt runs them, and a failure (a
compile error, a crash, a wrong output) goes back to the model as the next
turn. When the visible cases pass, or the attempts run out, the hidden cases run
once on the final answer. Output is compared ignoring trailing whitespace. Rask
runs on both the interpreter and native, and a disagreement between them is a
divergence, not a pass. An interpreter that runs out of time isn't a
disagreement: the attempt is judged on native, as long as the cases the
interpreter finished agree.

The tasks and cases are generated by `gen/day.py`, `gen/week.py` and
`gen/month.py`, the five `hard_` change tasks by `gen/hard.py`, and the two scale tasks by
`gen/warehouse.py` (several files) and `gen/chat.py` (hundreds of concurrent
connections). Each holds a Python solution per task that writes the expected
outputs, with fixed seeds, so regenerating gives the same files. Change a task
there and rerun the script; don't hand-edit `cases.toml`.

The `hard_` tasks are a few hundred lines each and are where Rust's borrow
checker should bite: units that target each other and die mid-battle, a
spreadsheet whose cells read each other, money rules that fire other rules
while the accounts are being changed, several cursors on one text, and lookups
spread over eight threads. Run them alone with `--select hard_`.

**The references are what make the numbers mean anything.** Without them a red
task could be "the model can't write this" or "the toolchain can't build this"
and there's no telling from the outside. `selftest` runs every one. A task whose
Rask reference is red goes in `quarantine.txt` with an issue number and drops
out of the scored set for every language, so the three columns always cover the
same problems. A quarantined task that starts passing is an UNEXPECTED PASS,
same as `tests/known_divergences.txt`.

## What it measures

Per language, over the same tasks:

| metric | reading |
|---|---|
| **pass rate** | visible and hidden cases all pass within the attempt budget |
| **pass@1** | the same, on the first reply, before any feedback helped |
| **attempts** | mean attempts among tasks whose visible cases passed |
| **compile loops** | attempts that didn't build: the cost of retrying on the compiler |
| **tokens** | in and out, per task |
| **bugs survived** | visible cases passed, hidden cases failed. The model stopped with a bug that compiling and testing didn't catch. Split into wrong answer (or timeout) and panic |
| **escape hatches** | per solution that passed the visible cases, the ones it added over the starter. Rust: `.clone()`, `.unwrap()`/`.expect()`, `Rc<RefCell>`, `Arc<Mutex>`, `'static`, `unsafe`. Rask: `.clone()`, `!`, `as any`, `unsafe`. Go has none to count |

The two go together. A hatch is where the model told the compiler to stop
checking, and the panic row is what that cost on the hidden cases. Go's price
for having no hatches shows up in the panic row too.

Two more are about Rask's toolchain rather than the model:

**Divergences are compiler bugs the benchmark found.** They're reported
separately, never scored against the model, and each one belongs in
`tests/suite/` as a probe. The first task set turned up two on the way in:
#1000 and #1002.

**Teach rate is a diagnostics metric.** Per error code: of the times it
appeared with a retry after it, how often was it gone next time. A code that
keeps coming back is a message that didn't teach, and that's a bug to file
against the diagnostic.

## Targets

`report.md` grades Rask's column against four numbers, in the style of
`specs/METRICS.md`:

```
ASR  agent solve rate      solved / total, day+week only     ≥ 0.95
AC   agent convergence     mean attempts among solved         ≤ 1.5
BD   backend divergence    tasks that hit one / total         = 0
TR   teach rate            per code seen 3+ times             ≥ 0.7
```

ASR excludes the month tasks on purpose. Those are the frontier; holding them to
the same bar would make the number say "the hard tasks are hard" rather than
"ordinary programs work".

## Model adapters

```
mock:reference     emits the reference immediately        free
mock:solves@N      fails N-1 times, then solves           free
mock:garbage       never produces anything buildable      free
cli:<model>        `claude -p`, using the machine's auth  plan quota
api:<model>        Anthropic messages API                 API credit
```

The mocks exist so the loop — prompting, assembly, compilation, scoring,
transcripts, can be exercised end to end for nothing. Run one by hand when you
change the harness; CI doesn't, on purpose — the gate there checks the reference
solutions and nothing else, so a green build never depends on benchmark
plumbing. `mock:garbage` emits
Rust-shaped code (`fn`, `let mut`, `Ok(...)`), which is what a model actually
gets wrong here, so the harness gets tested against realistic diagnostics.

## Adding a task

1. Add the task to `gen/<horizon>.py`: prompt, Python solution, case inputs.
   Run the script.
2. Write `reference.rk`, `reference.go` and `reference.rs`.
3. `agentbench/bench.py selftest --select <name>` until all three are green.
4. If the Rask one can't go green, that's a compiler bug: file it, add a probe
   to `tests/suite/`, and put the task in `quarantine.txt` against the issue.

A hidden case should test something the prompt states. A case the prompt
didn't call for measures the model's mind-reading, not the language.
