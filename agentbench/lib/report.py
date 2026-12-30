# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""Scoring and transcripts.

Per language, over the same tasks:

  pass rate       visible and hidden cases all pass within the attempt budget
  pass@1          the same, on the first reply — before any feedback helped
  attempts        mean attempts among tasks whose visible cases passed
  compile loops   attempts that didn't build; the retry-on-the-compiler cost
  tokens          in and out, per task. Rask's input carries the card
  bugs survived   visible cases passed, hidden failed: the model stopped with
                  a bug that compiling and testing didn't catch. Split into a
                  wrong answer (or running out of time) and a panic
  escape hatches  per solution that passed the visible cases: the places it
                  stepped around the language (`hatches.py`). Go has none to
                  count; what it leaves unchecked shows up as panics

Two numbers are about Rask's toolchain rather than the model:

  divergences     attempts where the interpreter and native disagreed. Compiler
                  bugs, never scored against the model; each belongs in
                  tests/suite as a probe
  teach rate      per error code: of the times it appeared with a retry after
                  it, how often was it gone next time. A code that keeps coming
                  back is a message that didn't teach
"""

from __future__ import annotations

import json
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from pathlib import Path

from . import hatches, langs
from .attempts import TaskResult


# Rask's targets, in the style of specs/METRICS.md.
#
#   ASR  agent solve rate      solved / total, day+week          ≥ 0.95
#   AC   agent convergence     mean attempts when visible passed ≤ 1.5
#   BD   backend divergence    tasks that hit one / total        = 0
#   TR   teach rate            per code seen 3+ times            ≥ 0.7
TARGETS = {"ASR": 0.95, "AC": 1.5, "BD": 0.0, "TR": 0.7}
TEACH_MIN_SAMPLES = 3


@dataclass
class Score:
    lang: str
    total: int
    solved: int
    first_try: int
    passed_visible: int
    bugs_survived: list[str]
    bugs_wrong: list[str]        # hidden cases gave a wrong answer or timed out
    bugs_panicked: list[str]     # hidden cases crashed the program
    attempts_mean: float
    compile_failures: int
    tasks_with_compile_failure: int
    outcomes: Counter
    divergent_tasks: list[str]
    thrash_tasks: list[str]
    teach: dict[str, dict]
    cost_usd: float
    input_tokens: int
    output_tokens: int
    seconds: float
    by_horizon: dict[str, dict]
    aborted_tasks: list = field(default_factory=list)
    waited_seconds: float = 0.0
    # Input tokens spent resending the system prompt (for Rask, the card),
    # estimated at four characters a token. None for runs that predate it.
    system_tokens: int | None = None
    # Hatches over the solutions that passed the visible cases, and how many
    # solutions that is. hatch_solutions is 0 when none were counted.
    hatches: Counter = field(default_factory=Counter)
    hatch_solutions: int = 0

    @property
    def pass_rate(self) -> float:
        return self.solved / self.total if self.total else 0.0

    @property
    def pass_at_1(self) -> float:
        return self.first_try / self.total if self.total else 0.0

    @property
    def bug_rate(self) -> float:
        return len(self.bugs_survived) / self.passed_visible if self.passed_visible else 0.0

    @property
    def hatches_text(self) -> str:
        """Hatches per solution, with the kinds; a dash where there's nothing to count."""
        if not hatches.PATTERNS.get(self.lang) or not self.hatch_solutions:
            return "–"
        per = sum(self.hatches.values()) / self.hatch_solutions
        kinds = ", ".join(f"{k} {n}" for k, n in self.hatches.most_common())
        return f"{per:.1f}" + (f" ({kinds})" if kinds else "")

    @property
    def attempts_text(self) -> str:
        """Mean attempts, or a dash when nothing passed: 0.00 would read as perfect."""
        return f"{self.attempts_mean:.2f}" if self.passed_visible else "–"

    def to_json(self) -> dict:
        return {k: (dict(v) if isinstance(v, Counter) else v)
                for k, v in self.__dict__.items()} | {
            "pass_rate": self.pass_rate, "pass_at_1": self.pass_at_1,
            "bug_rate": self.bug_rate}


def score(results: list[TaskResult], lang: str, meta: dict | None = None) -> Score:
    """Score one language's results.

    An aborted task is one the provider never answered for. Scoring it would
    report a plan limit as a language failure, so it leaves the denominators.
    Its finished attempts still count toward teach rate and divergences.
    """
    mine = [r for r in results if r.lang == lang]
    scored = [r for r in mine if not r.aborted]
    visible = [r for r in scored if r.passed_visible]
    return Score(
        lang=lang,
        total=len(scored),
        solved=sum(1 for r in scored if r.solved),
        first_try=sum(1 for r in scored if r.solved and r.attempts_used == 1),
        passed_visible=len(visible),
        bugs_survived=[r.task_id for r in scored if r.bug_survived],
        bugs_wrong=[r.task_id for r in scored if r.bug_survived
                    and r.hidden_outcome in (langs.WRONG_OUTPUT, langs.TIMEOUT)],
        bugs_panicked=[r.task_id for r in scored if r.bug_survived
                       and r.hidden_outcome == langs.CRASH],
        attempts_mean=(sum(r.attempts_used for r in visible) / len(visible)) if visible else 0.0,
        compile_failures=sum(r.compile_failures for r in scored),
        tasks_with_compile_failure=sum(1 for r in scored if r.compile_failures),
        outcomes=Counter(a.outcome for r in mine for a in r.attempts),
        divergent_tasks=[r.task_id for r in mine if r.saw_divergence],
        thrash_tasks=[r.task_id for r in scored if _thrashed(r)],
        teach=teach_rates(mine),
        cost_usd=sum(r.cost_usd for r in mine),
        input_tokens=sum(r.input_tokens for r in mine),
        output_tokens=sum(r.output_tokens for r in mine),
        seconds=sum(r.seconds for r in mine),
        by_horizon=_by_horizon(scored),
        aborted_tasks=[(r.task_id, r.aborted) for r in mine if r.aborted],
        waited_seconds=sum(r.waited_seconds for r in mine),
        system_tokens=_system_tokens(mine, lang, meta or {}),
        hatches=sum((Counter(r.escape_hatches) for r in visible
                     if r.escape_hatches is not None), Counter()),
        hatch_solutions=sum(1 for r in visible if r.escape_hatches is not None),
    )


def _system_tokens(mine: list[TaskResult], lang: str, meta: dict) -> int | None:
    chars = (meta.get("system_prompt_chars") or {}).get(lang)
    if chars is None:
        return None
    calls = sum(1 for r in mine for a in r.attempts if a.input_tokens)
    return calls * chars // 4


def check_targets(s: Score) -> list[tuple[str, str, str, bool]]:
    """Rask's targets. ASR is day and week only — the month tasks are the
    frontier, and holding them to the same bar would make the number say "the
    hard tasks are hard" instead of "ordinary programs work"."""
    core = [s.by_horizon[h] for h in ("day", "week") if h in s.by_horizon]
    core_total = sum(row["total"] for row in core)
    core_solved = sum(row["solved"] for row in core)
    asr = (core_solved / core_total) if core_total else 0.0
    divergence = (len(s.divergent_tasks) / s.total) if s.total else 0.0
    weak = [code for code, row in s.teach.items()
            if (row["opportunities"] or 0) >= TEACH_MIN_SAMPLES
            and (row["teach_rate"] or 0.0) < TARGETS["TR"]]
    return [
        ("ASR — pass rate, day+week", f"≥ {TARGETS['ASR']:.0%}",
         f"{asr:.0%} ({core_solved}/{core_total})", asr >= TARGETS["ASR"]),
        ("AC — mean attempts", f"≤ {TARGETS['AC']}", s.attempts_text,
         s.attempts_mean <= TARGETS["AC"] and s.passed_visible > 0),
        ("BD — tasks hitting a backend divergence", "0",
         f"{len(s.divergent_tasks)}/{s.total}", divergence <= TARGETS["BD"]),
        ("TR — codes below the teach floor", "none", ", ".join(weak) or "none", not weak),
    ]


def _thrashed(result: TaskResult) -> bool:
    """Two attempts in a row that failed the same way with the same codes:
    the model read the feedback, changed the program, and got the same
    complaint back."""
    for prev, cur in zip(result.attempts, result.attempts[1:]):
        if (prev.outcome == cur.outcome != langs.OK and prev.error_codes == cur.error_codes
                and prev.failed_cases == cur.failed_cases):
            return True
    return False


def teach_rates(results: list[TaskResult]) -> dict[str, dict]:
    seen: Counter = Counter()
    cleared: Counter = Counter()
    tasks_by_code: dict[str, set] = defaultdict(set)
    for result in results:
        for prev, cur in zip(result.attempts, result.attempts[1:]):
            for code in set(prev.error_codes):
                seen[code] += 1
                if code not in set(cur.error_codes):
                    cleared[code] += 1
        for attempt in result.attempts:
            for code in set(attempt.error_codes):
                tasks_by_code[code].add(result.task_id)
    return {code: {"opportunities": seen[code], "cleared": cleared[code],
                   "teach_rate": (cleared[code] / seen[code]) if seen[code] else None,
                   "tasks": sorted(tasks_by_code[code])}
            for code in sorted(tasks_by_code)}


def _by_horizon(results: list[TaskResult]) -> dict[str, dict]:
    groups: dict[str, list[TaskResult]] = defaultdict(list)
    for result in results:
        groups[result.horizon].append(result)
    return {h: {"total": len(g), "solved": sum(1 for r in g if r.solved),
                "bugs": sum(1 for r in g if r.bug_survived)}
            for h, g in groups.items()}


# --- rendering --------------------------------------------------------------

def _per_task(n: float, s: Score) -> str:
    return f"{n / s.total:,.0f}" if s.total else "–"


def render_report(scores: list[Score], results: list[TaskResult], meta: dict) -> str:
    billing = meta.get("billing", "free")
    cost_label = ("list-price equivalent (plan quota)" if billing == "subscription" else "cost")
    head = "| | " + " | ".join(langs.LANGUAGES[s.lang].display for s in scores) + " |"
    rule = "|---|" + "---|" * len(scores)

    def row(label, fn):
        return f"| {label} | " + " | ".join(fn(s) for s in scores) + " |"

    lines = [
        "# Agent benchmark run",
        "",
        f"- model: `{meta.get('model')}`, the same for every language",
        f"- Rask context: the language card only; Go and Rust: none",
        f"- compiler: `{meta.get('rask')}` @ `{meta.get('commit', 'unknown')}`",
        f"- attempt budget: {meta.get('max_attempts')}",
        f"- started: {meta.get('started')}",
        "",
        "## Headline",
        "",
        head, rule,
        row("pass rate (visible + hidden)", lambda s: f"{s.solved}/{s.total} ({s.pass_rate:.0%})"),
        row("pass@1", lambda s: f"{s.pass_at_1:.0%}"),
        row("passed what the model could see", lambda s: f"{s.passed_visible}/{s.total}"),
        row("**bugs that survived** (hidden failed)",
            lambda s: f"{len(s.bugs_survived)} ({s.bug_rate:.0%} of those)"),
        row("… wrong answer or timeout", lambda s: str(len(s.bugs_wrong))),
        row("… panic", lambda s: str(len(s.bugs_panicked))),
        row("escape hatches per solution (visible passed)", lambda s: s.hatches_text),
        row("mean attempts (visible passed)", lambda s: s.attempts_text),
        row("attempts that didn't build", lambda s: str(s.compile_failures)),
        row("tasks with a compile-retry loop", lambda s: f"{s.tasks_with_compile_failure}/{s.total}"),
        row("tasks that thrashed", lambda s: str(len(s.thrash_tasks))),
        row("input tokens per task", lambda s: _per_task(s.input_tokens, s)),
        row("… of which system prompt (est.)",
            lambda s: "–" if s.system_tokens is None else _per_task(s.system_tokens, s)),
        row("output tokens per task", lambda s: _per_task(s.output_tokens, s)),
        row(cost_label, lambda s: f"${s.cost_usd:.2f}"),
        row("toolchain + model time", lambda s: f"{s.seconds:.0f}s"),
        "",
        "Input tokens include the conversation carried into each retry, so they",
        "grow with compile loops as well as with the Rask card. The system prompt",
        "is resent on every call; for Rask it is the card, estimated at four",
        "characters a token.",
        "",
    ]

    aborted = [(s.lang, t, why) for s in scores for t, why in s.aborted_tasks]
    if aborted:
        lines += ["## Not scored — the provider never answered", "",
                  "These left the denominators: a usage limit is not a failed task.", ""]
        lines += [f"- `{t}` ({lang}) — {why}" for lang, t, why in aborted]
        lines.append("")

    rask_score = next((s for s in scores if s.lang == "rask"), None)
    if rask_score:
        lines += ["## Rask targets", "", "| target | want | got | |", "|---|---|---|---|"]
        for name, want, got, met in check_targets(rask_score):
            lines.append(f"| {name} | {want} | {got} | {'ok' if met else '**miss**'} |")
        lines.append("")
        if rask_score.divergent_tasks:
            lines += ["## Backend divergences — compiler bugs, not model failures", "",
                      "Each should become a probe in `tests/suite/` with an issue.", ""]
            lines += [f"- `{t}` — see `transcripts/{t}.rask.md`" for t in rask_score.divergent_tasks]
            lines.append("")

    lines += ["## By horizon", "", head, rule]
    for horizon in ("day", "week", "month"):
        lines.append(row(horizon, lambda s, h=horizon: (
            f"{s.by_horizon[h]['solved']}/{s.by_horizon[h]['total']}"
            + (f", {s.by_horizon[h]['bugs']} bug(s)" if s.by_horizon[h]['bugs'] else ""))
            if h in s.by_horizon else "–"))
    lines.append("")

    lines += ["## Attempt outcomes", "", head, rule]
    every = sorted({o for s in scores for o in s.outcomes})
    for outcome in every:
        lines.append(row(outcome, lambda s, o=outcome: str(s.outcomes.get(o, 0))))
    lines.append("")

    for s in scores:
        if not s.teach:
            continue
        lines += [f"## {langs.LANGUAGES[s.lang].display} error codes — do they teach?", "",
                  "`cleared` counts the times the code was gone from the next attempt.", "",
                  "| code | seen with a retry | cleared | teach rate | tasks |",
                  "|---|---|---|---|---|"]
        for code, r in sorted(s.teach.items(), key=lambda kv: (-(kv[1]["opportunities"] or 0), kv[0])):
            rate = "–" if r["teach_rate"] is None else f"{r['teach_rate']:.0%}"
            lines.append(f"| {code} | {r['opportunities']} | {r['cleared']} | {rate} | "
                         f"{', '.join(r['tasks'][:4])} |")
        lines.append("")

    lines += ["## Per task", "",
              "`ok n` solved in n attempts · `bug` passed the visible cases, failed hidden ones · "
              "otherwise the last attempt's outcome", "",
              "| task | horizon | " + " | ".join(langs.LANGUAGES[s.lang].display for s in scores) + " |",
              "|---|---|" + "---|" * len(scores)]
    by_key = {(r.task_id, r.lang): r for r in results}
    horizon = {r.task_id: r.horizon for r in results}
    order = {"day": 0, "week": 1, "month": 2}
    for task_id in sorted(horizon, key=lambda t: (order.get(horizon[t], 3), t)):
        cells = [_cell(by_key.get((task_id, s.lang))) for s in scores]
        lines.append(f"| `{task_id}` | {horizon[task_id]} | " + " | ".join(cells) + " |")
    lines.append("")
    return "\n".join(lines)


def _cell(r: TaskResult | None) -> str:
    if r is None:
        return "–"
    link = f"[{{}}](transcripts/{r.task_id}.{r.lang}.md)"
    if r.aborted:
        return link.format("not scored")
    if r.solved:
        return link.format(f"ok {r.attempts_used}")
    if r.bug_survived:
        return link.format("**bug**")
    if r.passed_visible and r.hidden_outcome == langs.DIVERGENCE:
        return link.format("divergence")
    last = r.attempts[-1].outcome if r.attempts else "no attempt"
    return link.format(last)


def render_transcript(result: TaskResult, task) -> str:
    """The readable record. Failures are meant to be read here, not counted."""
    display = langs.LANGUAGES[result.lang].display
    fence = langs.LANGUAGES[result.lang].fence
    state = ("solved" if result.solved else "bug survived" if result.bug_survived
             else "unsolved")
    lines = [
        f"# {result.task_id} in {display} — {result.title}",
        "",
        f"horizon: **{result.horizon}** · concepts: {', '.join(result.concepts) or '—'} "
        f"· result: **{state}** in {result.attempts_used} attempt(s)",
        "",
    ]
    if result.aborted:
        lines += [f"**Not scored** — {result.aborted}", ""]
    if result.stalls:
        lines += ["Provider stalls: " + "; ".join(
            f"attempt {s['attempt']}: {s['kind']}, waited {s['waited']:.0f}s"
            for s in result.stalls), ""]
    if task is not None:
        lines += ["## Prompt", "", task.prompt, ""]
    for attempt in result.attempts:
        lines += [f"## Attempt {attempt.index} — `{attempt.outcome}`", ""]
        if attempt.model_error:
            lines += [f"The model call failed: {attempt.model_error}", ""]
            continue
        # A package task's attempt is already labelled blocks.
        if attempt.code.lstrip().startswith("```"):
            lines += [attempt.code.strip(), ""]
        else:
            lines += ["```" + fence, attempt.code.strip(), "```", ""]
        if attempt.outcome == langs.OK:
            lines += ["Every visible case passed.", ""]
            continue
        if attempt.error_codes:
            lines += [f"Error codes: {', '.join(attempt.error_codes)}", ""]
        if attempt.failed_cases:
            lines += ["Failed examples: " + ", ".join(str(i + 1) for i in attempt.failed_cases), ""]
        lines += ["```", attempt.log.strip()[-6000:], "```", ""]
    if result.hidden_outcome is not None:
        lines += [f"## Hidden cases — `{result.hidden_outcome}`", ""]
        if result.hidden_failed and task is not None:
            for i in result.hidden_failed[:5]:
                case = task.hidden[i]
                lines += [f"Hidden case {i + 1} input:", "```", case.input[:1500], "```",
                          "Expected:", "```", case.output[:1500], "```", ""]
        if result.hidden_outcome != langs.OK:
            lines += ["```", result.hidden_log.strip()[-4000:], "```", ""]
    return "\n".join(lines)


def write_run(directory: Path, scores: list[Score], results: list[TaskResult],
              tasks_by_id: dict, meta: dict) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "transcripts").mkdir(exist_ok=True)
    payload = {
        "meta": meta,
        "scores": {s.lang: s.to_json() for s in scores},
        "results": [r.to_json() for r in results],
    }
    (directory / "run.json").write_text(json.dumps(payload, indent=2), encoding="utf-8")
    (directory / "report.md").write_text(render_report(scores, results, meta), encoding="utf-8")
    for result in results:
        (directory / "transcripts" / f"{result.task_id}.{result.lang}.md").write_text(
            render_transcript(result, tasks_by_id.get(result.task_id)), encoding="utf-8")


def render_spread(runs: list[tuple[str, list[TaskResult], dict]]) -> str:
    """Repeated runs side by side, one row per metric: mean, then min–max.

    One run is a sample. A gap between languages smaller than the spread
    within one language across runs is noise.
    """
    langs = []
    for _, _, meta in runs:
        for lang in meta.get("langs", ["rask"]):
            if lang not in langs:
                langs.append(lang)
    per_lang = {lang: [score(results, lang, meta) for _, results, meta in runs
                       if lang in meta.get("langs", ["rask"])] for lang in langs}

    metrics = [
        ("pass rate", lambda s: s.pass_rate * 100, "{:.0f}%"),
        ("pass@1", lambda s: s.pass_at_1 * 100, "{:.0f}%"),
        ("bugs survived", lambda s: len(s.bugs_survived), "{:.1f}"),
        ("… wrong answer or timeout", lambda s: len(s.bugs_wrong), "{:.1f}"),
        ("… panic", lambda s: len(s.bugs_panicked), "{:.1f}"),
        ("escape hatches/solution",
         lambda s: (sum(s.hatches.values()) / s.hatch_solutions
                    if s.hatch_solutions and hatches.PATTERNS.get(s.lang) else None),
         "{:.1f}"),
        ("mean attempts", lambda s: s.attempts_mean, "{:.2f}"),
        ("attempts that didn't build", lambda s: s.compile_failures, "{:.1f}"),
        ("input tokens/task", lambda s: s.input_tokens / s.total if s.total else 0, "{:,.0f}"),
        ("… system prompt/task (est.)",
         lambda s: (s.system_tokens or 0) / s.total if s.total else 0, "{:,.0f}"),
        ("output tokens/task", lambda s: s.output_tokens / s.total if s.total else 0, "{:,.0f}"),
    ]

    def cell(scores, fn, fmt):
        if not scores:
            return "–"
        vals = [v for v in (fn(s) for s in scores) if v is not None]
        if not vals:
            return "–"
        mean = sum(vals) / len(vals)
        if len(vals) == 1:
            return fmt.format(mean)
        return f"{fmt.format(mean)} ({fmt.format(min(vals))}–{fmt.format(max(vals))})"

    lines = [
        "# Spread over repeated runs",
        "",
        "Runs: " + ", ".join(f"`{name}`" for name, _, _ in runs),
        "",
        "Each cell is the mean, then the lowest and highest run.",
        "",
        "| metric | " + " | ".join(langs) + " |",
        "|---|" + "---|" * len(langs),
    ]
    for label, fn, fmt in metrics:
        lines.append(f"| {label} | " + " | ".join(cell(per_lang[l], fn, fmt) for l in langs) + " |")

    lines += ["", "## Tasks that didn't pass every run", ""]
    for lang in langs:
        outcomes: dict[str, list[str]] = {}
        for _, results, meta in runs:
            for r in results:
                if r.lang == lang and not r.aborted:
                    outcomes.setdefault(r.task_id, []).append(
                        "pass" if r.solved else ("bug" if r.bug_survived else "fail"))
        flaky = {t: o for t, o in sorted(outcomes.items()) if any(x != "pass" for x in o)}
        lines.append(f"**{lang}**: " + (", ".join(f"`{t}` {'/'.join(o)}" for t, o in flaky.items())
                                        or "every task passed every run"))
        lines.append("")
    return "\n".join(lines)
