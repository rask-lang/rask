<!-- id: determinism -->
<!-- status: proposed -->
<!-- summary: Every source of nondeterminism enumerated and disposed of — sim mode replays from a seed, production runs at full speed -->
<!-- depends: concurrency/async.md, concurrency/runtime.md, stdlib/collections.md, stdlib/time.md, stdlib/random.md, memory/unsafe.md -->

# Determinism Contract

Determinism is a property of an execution mode, not a tax on the language. Production builds run at full speed with no determinism overhead. **Sim mode** (`rask test --sim`) makes execution a pure function of a seed: same binary, same seed, same recorded inputs → identical execution, including failures.

This file is the promise. The machine that keeps it — scheduler, virtual clock, fault vocabulary, replay output — is [sim.md](sim.md).

This is the foundation for commitment 3 of [NORTH_STAR.md](../NORTH_STAR.md): no unreproducible failures. Prior art: FoundationDB's simulation, TigerBeetle's VOPR. Rask's design makes this cheaper than it was for them — I/O is stdlib-mediated (no function coloring means every syscall goes through the runtime), tasks run on a runtime-owned scheduler, and no operation hands an address back as a number (D11).

## The promise

| Rule | Description |
|------|-------------|
| **D1: Seed determinism** | In sim mode, execution is a deterministic function of (binary, seed, recorded external inputs). Every failure reproduces from its seed |
| **D2: Zero production cost** | Sim mode is a runtime mode, not a compilation dialect. Production builds carry no determinism instrumentation. The only always-on choices are semantic ones (D7) |
| **D3: Same code** | Programs are not written differently for sim. The same binary logic runs in both modes; only the runtime beneath it is swapped |

The governing rule for every disposal below: **production may be nondeterministic only in ways sim can explore (interleavings, timings, faults, orders), never in ways sim can't express (divergent semantics).** A behavior difference between the two modes that sim can't reach through its seed space is a hole in the contract.

## Sources of nondeterminism and their disposal

Every source is listed here. A source not listed is a spec bug.

| Rule | Source | Disposal |
|------|--------|----------|
| **D4: Task scheduling** | Green task interleaving | Sim runs one task at a time; task switch order drawn from the seed. Adversarial schedules (pathological interleavings) are a seed away, not a fluke |
| **D5: Time** | `Instant`, `SystemTime`, timers, sleep | Virtual clock in sim, advanced by the scheduler. Already runtime-mediated |
| **D6: Randomness** | `random` module | All generators derive from the sim seed |
| **D7: Map iteration order** | Hash order | Seeded hash order, seed owned by the mode: production seeds per process (HashDoS mitigation; accidental order-dependence can't take root), sim derives the seed from the sim seed (replay-exact, and seed search varies the order so order-dependent code fails under test). No mode guarantees an observable order — code that needs one sorts explicitly, or uses `OrderedMap`. Making `Map` itself insertion-ordered was considered and rejected: order-preserving removal costs O(n) or compaction pauses, and the index layer taxes every lookup. Keys whose hashes are equal are the one place the seed can't reach: they keep the order they went in, because a type with only `eq` gives nothing else to break the tie with. That stays inside "no observable order" (two maps with the same keys can still iterate differently); it only means seed search can't shuffle them. A key type whose `hash` covers its whole value never hits it |
| **D7a: Ordered map** | `OrderedMap` iteration | Insertion order, the same in every mode and on every machine. A separate type, so only code that asks for an order pays the index layer and the amortized compaction (`std.collections/OM1–OM3`) |
| **D8: Container slot allocation** | Which slot an insert takes, and a handle's generation | Deterministic function of the operation sequence. This is what a round trip preserves (`mem.relocatable/NP1`) and what a node's slot number records (`mem.racks/RK12`) |
| **D9: I/O** | Network, disk, file system | Sim substitutes simulated implementations behind the same stdlib surface. Fault injection (partitions, slow disks, torn writes) is driven by the seed |
| **D10: External inputs** | Env, args, stdin, wall-clock start | Fixed or recorded as part of the sim scenario |
| **D11: Addresses** | Pointer values leaking into logic | No address-of, and no operation yields an address as a number. `Link<T>` is the exception that shaped the rule: it *is* an address and it *is* storable (`mem.racks/RK2`), so ordering links is rejected outright rather than being impossible for want of a reference type — `<` and `sort` over links would answer from the allocator (`mem.racks/RK11`, E0406). A link used as a `Map` key hashes its node's slot number (`mem.racks/RK12`), not its address, so replay walks the buckets in the same order. Holds for Rask code only: linked C can hash or sort by a pointer freely, so sim gives the C side a fixed-base allocator (`sim/B8`) |
| **D12: Floats** | FP evaluation | The same bits on every machine and on both backends, in any mode. The basic operations and `sqrt` are IEEE's and correctly rounded; the transcendentals (`sin`, `exp`, `pow`, `atan2`, …) are CORE-MATH's, also correctly rounded, never the platform's libm; nothing fuses `a * b + c` into one rounding; every thread runs round-to-nearest with subnormals kept. What still differs is a NaN's payload, so the bits are canonical wherever a program can see them (`to_bits`, a SIMD `bitcast`). SIMD lanes are held to the same, with one lane count on every target and one fixed order for reductions (`type.simd/DT1`–DT3); an auto-vectorized loop gives the scalar loop's bits. `tests/float_gate.sh` holds it to that on x86-64 and aarch64. The one exception is the playground: its wasm interpreter has no C toolchain and uses Rust's math, which can differ in the last bit (#1758) |
| **D13: OS threads** | `Thread.spawn`, true parallelism | Outside the contract. Sim mode rejects raw thread spawns; `ThreadPool` work is scheduled deterministically like tasks. Production parallelism is nondeterministic by nature — the promise is that sim explores the interleavings, not that production replays them |
| **D14: FFI / unsafe** | C calls, raw pointers | Outside the contract. The capability metadata (`struct.build`) already tracks which code reaches `ffi`/`unsafe`; sim mode reports or rejects it. Recorded shims are future work |

## What sim mode is for

- **Reproducible tests:** a failing test prints its seed; the seed replays the exact execution, including task interleaving and injected faults.
- **Interleaving search:** run the same test across thousands of seeds to explore schedules no wall-clock test would hit.
- **Fault injection:** network partitions, disk errors, and slow peers as seed-driven scenario, not hand-built mocks.

## Open questions

- **Record-replay in production:** capturing real inputs for after-the-fact replay is a heavier feature than sim and is not part of this contract yet.

Panic interaction (formerly open here) is settled: panic point, message, and unwind order are deterministic and replay-stable — `ctrl.panic/PD1–PD3`.
