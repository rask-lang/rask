#!/usr/bin/env bash
# SPDX-License-Identifier: (MIT OR Apache-2.0)
#
# Memory-error gate.
#
# The leak gate measures one direction of "who frees this": memory nobody gave
# back. That is the polite half of the mistake. The other half is giving it back
# too early, or reading a field nobody wrote, and it has no symptom at all until
# the day it has a very bad one. Nothing measured it.
#
# Everything found in that direction so far was found by accident: a segfault in
# an example, an abort in a stress run, a gdb session on a flake. #1161 was a
# release placed one statement too early. #1202 dereferenced 0x1. The unwind
# thunk in #882 handed the allocator a stack address. Each of those is the same
# confusion the leak gate catches, pointed the other way, and each took a crash
# to notice.
#
# valgrind's memcheck sees the whole class before it crashes anything: a read of
# an uninitialised field, a free of something already freed, a write past the
# end of a block. It found two files within a minute of first being pointed at
# the suite — a pool built field by field that had grown two fields nobody
# initialised, which the leak gate, twelve other gates, CI and a 30x poisoned
# stack run all called green (#1223's sibling).
#
# Leaks are deliberately *not* checked here. The leak gate owns that question
# and holds a ledger of what is still expected; running both would give two
# answers to one question and let them drift.
#
# Files that are expected to trip memcheck go in tests/known_memcheck.txt with
# the issue that tracks them, the same shape as tests/known_leaks.txt. A file
# that stops tripping is reported so the line can be deleted.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RASK="$ROOT/compiler/target/release/rask"
SUITE="$ROOT/tests/suite"
KNOWN="$ROOT/tests/known_memcheck.txt"
source "$ROOT/tests/lib/fanout.sh"

if [ ! -x "$RASK" ]; then
  echo "error: rask binary not found; build with 'cargo build --release -p rask-cli'" >&2
  exit 1
fi

if ! command -v valgrind > /dev/null 2>&1; then
  echo "error: valgrind not found — this gate needs it (apt install valgrind)" >&2
  exit 1
fi

known_bad() {
  [ -f "$KNOWN" ] || return 1
  grep -qE "^$1([[:space:]]|#|$)" "$KNOWN"
}

# The verdict is memcheck's own output. There is no --error-exitcode here, and
# that is deliberate rather than an omission.
#
# It only applies when memcheck gets to choose the exit code, and on the
# findings that matter most it doesn't: a program that reads freed memory and
# then dies of the resulting SIGSEGV exits 139, because the signal killed it
# before valgrind could substitute anything. The first cut checked for 42 and
# counted every one of those as clean — quiet on exactly the loudest half of
# what this measures. Leaving the flag in afterwards would be worse than not
# having it: a reader would take it for the mechanism.
#
# With --quiet, memcheck prints nothing unless it found something, so any
# `==pid==` line on its channel is the finding, whole. The exit code then says
# only how the program itself ended, which is a separate question with its own
# column below.

green=0
bad=0
expected=0
broken=0
died=0
fixed=()
failures=()
new_names=()
unran=()
crashed=()
died_names=()

JOBS="${MEMCHECK_JOBS:-${JOBS:-$(nproc 2>/dev/null || echo 4)}}"
WORK="$(mktemp -d)"
BIN="$(mktemp -d)"
trap 'rm -rf "$WORK" "$BIN"' EXIT

# Splitting the suite across runners.
#
# This is the slowest thing in CI — 159s of the 261s gates-memory job, which
# made that job the long pole of the whole workflow at 4m24. valgrind is
# already fanned out across every core below, so the only lever left is more
# machines. `MEMCHECK_SHARDS=2 MEMCHECK_SHARD=1|2` runs half each.
#
# Stride, not contiguous blocks. The expensive files cluster — anything that
# spawns runs real threads under memcheck — so cutting the list in two down the
# middle would hand one shard most of them and leave the split doing nothing.
#
# Each shard reads the whole of known_memcheck.txt but only judges its own
# files, so a known-bad file that lives in the other shard is simply not this
# shard's business. Both have to pass; the workflow's `needs:` waits on the
# matrix as a whole.
SHARDS="${MEMCHECK_SHARDS:-1}"
SHARD="${MEMCHECK_SHARD:-1}"
if [ "$SHARDS" -lt 1 ] || [ "$SHARD" -lt 1 ] || [ "$SHARD" -gt "$SHARDS" ]; then
  echo "error: shard $SHARD of $SHARDS is not a shard that exists" >&2
  exit 1
fi

ALL=("$SUITE"/*.rk)
FILES=()
for i in "${!ALL[@]}"; do
  [ "$(( i % SHARDS ))" -eq "$(( SHARD - 1 ))" ] && FILES+=("${ALL[i]}")
done

# A shard that selected nothing would print a clean summary and exit 0, which
# is the one failure a gate must never have.
if [ "${#FILES[@]}" -eq 0 ]; then
  echo "error: shard $SHARD of $SHARDS matched no suite files — this gate would pass by checking nothing" >&2
  exit 1
fi

# Build the test binary, then run *that* under memcheck.
#
# Not `rask compile`: most suite files are `test` blocks with no `main`, so
# compiling them fails with "no `main` function to compile from" and 237 of 524
# files would sit in the not-measured column, which is a gate that measures the
# easy half. `RASK_KEEP_TEST_BIN` leaves the binary `rask test` built and prints
# where, which is the same binary the leak gate measures.
#
# Not valgrind on `rask test` itself either: that would instrument the compiler
# and only reach the program through --trace-children, at minutes per file.
#
# `--errors-for-leak-kinds=none --leak-check=no` is the point. This gate is
# about errors, not about memory still held at exit — the leak gate owns that
# question and has a ledger for it.
check_one() {
  local file="$1" name rc out bin
  name="$(basename "$file" .rk)"
  RASK_KEEP_TEST_BIN=1 timeout 180 "$RASK" test "$file" \
      > "$WORK/$name.build" 2>&1
  bin="$(sed -nE 's/.*test binary kept at (.*)$/\1/p' "$WORK/$name.build" | tail -1)"
  if [ -z "$bin" ] || [ ! -x "$bin" ]; then
    printf 'nobuild\n' > "$WORK/$name.result"
    return
  fi
  # A program killed by a signal makes the shell that ran it announce
  # "Segmentation fault", and that announcement comes from *this* shell's own
  # stderr, not the command's — redirecting the command, or wrapping it in a
  # subshell, doesn't move it. So the worker's stderr is parked for the length
  # of the run. A crash here is a finding to report in the summary, not a line
  # of noise in the middle of the gate's output.
  #
  # --track-origins turns "depends on uninitialised value(s)" into a report that
  # also names where the value came from, which is the difference between a
  # finding someone can act on and one they have to re-derive.
  exec 3>&2 2> /dev/null
  # `timeout` goes outside: inside, valgrind instruments `timeout` itself,
  # which only forks the program, and every file came back clean.
  timeout 240 valgrind --leak-check=no --errors-for-leak-kinds=none \
           --track-origins=yes --quiet "$bin" \
           > "$WORK/$name.out" 2> "$WORK/$name.vg"
  rc=$?
  exec 2>&3 3>&-
  rm -f "$bin"
  # Valgrind crashing is not a finding about the program. Its panic banner
  # ("the 'impossible' happened", "VALGRIND INTERNAL ERROR") has no `==pid==`
  # prefix, and the host stack trace after it has, so the line picked below
  # would be a frame inside memcheck itself and read as a memory error in the
  # program (#2101). The program wasn't measured; say that, with valgrind's
  # own words. Only a frame in the tool binary (`memcheck-amd64-linux`)
  # counts: a real finding's stack often runs through
  # `vgpreload_memcheck-*.so`, valgrind's malloc, and must stay a finding.
  if grep -qE "the 'impossible' happened|VALGRIND INTERNAL ERROR|\(in [^)]*/valgrind/memcheck-[^)/]*\)" "$WORK/$name.vg"; then
    out="$(grep -m1 -E "impossible|INTERNAL ERROR|valgrind:|vex:" "$WORK/$name.vg")"
    printf 'vgcrash\n%s\n' "${out:-no message}" > "$WORK/$name.result"
    return
  fi
  # A report from a thread other than the last one reported opens with a
  # "Thread 4:" line, which names nothing (#2378); the error is on the next.
  out="$(grep -E '^==[0-9]+== ' "$WORK/$name.vg" | sed -E 's/^==[0-9]+== //' \
         | grep -m1 -vE '^Thread [0-9]+:$')"
  printf '%s\n%s\n' "$rc" "$out" > "$WORK/$name.result"
}
export RASK WORK BIN

fan_out check_one "${FILES[@]}"

for file in "${FILES[@]}"; do
  name="$(basename "$file" .rk)"
  if [ ! -f "$WORK/$name.result" ]; then
    broken=$((broken + 1))
    unran+=("$name.rk (worker produced no result)")
    continue
  fi
  rc="$(sed -n 1p "$WORK/$name.result")"
  detail="$(sed -n 2p "$WORK/$name.result")"
  if [ "$rc" = "vgcrash" ]; then
    broken=$((broken + 1))
    unran+=("$name.rk (valgrind itself crashed: $detail)")
    continue
  fi
  if [ "$rc" = "nobuild" ]; then
    broken=$((broken + 1))
    unran+=("$name.rk (no test binary was built)")
    continue
  fi
  if [ -n "$detail" ]; then
    if known_bad "$name.rk"; then
      expected=$((expected + 1))
    else
      bad=$((bad + 1))
      failures+=("$name.rk — $detail")
      new_names+=("$name")
    fi
  elif [ "$rc" -ge 128 ]; then
    # Killed by a signal with memcheck silent, which is a different thing from
    # a test that failed: memcheck watched the whole run and had nothing to say,
    # yet the process died. A stack overflow, an abort, a raised signal — none
    # of them memory errors this tool sees. Named rather than folded into "not
    # measured", because "the instrument found nothing AND the program died" is
    # the one combination worth a second look.
    #
    # Still not a gate failure: the differential harness owns whether a program
    # runs. What this gate owes is not to call it clean.
    died=$((died + 1))
    crashed+=("$name.rk (killed by signal $((rc - 128)), memcheck silent)")
    died_names+=("$name")
  elif [ "$rc" -ne 0 ]; then
    # Exited nonzero under its own steam: a failed assertion, a `todo()`. The
    # run stopped early, so the code after it went unmeasured.
    broken=$((broken + 1))
    unran+=("$name.rk (exit $rc, nothing from memcheck)")
  else
    green=$((green + 1))
    if known_bad "$name.rk"; then
      fixed+=("$name.rk")
    fi
  fi
done

echo "──────────────────────────────────────────────────"
for f in "${failures[@]}"; do echo "MEMCHECK: $f"; done
# The first report in full, stack and origin included. A finding that comes
# and goes may never be seen again, and its first line alone ("Invalid write
# of size 4") says nothing about where (#2163, #2191).
for name in "${new_names[@]}"; do
  echo "── $name.rk, first valgrind report ──"
  sed -E 's/^==[0-9]+== ?//' "$WORK/$name.vg" | awk 'NR > 1 && $0 == "" { exit } { print "  " $0 }' | head -60
done
for f in "${fixed[@]}"; do echo "NO LONGER TRIPS MEMCHECK (delete its line from known_memcheck.txt): $f"; done
for f in "${crashed[@]}"; do echo "DIED WITH NOTHING FROM MEMCHECK: $f"; done
# The program's own last words. A fault on a page that is mapped but protected
# (a guard page, read-only data) is one memcheck doesn't report, and the
# runtime's "fatal: SIGSEGV at 0x..." line is then the only trace of where it
# landed (#2339).
for name in "${died_names[@]}"; do
  echo "── $name.rk, last lines of its stderr ──"
  tail -n 15 "$WORK/$name.vg" | sed 's/^/  /'
done
for f in "${unran[@]}"; do echo "NOT MEASURED: $f"; done
echo "──────────────────────────────────────────────────"
what="memcheck gate"
[ "$SHARDS" -gt 1 ] && what="memcheck gate (shard $SHARD of $SHARDS)"
echo "$what: $green clean, $expected known-bad, $bad new," \
     "$died died with memcheck silent, $broken not measured"

[ "$bad" -eq 0 ] && [ "${#fixed[@]}" -eq 0 ] || exit 1
exit 0
