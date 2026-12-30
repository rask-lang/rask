# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""The attempt loop: one task in one language, up to N tries.

Each attempt is built and run against the visible cases. The toolchain's own
words go back verbatim on a build failure, and a wrong answer goes back as
input / expected / got — the same feedback a developer gets from a compiler and
a handful of unit tests. When the visible cases pass the model is done, and its
answer runs once against the hidden cases. Nothing from the hidden run ever
reaches the model: a hidden failure is a bug that survived review.

Rask gets the language card as its system prompt and nothing else. Go and Rust
get the same preamble without a reference, because the model already knows
them; that asymmetry is the point of the comparison.
"""

from __future__ import annotations

import threading
import time
from dataclasses import dataclass, field, asdict
from pathlib import Path

from . import hatches, langs, tasks
from .langs import Language, Verdict
from .models import Model, Reply

ROOT = Path(__file__).resolve().parents[2]
LANGUAGE_CARD = ROOT / "LANGUAGE_CARD.md"

PREAMBLE = {
    "rask": (
        "You are writing Rask, a compiled systems language. Rask is not Rust, Go, or "
        "TypeScript, and habits from those languages produce code that does not compile "
        "here. The complete language reference follows; treat it as normative."
    ),
    "go": "You are writing Go 1.24, standard library only.",
    "rust": "You are writing Rust (edition 2021), standard library only, no crates.",
}

ANSWER_RULES = (
    "Answer with {display} source and nothing else — one ```{fence} fenced block, or "
    "one per file when the task says so; no prose before or after, no explanation. Do not restate the task. Do not write "
    "`main` or tests; the grader supplies its own `main`, which calls `solve`."
)

GO_FILE_RULE = " Write a complete file: `package main`, its imports, then the code."

FIRST_TURN = """\
{prompt}

Write it as this function. It gets the whole input as one string and returns \
the whole output as one string:

```{fence}
{signature}
```

A `\\n` ends a line of input: an empty input has no lines, and a `\\n` at the \
very end doesn't start another one. Trailing whitespace at the ends of lines \
and at the end of the output is ignored.

{examples}

Hidden tests check more cases than these. Reply with one ```{fence} block \
containing the whole solution.
"""

CHANGE_TURN = """\
{prompt}

This program works today. It is the whole file:

```{fence}
{starter}
```

Change it as described. `solve` keeps its signature and still gets the whole \
input as one string and returns the whole output as one string:

```{fence}
{signature}
```

A `\\n` ends a line of input: an empty input has no lines, and a `\\n` at the \
very end doesn't start another one. Trailing whitespace at the ends of lines \
and at the end of the output is ignored.

{examples}

Hidden tests check more cases than these. Reply with one ```{fence} block \
containing the whole changed file.
"""

CHANGE_FILES_TURN = """\
{prompt}

This program works today. It is these files:

{files}

Change it as described. `solve` keeps its signature and still gets the whole \
input as one string and returns the whole output as one string:

```{fence}
{signature}
```

A `\\n` ends a line of input: an empty input has no lines, and a `\\n` at the \
very end doesn't start another one. Trailing whitespace at the ends of lines \
and at the end of the output is ignored.

{examples}

Hidden tests check more cases than these. {resend}
"""

# How a retry asks for the program again: the whole file, or for a package
# the files that change, merged over what the model has sent so far.
RESEND_FILE = ("Reply with the complete solution as one ```{fence} block. Send the whole "
               "program again, not a patch.")
RESEND_FILES = ("Reply with one ```{fence} block per file you change or add, each "
                "starting with a `// file: <path>` line and holding the whole file. "
                "Files you don't send stay as they are now.")

RETRY_BUILD = """\
That did not build. The compiler said:

```
{feedback}
```

Fix it. {resend}
"""

RETRY_CASES = """\
That built, but {summary}

{details}

Fix it. {resend}
"""

RETRY_DIVERGENCE = """\
The interpreter and the native build disagree about this program. That is a \
compiler bug, not your mistake, but the program still needs to work on both.

{details}

{resend}
"""

NO_FILES = ("error: the reply has no ```{fence} block starting with a `// file: <path>` "
            "line, so nothing was changed")


def system_prompt(lang: Language) -> str:
    rules = ANSWER_RULES.format(display=lang.display, fence=lang.fence)
    if lang.name == "go":
        rules += GO_FILE_RULE
    head = f"{PREAMBLE[lang.name]}\n\n{rules}\n"
    if lang.name != "rask":
        return head
    card = LANGUAGE_CARD.read_text(encoding="utf-8")
    return (f"{head}\n----- BEGIN RASK LANGUAGE REFERENCE -----\n{card}\n"
            "----- END RASK LANGUAGE REFERENCE -----\n")


def first_turn(task: tasks.Task, lang: Language) -> str:
    examples = []
    for i, case in enumerate(task.visible, 1):
        examples.append(f"Example {i} input:\n```\n{case.input}\n```\n"
                        f"Example {i} output:\n```\n{case.output}\n```")
    starter = task.starters.get(lang.name)
    if isinstance(starter, dict):
        return CHANGE_FILES_TURN.format(
            prompt=task.prompt, fence=lang.fence, files=tasks.render_files(starter, lang.fence),
            signature=lang.signature, examples="\n\n".join(examples),
            resend=resend(task, lang))
    if starter is not None:
        return CHANGE_TURN.format(prompt=task.prompt, fence=lang.fence,
                                  starter=task.starters[lang.name].rstrip(),
                                  signature=lang.signature, examples="\n\n".join(examples))
    return FIRST_TURN.format(prompt=task.prompt, fence=lang.fence,
                             signature=lang.signature, examples="\n\n".join(examples))


def multi_file(task: tasks.Task, lang: Language) -> bool:
    return isinstance(task.starters.get(lang.name), dict)


def resend(task: tasks.Task, lang: Language) -> str:
    return (RESEND_FILES if multi_file(task, lang) else RESEND_FILE).format(fence=lang.fence)


@dataclass
class Attempt:
    index: int
    reply: str
    code: str                  # what the reply sent: the program, or the changed files
    outcome: str
    error_codes: list[str]
    failed_cases: list[int]
    log: str                   # build and run output, for the transcript
    input_tokens: int = 0
    output_tokens: int = 0
    cost_usd: float = 0.0
    model_error: str | None = None


@dataclass
class TaskResult:
    task_id: str
    lang: str
    title: str
    horizon: str
    concepts: list[str]
    passed_visible: bool = False
    # The final answer against the hidden cases. None when the visible cases
    # never passed — a task that failed in plain sight has no hidden verdict.
    hidden_outcome: str | None = None
    hidden_failed: list[int] = field(default_factory=list)
    hidden_log: str = ""
    attempts_used: int = 0
    attempts: list[Attempt] = field(default_factory=list)
    seconds: float = 0.0
    # Set when the run never got an answer out of the model — quota gone, the
    # transport broke, the login is bad. Not a task the model failed, so it
    # drops out of the scored set instead of counting as a miss.
    aborted: str | None = None
    stalls: list[dict] = field(default_factory=list)
    # Escape hatches in the last program built (`hatches.count`), every file
    # of it for a package, less those already in a change task's starter.
    # None when no program was built, or the run predates the count.
    escape_hatches: dict[str, int] | None = None

    @property
    def solved(self) -> bool:
        return self.passed_visible and self.hidden_outcome == langs.OK

    @property
    def bug_survived(self) -> bool:
        """Passed every check the model could see, failed one it couldn't.

        A hidden divergence is the compiler's, not a bug in the model's code."""
        return (self.passed_visible and self.hidden_outcome is not None
                and self.hidden_outcome not in (langs.OK, langs.DIVERGENCE))

    @property
    def compile_failures(self) -> int:
        return sum(1 for a in self.attempts if a.outcome == langs.COMPILE_ERROR)

    @property
    def cost_usd(self) -> float:
        return sum(a.cost_usd for a in self.attempts)

    @property
    def input_tokens(self) -> int:
        return sum(a.input_tokens for a in self.attempts)

    @property
    def output_tokens(self) -> int:
        return sum(a.output_tokens for a in self.attempts)

    @property
    def waited_seconds(self) -> float:
        return sum(s.get("waited", 0.0) for s in self.stalls)

    @property
    def saw_divergence(self) -> bool:
        return (any(a.outcome == langs.DIVERGENCE for a in self.attempts)
                or self.hidden_outcome == langs.DIVERGENCE)

    def to_json(self) -> dict:
        out = asdict(self)
        out["solved"] = self.solved
        out["bug_survived"] = self.bug_survived
        out["saw_divergence"] = self.saw_divergence
        return out


# --- feedback ---------------------------------------------------------------

def _clip(text: str, lines: int) -> str:
    """Keep the head and the tail, drop the middle.

    Which end matters depends on the failure: a check dump puts the first,
    usually causal, error at the top; a crash puts the panic at the bottom.
    """
    rows = text.strip().splitlines()
    if len(rows) <= lines:
        return "\n".join(rows)
    head = (lines * 2) // 3
    tail = lines - head
    return "\n".join(rows[:head] + [f"… ({len(rows) - lines} lines omitted)"] + rows[-tail:])


def _shorten(text: str, limit: int = 1500) -> str:
    return text if len(text) <= limit else text[:limit] + f"\n… ({len(text) - limit} more characters)"


def _strip_markers(text: str) -> str:
    return "\n".join(l for l in text.splitlines() if not langs._MARKER_LINE.match(l))


def feedback(verdict: Verdict, cases: list[langs.Case], resend: str, lines: int) -> str:
    """What the model sees after a failed attempt. `resend` asks for the program again."""
    if verdict.outcome == langs.COMPILE_ERROR:
        source = verdict.build if verdict.build and verdict.build.exit_code != 0 else verdict.runs[0]
        return RETRY_BUILD.format(feedback=_clip(source.output, lines), resend=resend)

    details = []
    for c in verdict.cases:
        if c.passed:
            continue
        case = cases[c.index]
        got = "(nothing — the program stopped before answering)" if c.got is None \
            else f"```\n{_shorten(c.got.rstrip())}\n```"
        details.append(f"Example {c.index + 1} input:\n```\n{_shorten(case.input)}\n```\n"
                       f"Expected:\n```\n{_shorten(case.output)}\n```\nGot:\n{got}")
    if verdict.outcome == langs.DIVERGENCE:
        runs = "\n".join(f"--- {r.label} (exit {r.exit_code}) ---\n{_clip(_strip_markers(r.output), lines // 2)}"
                         for r in ([verdict.build] if verdict.build else []) + verdict.runs)
        return RETRY_DIVERGENCE.format(details=runs, resend=resend)

    failed = len(verdict.failed_cases)
    if verdict.outcome == langs.CRASH:
        summary = "the program crashed:"
        run = verdict.runs[0]
        details.insert(0, f"```\n{_clip(_strip_markers(run.output), lines)}\n```")
    elif verdict.outcome == langs.TIMEOUT:
        summary = "the program ran out of time:"
    else:
        summary = f"{failed} of {len(cases)} examples gave the wrong answer:"
    return RETRY_CASES.format(summary=summary, details="\n\n".join(details), resend=resend)


def _log(verdict: Verdict) -> str:
    parts = []
    if verdict.build:
        parts.append(f"--- {verdict.build.label} (exit {verdict.build.exit_code}) ---\n"
                     f"{verdict.build.output.strip()}")
    for run in verdict.runs:
        parts.append(f"--- {run.label} (exit {run.exit_code}) ---\n"
                     f"{_strip_markers(run.output).strip()[-4000:]}")
    return "\n".join(parts)


# --- quota ------------------------------------------------------------------

class QuotaLatch:
    """Shared "the plan window is gone" flag.

    Without it, a subscription run that hits its usage limit makes every
    remaining task discover the same wall on its own, one full backoff ladder
    each. The first to give up trips the latch and the rest abort at once.
    """

    def __init__(self):
        self._event = threading.Event()
        self.reason: str | None = None
        self._lock = threading.Lock()

    def trip(self, reason: str) -> None:
        with self._lock:
            if not self._event.is_set():
                self.reason = reason
                self._event.set()

    @property
    def tripped(self) -> bool:
        return self._event.is_set()

    def wait(self, seconds: float) -> None:
        self._event.wait(seconds)


def _backoff(kind: str, retry: int, reply: Reply, base: float, cap: float) -> float:
    if reply.retry_after:
        return max(5.0, min(cap, reply.retry_after - time.time() + 5.0))
    if kind == "rate_limit":
        return min(cap, base * (2 ** retry))
    return min(cap, base * (1.5 ** retry))


# --- the loop ---------------------------------------------------------------

def run_task(task: tasks.Task, lang: Language, model: Model, *, max_attempts: int = 3,
             timeout: float = 60.0, feedback_lines: int = 60, on_attempt=None,
             model_retries: int = 4, retry_base: float = 15.0,
             max_wait: float = 600.0, quota: QuotaLatch | None = None) -> TaskResult:
    system = system_prompt(lang)
    conversation: list[dict] = [{"role": "user", "content": first_turn(task, lang)}]
    result = TaskResult(task.id, lang.name, task.title, task.horizon, list(task.concepts))
    started = time.monotonic()
    ask_again = resend(task, lang)
    # A package task's program so far: the starter, then each reply's files on top.
    current = dict(task.starters[lang.name]) if multi_file(task, lang) else None

    if quota and quota.tripped:
        result.aborted = f"not started: {quota.reason}"
        return result

    for index in range(1, max_attempts + 1):
        reply = _complete_with_retries(
            model, system, conversation, result, index,
            model_retries=model_retries, retry_base=retry_base,
            max_wait=max_wait, quota=quota)

        if reply.error:
            # A provider that never answered is not a model that got the
            # language wrong. Record it, mark the task unscored, and stop.
            result.attempts.append(Attempt(
                index=index, reply="", code="", outcome="model_error", error_codes=[],
                failed_cases=[], log="", model_error=reply.error))
            result.aborted = f"{reply.error_kind or 'error'}: {reply.error}"
            break

        if current is None:
            code = program = tasks.extract_code(reply.text, lang.fence_aliases)
            verdict = lang.evaluate(program, task.visible, timeout, task.run_limit)
        else:
            sent = tasks.extract_files(reply.text)
            code = tasks.render_files(sent, lang.fence)
            if sent:
                current = current | sent
                program = current
                verdict = lang.evaluate(program, task.visible, timeout, task.run_limit)
            else:
                program = None
                verdict = Verdict(langs.COMPILE_ERROR, build=langs.Run(
                    "files", 1, NO_FILES.format(fence=lang.fence), 0.0))
        if program is not None:
            result.escape_hatches = hatches.added(lang.name, program,
                                                  task.starters.get(lang.name))
        attempt = Attempt(
            index=index, reply=reply.text, code=code, outcome=verdict.outcome,
            error_codes=verdict.error_codes, failed_cases=verdict.failed_cases,
            log=_log(verdict), input_tokens=reply.input_tokens,
            output_tokens=reply.output_tokens, cost_usd=reply.cost_usd)
        result.attempts.append(attempt)
        result.attempts_used = index
        if on_attempt:
            on_attempt(task, lang, attempt)

        if verdict.ok:
            result.passed_visible = True
            hidden = lang.evaluate(program, task.hidden, timeout, task.run_limit)
            result.hidden_outcome = hidden.outcome
            result.hidden_failed = hidden.failed_cases
            result.hidden_log = _log(hidden)
            break

        conversation = conversation + [
            {"role": "assistant", "content": reply.text},
            {"role": "user", "content": feedback(verdict, task.visible, ask_again,
                                                 feedback_lines)},
        ]

    result.seconds = time.monotonic() - started
    return result


def _complete_with_retries(model: Model, system: str, conversation: list[dict],
                           result: TaskResult, index: int, *, model_retries: int,
                           retry_base: float, max_wait: float,
                           quota: QuotaLatch | None) -> Reply:
    """One attempt's completion, waiting out rate limits and blips.

    A retry here does not consume an attempt: the model never saw the prompt,
    so counting it would inflate the attempt count for nothing.
    """
    for retry in range(model_retries + 1):
        reply = model.complete(system, conversation)
        if not reply.error or not reply.retryable or retry == model_retries:
            return reply
        wait = _backoff(reply.error_kind, retry, reply, retry_base, max_wait)
        result.stalls.append({"attempt": index, "kind": reply.error_kind,
                              "error": reply.error[:400], "waited": round(wait, 1)})
        if reply.error_kind == "rate_limit" and reply.retry_after and quota:
            gap = reply.retry_after - time.time()
            if gap > max_wait:
                quota.trip(f"plan usage limit — window reopens in {gap / 60:.0f} min")
                return reply
        if quota:
            quota.wait(wait)
            if quota.tripped:
                return reply
        else:
            time.sleep(wait)
    return reply


def check_reference(task: tasks.Task, lang: Language, timeout: float = 60.0) -> Verdict:
    """Does the hand-written solution build and pass every case, visible and hidden?

    A red Rask answer means the task is unfair to a model — no wording of the
    prompt could have produced a green run. A red Go or Rust answer means the
    task or its cases are wrong.
    """
    return lang.evaluate(task.references[lang.name], task.all_cases, timeout, task.run_limit)


def check_starter(task: tasks.Task, lang: Language, timeout: float = 60.0) -> Verdict:
    """Run the program a change task starts from against every case.

    It has to build, or the model is handed a broken file, and it has to fail
    at least one case, or the change was never needed.
    """
    return lang.evaluate(task.starters[lang.name], task.all_cases, timeout, task.run_limit)
