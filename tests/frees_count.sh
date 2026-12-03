#!/usr/bin/env bash
# SPDX-License-Identifier: (MIT OR Apache-2.0)
#
# v0.8 part A's number: suite programs whose memory is right with the old
# per-kind free passes switched off.
#
# Native decides where to free each kind of value in its own pass (closures,
# `any` boxes, containers, strings), each guessing from what looks freshly
# made. Part A replaces them with one pass that frees what the declarations
# say. `RASK_OLD_FREES=off` leaves the old ones out, so whatever this counts
# clean is what the new pass covers on its own. The old passes go at 100%.
#
# A file is clean when it builds, its tests pass, the leak checker finds
# nothing (`RASK_LEAK_CHECK=1`, exit 97 otherwise) and memcheck reports no
# memory error. One run under valgrind answers both: the runtime's leak report
# is about its own allocations, memcheck's about bad reads and frees.
#
# Not a gate: it prints the number and the files, and exits 0. Files a ledger
# expects to leak or trip memcheck with the old passes on are left in, because
# the new pass has to get those right too.
#
#   tests/frees_count.sh             # the whole suite
#   tests/frees_count.sh FILE...     # just these, with the reason for each
#   FREES_OLD=on tests/frees_count.sh   # the same count with the old passes on

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RASK="$ROOT/compiler/target/release/rask"
source "$ROOT/tests/lib/fanout.sh"

if [ ! -x "$RASK" ]; then
  echo "error: rask binary not found; build with 'cargo build --release -p rask-cli'" >&2
  exit 1
fi
if ! command -v valgrind > /dev/null 2>&1; then
  echo "error: valgrind not found (apt install valgrind)" >&2
  exit 1
fi

if [ "$#" -gt 0 ]; then FILES=("$@"); else FILES=("$ROOT"/tests/suite/*.rk); fi
OLD="${FREES_OLD:-off}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# One line per file: the verdict, then a detail.
#   clean · leak <n> · memcheck <first finding> · fail <exit> · nobuild
check_one() {
  local file="$1" name bin rc vg
  name="$(slot "$file")"
  RASK_OLD_FREES="$OLD" RASK_KEEP_TEST_BIN=1 timeout 180 "$RASK" test "$file" \
      > "$WORK/$name.build" 2>&1
  bin="$(sed -nE 's/.*test binary kept at (.*)$/\1/p' "$WORK/$name.build" | tail -1)"
  if [ -z "$bin" ] || [ ! -x "$bin" ]; then
    echo "nobuild" > "$WORK/$name.result"
    return
  fi
  # The shell announces a crash on its own stderr; park it (memcheck_gate.sh).
  exec 3>&2 2> /dev/null
  RASK_LEAK_CHECK=1 timeout 240 valgrind --leak-check=no --errors-for-leak-kinds=none \
      --quiet "$bin" > "$WORK/$name.out" 2> "$WORK/$name.vg"
  rc=$?
  exec 2>&3 3>&-
  rm -f "$bin"
  vg="$(grep -m1 -E '^==[0-9]+== ' "$WORK/$name.vg" | sed -E 's/^==[0-9]+== //')"
  if [ -n "$vg" ]; then
    echo "memcheck $vg" > "$WORK/$name.result"
  elif [ "$rc" -eq 97 ]; then
    echo "leak $(grep -m1 -oE '[0-9]+ allocations? never released' "$WORK/$name.vg" "$WORK/$name.out" | sed 's/^[^:]*://')" \
      > "$WORK/$name.result"
  elif [ "$rc" -ne 0 ]; then
    echo "fail exit $rc" > "$WORK/$name.result"
  else
    echo "clean" > "$WORK/$name.result"
  fi
}
export RASK WORK OLD
export -f slot

fan_out check_one "${FILES[@]}"

clean=0 leak=0 mem=0 fail=0 nobuild=0
for file in "${FILES[@]}"; do
  r="$(cat "$WORK/$(slot "$file").result" 2>/dev/null || echo "nobuild worker left no result")"
  case "$r" in
    clean) clean=$((clean + 1)) ;;
    leak*) leak=$((leak + 1)) ;;
    memcheck*) mem=$((mem + 1)) ;;
    fail*) fail=$((fail + 1)) ;;
    *) nobuild=$((nobuild + 1)) ;;
  esac
  [ "$r" = clean ] || echo "$(basename "$file"): $r"
done
echo "──────────────────────────────────────────────────"
echo "frees (old passes $OLD): $clean clean of ${#FILES[@]} — $leak leak, $mem memcheck, $fail fail, $nobuild no build"
