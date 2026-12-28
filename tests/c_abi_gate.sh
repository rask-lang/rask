#!/usr/bin/env bash
# SPDX-License-Identifier: (MIT OR Apache-2.0)
#
# C structs and 128-bit integers passed and returned by value, on aarch64
# under qemu.
#
# Each calling convention cuts a struct argument up its own way, and the
# x86_64 test (`a_c_struct_goes_by_value` in rask-cli) only ever saw System V.
# Applied on aarch64 it passed `{float, float}` packed into one register where
# C reads two, so the sum came back NaN; `{double, long}` went half in a float
# register and the sum came back 1; and a 24-byte struct crashed the compiler,
# because AArch64 passes it by the address of a copy and Cranelift can't copy
# one onto the stack there. aarch64 is tier 1, and no CI machine runs it.
#
# 128-bit integers start at an even register there and push every later
# argument onto the stack when only x7 is left (#2392).
#
# Same fixtures as the x86_64 tests, cross-compiled and run under qemu-user.
# Needs `aarch64-linux-gnu-gcc` and `qemu-aarch64` (apt: gcc-aarch64-linux-gnu
# libc6-dev-arm64-cross qemu-user). Without them it skips;
# C_ABI_GATE_REQUIRE_AARCH64=1 makes that a failure, as CI sets it.
#
# Usage:  tests/c_abi_gate.sh
# Exit:   0 = matches, 1 = a wrong number or a failed build, 2 = setup error.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RASK="$ROOT/compiler/target/release/rask"
FIX="$ROOT/compiler/crates/rask-cli/tests/fixtures"

if [ ! -x "$RASK" ]; then
  echo "error: rask binary not found; build with 'cargo build --release -p rask-cli'" >&2
  exit 2
fi
if ! command -v aarch64-linux-gnu-gcc > /dev/null 2>&1 || ! command -v qemu-aarch64 > /dev/null 2>&1; then
  if [ "${C_ABI_GATE_REQUIRE_AARCH64:-0}" = 1 ]; then
    echo "FAIL  aarch64: aarch64-linux-gnu-gcc or qemu-aarch64 missing"
    exit 1
  fi
  echo "skip  aarch64: no aarch64-linux-gnu-gcc / qemu-aarch64"
  exit 0
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

status=0

# Build `stem.c` and `stem.rk` for aarch64, run the result under qemu, and
# check that every expected line is in its output.
check() {
  local stem="$1"; shift
  if ! aarch64-linux-gnu-gcc -c "$FIX/$stem.c" -o "$WORK/$stem.c.o" 2> "$WORK/cc.err"; then
    cat "$WORK/cc.err"
    exit 2
  fi
  if ! RASK_RUNTIME_DIR="${RASK_RUNTIME_DIR:-$ROOT/compiler/runtime}" RASK_EXTRA_CFLAGS="$WORK/$stem.c.o" \
      "$RASK" compile --target aarch64-linux "$FIX/$stem.rk" -o "$WORK/$stem" > "$WORK/build.log" 2>&1; then
    echo "FAIL  aarch64: $stem.rk didn't build"
    sed 's/^/      /' "$WORK/build.log" | head -20
    status=1
    return
  fi
  qemu-aarch64 -L /usr/aarch64-linux-gnu "$WORK/$stem" > "$WORK/$stem.out" 2>&1
  local bad=0 expected
  for expected in "$@"; do
    if ! grep -qx "$expected" "$WORK/$stem.out"; then
      echo "FAIL  aarch64 $stem: expected \`$expected\`"
      bad=1
    fi
  done
  if [ "$bad" -ne 0 ]; then
    sed 's/^/      /' "$WORK/$stem.out"
    status=1
  fi
}

check c_struct "fields 6 7 4" "area 42" "vec2 3.75" "vec2d 3.75" "stamp 41.5" \
  "triple 321" "rgba 4321" "mixed 50" "seg 4321" "tri 321" \
  "pair after five 4391" "pair after seven 4504" "pair last 4355" "pair last back 30 3 4" \
  "stamp no ints 79141" "stamp no floats 329058" \
  "back rect 3 4" "back vec2 1.5 2.5" "back vec2d 1.25 2.5" \
  "back stamp 0.5 7" "back triple 1 2 3" "back rgba 10 11 12 13" \
  "back seg 1 2 3 4" "back tri 5 6 7" "round trip 42" \
  "called area 42" "called vec2 3.75" "called stamp 41.5" \
  "called triple 321" "called seg 4321" "called make 34" \
  "called make vec2 26.5" "called make stamp 70.5" \
  "called make triple 321" "called make tri 765" \
  "called pair after five 4391" "called pair after seven 4504" "called pair last 4355" "called closure 45"

check c_i128 "after one 1512366075204170930115394234220888866" \
  "after five 1512366075204170930115394234220888956" \
  "after seven 1512366075204170930115394234220889069" \
  "swap 36893488147419103233" \
  "called 3024732150408341860230788468441777733"

[ "$status" -ne 0 ] && exit 1
echo "ok    aarch64: structs and 128-bit integers arrive as C reads them, and come back as C wrote them"
