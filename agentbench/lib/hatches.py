# SPDX-License-Identifier: (MIT OR Apache-2.0)
"""Escape hatches in a final solution.

A program that passes its tests can still have got there by stepping around
the language: a `.clone()` to quiet the borrow checker, an `.unwrap()` instead
of handling the error, shared mutable state behind `Rc<RefCell>`. Each is a
place the language asked a question and the model declined to answer it. The
count, per final solution, says how often each language makes that the easy
way out.

Go has no hatches to count: what it doesn't check at compile time shows up as
a panic on the hidden cases, which is counted there.

Comments and string literals are blanked first so `"unwrap()"` in an output
string doesn't count.
"""

from __future__ import annotations

import re

PATTERNS: dict[str, list[tuple[str, re.Pattern]]] = {
    "rust": [
        ("clone", re.compile(r"\.clone\(\)")),
        ("unwrap/expect", re.compile(r"\.(?:unwrap|expect)\(")),
        ("Rc<RefCell>", re.compile(r"\bRc\s*<\s*RefCell\b")),
        ("Arc<Mutex>", re.compile(r"\bArc\s*<\s*Mutex\b")),
        ("'static", re.compile(r"'static\b")),
        ("unsafe", re.compile(r"\bunsafe\b")),
    ],
    "rask": [
        ("clone", re.compile(r"\.clone\(\)")),
        # Postfix `!` (force an Option or a Result): right after a name or a
        # closing bracket, and not the start of `!=`.
        ("!", re.compile(r"(?<=[\w\)\]])!(?!=)")),
        ("as any", re.compile(r"\bas\s+any\b")),
        ("unsafe", re.compile(r"\bunsafe\b")),
    ],
    "go": [],
}

_LINE_COMMENT = re.compile(r"//[^\n]*")
_BLOCK_COMMENT = re.compile(r"/\*.*?\*/", re.S)
_STRING = re.compile(r'"(?:\\.|[^"\\\n])*"')
_RUST_CHAR = re.compile(r"'(?:\\.|[^'\\\n])'")


def _blank(text: str, lang: str) -> str:
    text = _STRING.sub('""', text)
    if lang == "rust":
        text = _RUST_CHAR.sub("' '", text)
    text = _BLOCK_COMMENT.sub(" ", text)
    return _LINE_COMMENT.sub("", text)


def count(lang: str, source: str | dict[str, str]) -> dict[str, int]:
    """Hatches by kind, over every file of the solution. Kinds with none are left out."""
    files = source.values() if isinstance(source, dict) else [source]
    out: dict[str, int] = {}
    for text in files:
        bare = _blank(text, lang)
        for name, pattern in PATTERNS.get(lang, []):
            n = len(pattern.findall(bare))
            if n:
                out[name] = out.get(name, 0) + n
    return out


def added(lang: str, source: str | dict[str, str],
          starter: str | dict[str, str] | None) -> dict[str, int]:
    """Hatches in `source` beyond those in the starter it was changed from.

    A change task hands the model a working program; hatches already in it
    are the task author's, not the model's."""
    mine = count(lang, source)
    if starter is None:
        return mine
    given = count(lang, starter)
    return {k: n - given.get(k, 0) for k, n in mine.items() if n > given.get(k, 0)}
