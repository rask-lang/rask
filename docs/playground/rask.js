// SPDX-License-Identifier: (MIT OR Apache-2.0)
// Loads the playground's wasm (compiler/crates/rask-wasm) and runs requests
// on it. Shared by the playground, the book's Run buttons and the landing page.
//
// The module is compiled once; every request gets a fresh instance, so
// nothing a program left behind is there for the next, and a trap only loses
// its own instance.
//
// Rask tasks are fibers on the one thread. Each fiber is a wasm stack the
// runtime suspends through JSPI (`WebAssembly.Suspending`/`promising`): a
// switch suspends the current stack and resumes or starts the next one on a
// microtask. Needs memory64 and JSPI: Chrome 137+, Firefox 153+.

export function supported() {
    return typeof WebAssembly.Suspending === 'function' && typeof WebAssembly.promising === 'function';
}

export async function load(url) {
    if (!supported()) {
        throw new Error('This browser lacks WebAssembly JSPI, which the playground needs (Chrome 137+ or Firefox 153+).');
    }
    const module = await WebAssembly.compileStreaming(fetch(url));
    const call = (name, source) => request(module, name, source);
    const text = r => r.text;
    return {
        version: () => call('rask_version', '').then(text),
        // { ok, html }: the output, or why it failed.
        run: async source => {
            const r = await call('rask_run', source);
            return { ok: r.status === 0, html: r.text };
        },
        // { ok, html }: the test report, benchmarks after it.
        test: async source => {
            const HAS_BENCHMARKS = 4;
            const t = await call('rask_test', source);
            let ok = (t.status & 3) === 0;
            let report = t.text;
            if (t.status & HAS_BENCHMARKS) {
                const b = await call('rask_bench', source);
                ok = ok && b.status === 0;
                report += b.text;
            }
            return { ok, html: report };
        },
        // The diagnostics as a JSON report.
        check: source => call('rask_check', source).then(r => JSON.parse(r.text)),
    };
}

async function request(module, name, source) {
    const waiting = new Map();
    let failed;
    const failure = new Promise((_, reject) => { failed = reject; });
    let fiberStart;

    // Hand the thread to fiber `next`: start it, or resume its suspended stack.
    function go(next, start) {
        queueMicrotask(() => {
            if (start) {
                fiberStart(BigInt(next)).catch(failed);
            } else {
                const resume = waiting.get(next);
                waiting.delete(next);
                resume();
            }
        });
    }

    const imports = {
        rask: {
            suspend: new WebAssembly.Suspending((self, next, start) => {
                const parked = new Promise(resolve => waiting.set(Number(self), resolve));
                go(Number(next), start);
                return parked;
            }),
            schedule: (next, start) => go(Number(next), start),
            now: realtime => (realtime ? Date.now() : performance.now()),
        },
    };
    const instance = await WebAssembly.instantiate(module, imports);
    const e = instance.exports;
    fiberStart = WebAssembly.promising(e.rask_fiber_start);

    const bytes = new TextEncoder().encode(source);
    const at = Number(e.rask_input(BigInt(bytes.length)));
    new Uint8Array(e.memory.buffer, at, bytes.length).set(bytes);

    let status;
    try {
        status = await Promise.race([WebAssembly.promising(e[name])(), failure]);
    } catch (err) {
        // A trap: a stack overflow, or a bug in the compiler or runtime.
        console.error(err);
        const what = err instanceof RangeError
            ? 'The program ran out of stack.'
            : `The playground crashed on this program: ${err}\n\nThat is a compiler bug, not your code. Please report it at https://github.com/rask-lang/rask/issues; the program is the whole repro.`;
        // What it printed before the trap still belongs on the page.
        let before = '';
        try {
            e.rask_output_after_trap();
            before = new TextDecoder().decode(new Uint8Array(e.memory.buffer, Number(e.rask_result()), Number(e.rask_result_len())));
        } catch (_) {
            // The trap left the instance unusable; the message alone will do.
        }
        if (before && !before.endsWith('\n')) before += '\n';
        return { status: 1, text: before + escape(what) };
    }
    const ptr = Number(e.rask_result());
    const len = Number(e.rask_result_len());
    const text = new TextDecoder().decode(new Uint8Array(e.memory.buffer, ptr, len));
    return { status, text };
}

function escape(s) {
    return s.replace(/[<>&"']/g, c => ({ '<': '&lt;', '>': '&gt;', '&': '&amp;', '"': '&quot;', "'": '&#39;' })[c]);
}
