# Differential fuzzer

`gen.py` writes random Rask programs that should type-check, terminate and
have one right answer. `fuzz.py` runs each one natively (with the leak check
on) and on the MIR interpreter, and saves every program where they disagree,
the compiler panics, the native binary leaks, or compiling takes too long.
It's the same idea as Csmith: nobody has to happen to write the program that
trips a codegen bug.

```sh
cd compiler && cargo build --release -p rask-cli && cd ..
tools/fuzz/fuzz.py run --time 3600            # random start seed, printed
tools/fuzz/fuzz.py run --seed 1000 --count 200 --size 2
tools/fuzz/fuzz.py one 1176                   # replay one seed
tools/fuzz/fuzz.py reduce tools/fuzz/out/found/1176.rk
```

Findings land in `tools/fuzz/out/found/SEED.rk` with `SEED.txt` beside it:
both outputs, the first differing line, and a signature. Programs `rask check`
rejects go to `out/invalid/`; that's usually the generator's fault, so run
with `-v` after changing it.

The same seed always gives the same program. Integers are reduced below
100003 after every operation, divisors are never zero and indexes are taken
modulo the length, so nothing can overflow or panic. Every value is folded
into a checksum `h` that's printed along the way.

## Reducing

`reduce` uses [Shrink Ray](https://github.com/DRMacIver/shrinkray)
(`pip install shrinkray`). It pins the program's signature, for example
`diverge:ok:ok` or `crash:compile:<panic site>`, so the shrink can't drift to
a different bug. The check it runs is `fuzz.py test FILE SIG`, which exits 0
while FILE still fails with SIG. That works on hand-written programs too:

```sh
tools/fuzz/fuzz.py reduce examples/big.rk           # signature worked out for you
tools/fuzz/fuzz.py reduce prog.rk --sig leak
```

Shrink Ray 26.x calls `tree_sitter_language_pack.downloaded_languages()`,
which 2.x of that package dropped, so it dies at startup with an
`AttributeError`. `pip install "tree-sitter-language-pack<2"` fixes it.

A program `rask check` rejects is filed under `out/invalid/`, not reported.
The generator means every program to be valid, so each one there is either a
generator bug or a checker that refuses valid code; look through them now and
then.

It isn't a CI gate. A random seed per push would make CI red for bugs the
push didn't cause; run it locally and file what it finds.
