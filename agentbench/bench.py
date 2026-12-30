#!/usr/bin/env python3
# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""agentbench — the same tasks, the same model, in Rask, Go and Rust.

    ./agentbench/bench.py tasks
    ./agentbench/bench.py selftest                 # do the reference solutions still pass?
    ./agentbench/bench.py run --model mock:solves@2
    ./agentbench/bench.py run --model cli:claude-sonnet-5 --yes-spend
    ./agentbench/bench.py run --langs rask --select day ...
    ./agentbench/bench.py report agentbench/runs/<run>

`selftest` costs nothing and answers the question the gates can't: is a red task
the model's fault or the toolchain's. `run` against a real model costs money and
refuses to start without --yes-spend.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from agentbench.lib import attempts, langs, models, report, tasks  # noqa: E402

BENCH_ROOT = Path(__file__).resolve().parent
RUNS = BENCH_ROOT / "runs"


def _commit() -> str:
    try:
        out = subprocess.run(["git", "rev-parse", "--short", "HEAD"],
                             cwd=BENCH_ROOT.parent, capture_output=True, text=True, timeout=10)
        return out.stdout.strip() or "unknown"
    except Exception:
        return "unknown"


# --- tasks ------------------------------------------------------------------

def cmd_tasks(args) -> int:
    selected = tasks.load_tasks(args.select)
    quarantine = tasks.quarantined()
    print(f"{len(selected)} task(s)\n")
    for task in selected:
        mark = "  [quarantined]" if task.id in quarantine else ""
        missing = [l for l in langs.LANGUAGES if l not in task.references]
        if missing:
            mark += f"  [no reference: {', '.join(missing)}]"
        print(f"  {task.horizon:<6} {task.id:<28} {len(task.visible)}+{len(task.hidden)} cases"
              f"  {task.title}{mark}")
        if args.verbose:
            print(f"         concepts: {', '.join(task.concepts)}")
            if task.issues:
                print(f"         issues:   {', '.join(task.issues)}")
    return 0


# --- selftest ---------------------------------------------------------------

def cmd_selftest(args) -> int:
    """Run every reference solution against every case, visible and hidden.

    This is the benchmark's own gate. A Rask reference gone red is measuring
    the compiler, not the model, and has to be quarantined before the scores
    mean anything. A Go or Rust reference gone red means the task's cases are
    wrong — there's no quarantine for that, fix the task.
    """
    selected = tasks.load_tasks(args.select)
    quarantine = tasks.quarantined()
    languages = _languages(args)
    if languages is None:
        return 2
    print(f"selftest: {len(selected)} task(s) × {', '.join(l.name for l in languages)}\n")

    jobs = [(task, lang) for task in selected for lang in languages]

    def check(job):
        task, lang = job
        if lang.name not in task.references:
            return task, lang, None
        return task, lang, attempts.check_reference(task, lang, timeout=args.timeout)

    green, expected_red, broken, unexpected_green, missing = 0, 0, [], [], []
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        for task, lang, verdict in pool.map(check, jobs):
            key = f"{task.id}.{lang.name}"
            if verdict is None:
                missing.append(key)
                print(f"MISSING:    {key} — no reference.{lang.ext}")
                continue
            listed = lang.name == "rask" and task.id in quarantine
            if verdict.ok and not listed:
                green += 1
            elif verdict.ok:
                unexpected_green.append(task.id)
                print(f"UNEXPECTED PASS: {task.id} — prune it from quarantine.txt")
            elif listed:
                expected_red += 1
                print(f"QUARANTINED: {key} [{verdict.outcome}] {quarantine[task.id]}")
            else:
                broken.append(key)
                print(f"BROKEN:     {key} [{verdict.outcome}]")
                print("  " + _verdict_summary(verdict, task).replace("\n", "\n  "))

    # A change task's starter must build and must not already pass: the first
    # hands the model a broken file, the second a task with nothing to do.
    starter_jobs = [(task, lang) for task, lang in jobs if lang.name in task.starters]

    def check_start(job):
        task, lang = job
        return task, lang, attempts.check_starter(task, lang, timeout=args.timeout)

    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        for task, lang, verdict in pool.map(check_start, starter_jobs):
            key = f"{task.id}.{lang.name} starter"
            if lang.name == "rask" and task.id in quarantine:
                continue
            if verdict.outcome == "compile_error" or verdict.outcome == "divergence":
                broken.append(key)
                print(f"BROKEN:     {key} [{verdict.outcome}] — the starter must build")
                print("  " + _verdict_summary(verdict, task).replace("\n", "\n  "))
            elif verdict.ok:
                broken.append(key)
                print(f"BROKEN:     {key} — the starter already passes; nothing to change")

    print("\n" + "─" * 50)
    print(f"selftest: {green} green, {expected_red} quarantined, {len(broken)} broken, "
          f"{len(unexpected_green)} unexpected-pass, {len(missing)} missing")
    if broken:
        print(f"BROKEN (fix the task, or quarantine a Rask one with an issue): {', '.join(broken)}")
    if unexpected_green:
        print(f"NOW PASSING — prune from quarantine.txt: {', '.join(unexpected_green)}")
    return 1 if broken or unexpected_green or missing else 0


def _verdict_summary(verdict, task) -> str:
    cases = task.all_cases
    if verdict.outcome == "compile_error" or not verdict.cases:
        return attempts._log(verdict)[-1500:]
    out = []
    for c in verdict.cases:
        if c.passed:
            continue
        label = (f"visible {c.index + 1}" if c.index < len(task.visible)
                 else f"hidden {c.index - len(task.visible) + 1}")
        got = "(not reached)" if c.got is None else repr(c.got.rstrip()[:300])
        out.append(f"{label}: input {cases[c.index].input[:120]!r}\n"
                   f"    want {cases[c.index].output[:300]!r}\n    got  {got}")
        if len(out) >= 4:
            break
    if verdict.outcome in ("crash", "timeout", "divergence"):
        out.append(attempts._log(verdict)[-800:])
    return "\n".join(out)


def _languages(args):
    try:
        languages = langs.parse_langs(args.langs)
    except ValueError as exc:
        print(exc, file=sys.stderr)
        return None
    for lang in languages:
        why = lang.available()
        if why:
            print(f"{lang.name}: {why}", file=sys.stderr)
            return None
    return languages


# --- run --------------------------------------------------------------------

def cmd_run(args) -> int:
    quarantine = tasks.quarantined()
    selected = [t for t in tasks.load_tasks(args.select)
                if args.include_quarantined or t.id not in quarantine]
    if args.limit:
        selected = selected[: args.limit]
    if not selected:
        print("no tasks selected", file=sys.stderr)
        return 2
    languages = _languages(args)
    if languages is None:
        return 2

    probe = models.build(args.model, "", effort=args.effort)
    # Fifty tasks each discovering the same missing login is a waste of a
    # minute and a confusing report. Ask once.
    if isinstance(probe, models.CliModel) and not probe.use_api_key:
        status = models.auth_status(probe.binary)
        if not status:
            print(f"warning: `{probe.binary} auth status` said nothing — "
                  "is the CLI installed and on PATH?", file=sys.stderr)
        elif not status.get("loggedIn"):
            print(f"`{probe.binary}` is not logged in. Run `{probe.binary} auth login` "
                  "to use a Claude subscription, or set ANTHROPIC_API_KEY and "
                  "RASK_BENCH_CLI_API_KEY=1 to bill a key.", file=sys.stderr)
            return 2
    if probe.paid and not args.yes_spend:
        _print_estimate(selected, languages, args, probe)
        print("\nRefusing to spend without --yes-spend.", file=sys.stderr)
        return 2

    rask_bin = next((l.binary for l in languages if l.name == "rask"), None)
    started = time.strftime("%Y-%m-%dT%H:%M:%S")
    stamp = time.strftime("%Y%m%d-%H%M%S")
    out_dir = Path(args.out) if args.out else RUNS / f"{stamp}-{args.model.replace(':', '-')}"
    meta = {
        "model": args.model,
        "langs": [l.name for l in languages],
        "rask": str(rask_bin) if rask_bin else None,
        "commit": _commit(),
        "max_attempts": args.max_attempts,
        "started": started,
        "tasks": [t.id for t in selected],
        "billing": probe.billing,
        # Every call resends the system prompt, which for Rask is the card.
        "system_prompt_chars": {l.name: len(attempts.system_prompt(l)) for l in languages},
    }
    print(f"agentbench: {len(selected)} task(s) × {', '.join(meta['langs'])}, "
          f"model {args.model}, budget {args.max_attempts} attempt(s)")
    if probe.billing == "subscription":
        print("  billing:  Claude plan quota via `claude -p` (no API key in play)")
    elif probe.billing == "api":
        print("  billing:  metered Anthropic API")
    print(f"  output:   {out_dir}\n")

    quota = attempts.QuotaLatch()
    jobs = [(task, lang) for task in selected for lang in languages]

    def run_one(job):
        task, lang = job
        reference = task.references.get(lang.name, "")
        model = models.build(args.model, tasks.as_reply(reference, lang.fence),
                             fence=lang.fence, effort=args.effort)
        return attempts.run_task(task, lang, model, max_attempts=args.max_attempts,
                                 timeout=args.timeout, feedback_lines=args.feedback_lines,
                                 model_retries=args.model_retries, retry_base=args.retry_wait,
                                 max_wait=args.max_wait, quota=quota)

    results = []
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        for r in pool.map(run_one, jobs):
            results.append(r)
            state = ("solved" if r.solved else "BUG SURVIVED" if r.bug_survived else
                     "not scored" if r.aborted else
                     (r.attempts[-1].outcome if r.attempts else "no attempt"))
            print(f"  {r.task_id:<28} {r.lang:<5} {state:<14} {r.attempts_used} attempt(s)"
                  f"{'  [BACKEND DIVERGENCE]' if r.saw_divergence else ''}")

    if quota.tripped:
        print(f"\nStopped early: {quota.reason}")
        print("  Partial results are scored and written; rerun to pick up the rest.")

    scores = [report.score(results, l.name, meta) for l in languages]
    report.write_run(out_dir, scores, results, {t.id: t for t in selected}, meta)

    print("\n" + "─" * 50)
    for s in scores:
        print(f"{s.lang:<5} pass {s.solved}/{s.total} ({s.pass_rate:.0%}) · "
              f"pass@1 {s.pass_at_1:.0%} · attempts {s.attempts_text} · "
              f"didn't build {s.compile_failures} · bugs survived {len(s.bugs_survived)} · "
              f"tokens {s.input_tokens:,} in / {s.output_tokens:,} out")
        if s.divergent_tasks:
            print(f"      BACKEND DIVERGENCES (compiler bugs found): {', '.join(s.divergent_tasks)}")
    print(f"report: {out_dir / 'report.md'}")
    return 0


def _print_estimate(selected, languages, args, probe) -> None:
    """Rough ceiling, so nobody starts a run blind.

    Worst case means every task burning its whole budget in every language.
    Retries are the expensive part: attempt k resends the system prompt, the
    task, and every earlier exchange.
    """
    task_tokens, reply_tokens, feedback_tokens = 600, 900, 500
    total_in = total_out = 0
    for lang in languages:
        system = len(attempts.system_prompt(lang)) // 4
        for _ in selected:
            carried = 0
            for _ in range(args.max_attempts):
                total_in += system + task_tokens + carried
                total_out += reply_tokens
                carried += reply_tokens + feedback_tokens
    jobs = len(selected) * len(languages)
    print(f"{len(selected)} task(s) × {len(languages)} language(s) × up to "
          f"{args.max_attempts} attempt(s)")
    print(f"  worst case ≈ {total_in:,} input + {total_out:,} output tokens over {jobs} runs")
    if probe.billing == "subscription":
        print("  billing: Claude plan quota — no API charge, but it counts against the")
        print("           rolling usage window. Start with --select day.")
    for name, (rate_in, rate_out) in sorted(models.PRICES.items()):
        label = "would cost" if probe.billing == "subscription" else "at"
        print(f"  {label} {name} rates: ${(total_in * rate_in + total_out * rate_out) / 1e6:.2f}")
    print("  a solved task stops early, so a healthy run lands well under this")


# --- report -----------------------------------------------------------------

def cmd_report(args) -> int:
    """Re-render a finished run — new metrics over old transcripts, no new spend."""
    run_dir = Path(args.run)
    payload = json.loads((run_dir / "run.json").read_text(encoding="utf-8"))
    results = [_result_from_json(r) for r in payload["results"]]
    meta = payload["meta"]
    scores = [report.score(results, lang, meta) for lang in meta.get("langs", ["rask"])]
    by_id = {t.id: t for t in tasks.load_tasks(None)}
    report.write_run(run_dir, scores, results, by_id, meta)
    print(report.render_report(scores, results, meta))
    return 0


def cmd_spread(args) -> int:
    """Put repeated runs side by side: how far does each number move?"""
    runs = []
    for d in args.runs:
        payload = json.loads((Path(d) / "run.json").read_text(encoding="utf-8"))
        results = [_result_from_json(r) for r in payload["results"]]
        if args.select:
            wanted = {t.id for t in tasks.load_tasks(args.select)}
            results = [r for r in results if r.task_id in wanted]
        runs.append((Path(d).name, results, payload["meta"]))
    print(report.render_spread(runs))
    return 0


def _result_from_json(row: dict) -> attempts.TaskResult:
    fields = {f for f in attempts.TaskResult.__dataclass_fields__} - {"attempts"}
    result = attempts.TaskResult(**{k: v for k, v in row.items() if k in fields})
    result.attempts = [attempts.Attempt(**a) for a in row["attempts"]]
    return result


# --- entry ------------------------------------------------------------------

def main(argv=None) -> int:
    parser = argparse.ArgumentParser(prog="bench.py", description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("tasks", help="list the task set")
    p.add_argument("--select", help="horizon, task id, concept, or substring (comma-separated)")
    p.add_argument("-v", "--verbose", action="store_true")
    p.set_defaults(func=cmd_tasks)

    p = sub.add_parser("selftest", help="run every reference solution against every case")
    p.add_argument("--select")
    p.add_argument("--langs", default="rask,go,rust", help="comma-separated: rask,go,rust")
    p.add_argument("--jobs", type=int, default=8)
    p.add_argument("--timeout", type=float, default=60.0, help="seconds per build or run")
    p.set_defaults(func=cmd_selftest)

    p = sub.add_parser("run", help="run the benchmark")
    p.add_argument("--model", default="mock:solves@2",
                   help="mock:reference | mock:solves@N | mock:garbage | cli:<model> | api:<model>")
    p.add_argument("--select")
    p.add_argument("--langs", default="rask,go,rust", help="comma-separated: rask,go,rust")
    p.add_argument("--limit", type=int)
    p.add_argument("--max-attempts", type=int, default=3)
    p.add_argument("--jobs", type=int, default=4)
    p.add_argument("--timeout", type=float, default=60.0, help="seconds per build or run")
    p.add_argument("--feedback-lines", type=int, default=60,
                   help="how many lines of build output the model gets back")
    p.add_argument("--out", help="run directory (default agentbench/runs/<stamp>-<model>)")
    p.add_argument("--include-quarantined", action="store_true",
                   help="also run tasks whose reference is known broken")
    p.add_argument("--effort", choices=["low", "medium", "high", "xhigh", "max"],
                   help="cli: models only — thinking effort per attempt")
    p.add_argument("--model-retries", type=int, default=4,
                   help="times to wait out a rate limit before giving up on a task; "
                        "a wait never consumes an attempt")
    p.add_argument("--retry-wait", type=float, default=15.0,
                   help="first backoff in seconds, doubled per retry")
    p.add_argument("--max-wait", type=float, default=600.0,
                   help="longest single wait; a plan window further out than this "
                        "stops the run instead of holding it")
    p.add_argument("--yes-spend", action="store_true",
                   help="required for cli:/api: models — this run spends plan quota "
                        "or API credit")
    p.set_defaults(func=cmd_run)

    p = sub.add_parser("spread", help="compare repeated runs: mean and range per metric")
    p.add_argument("runs", nargs="+", help="run directories")
    p.add_argument("--select", default=None, help="score only these tasks (horizon, id, concept)")
    p.set_defaults(func=cmd_spread)

    p = sub.add_parser("report", help="re-score a finished run from its run.json")
    p.add_argument("run")
    p.set_defaults(func=cmd_report)

    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
