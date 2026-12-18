// SPDX-License-Identifier: (MIT OR Apache-2.0)
// What the browser build can't do.
//
// The playground is rask-miri and the C runtime built for wasm64. Threads are
// fibers taking turns on the page's one thread and the clock is virtual, so
// `spawn`, channels and `time` work. What a browser tab has no way to reach
// is the OS: files, stdin, sockets. An example that needs one can't run here
// and is left out of the dropdown, worked out from the source rather than a
// list someone has to keep updated.
const BROWSER_GAPS = [
    { pattern: /^\s*import\s+fs\b/m, reason: 'reads files' },
    { pattern: /^\s*import\s+io\b/m, reason: 'uses stdin/stdout directly' },
    { pattern: /^\s*import\s+net\b/m, reason: 'opens sockets' },
    { pattern: /^\s*import\s+http\b/m, reason: 'serves HTTP' },
    { pattern: /^\s*extern\s+"C"|^\s*import\s+c\b/m, reason: 'calls C functions' },
];

function browserGap(source) {
    const reasons = BROWSER_GAPS.filter(g => g.pattern.test(source)).map(g => g.reason);
    if (reasons.length === 0) return null;
    return reasons.join(', ');
}

module.exports = { browserGap };
