#!/usr/bin/env node
// SPDX-License-Identifier: (MIT OR Apache-2.0)
//
// Runs the playground in headless Chromium against the examples' goldens.
//
// Every example the dropdown offers (browser-gaps.js) that has a golden in
// tests/golden/ and needs no arguments or stdin runs through the real page
// loader (rask.js + pkg/rask.wasm), and its output must match the golden after
// the example's own normalizer, same as tests/examples_gate.sh does natively.
// So the browser has to print what native prints, `spawn` and channels included.
// Also runs one file in test mode and asks for the version.
//
// Usage: node docs/playground/smoke.js   (after build-wasm.sh)
// Needs the `playwright` package; CHROMIUM_CHANNEL=chrome uses an installed
// Chrome instead of Playwright's own Chromium.

const { chromium } = require('playwright');
const { execSync } = require('child_process');
const fs = require('fs');
const http = require('http');
const path = require('path');
const { browserGap } = require('./browser-gaps.js');

const ROOT = path.resolve(__dirname, '../..');
const GOLDEN = path.join(ROOT, 'tests/golden');
const LIMIT_MS = 60000;

function examples() {
    const out = [];
    for (const file of fs.readdirSync(path.join(ROOT, 'examples')).sort()) {
        if (!file.endsWith('.rk')) continue;
        const name = file.slice(0, -3);
        const g = (ext) => path.join(GOLDEN, name + ext);
        if (!fs.existsSync(g('.out')) || fs.existsSync(g('.args')) || fs.existsSync(g('.stdin'))) continue;
        const source = fs.readFileSync(path.join(ROOT, 'examples', file), 'utf8');
        if (browserGap(source)) continue;
        out.push({ name, source, golden: fs.readFileSync(g('.out'), 'utf8'), normalize: g('.normalize') });
    }
    return out;
}

// Trailing newlines dropped, as the shell's `$(...)` does in examples_gate.sh.
function normalize(text, file) {
    if (fs.existsSync(file)) text = execSync(`sh "${file}"`, { input: text, encoding: 'utf8' });
    return text.replace(/\n+$/, '');
}

// What went to stdout, which is all a golden file holds; stderr comes back
// inside <span class="stderr">, possibly with colour spans nested in it.
function stdoutOnly(html) {
    let out = '', depth = 0, inErr = 0;
    for (const part of html.split(/(<\/?span[^>]*>)/)) {
        if (part.startsWith('<span')) {
            depth++;
            if (!inErr && part.includes('class="stderr"')) inErr = depth;
        } else if (part === '</span>') {
            if (depth === inErr) inErr = 0;
            depth--;
        }
        if (!inErr) out += part;
    }
    return out;
}

// The page answers in HTML (ANSI colours become spans).
function plain(html) {
    return html.replace(/<[^>]+>/g, '')
        .replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&quot;/g, '"')
        .replace(/&#39;/g, "'").replace(/&amp;/g, '&');
}

function serve(dir) {
    const types = { '.js': 'text/javascript', '.wasm': 'application/wasm' };
    return http.createServer((req, res) => {
        if (req.url === '/') {
            res.writeHead(200, { 'content-type': 'text/html' });
            return res.end('<!doctype html><title>smoke</title>');
        }
        const file = path.join(dir, decodeURIComponent(req.url.split('?')[0]));
        fs.readFile(file, (err, data) => {
            if (err) { res.writeHead(404); return res.end(); }
            res.writeHead(200, { 'content-type': types[path.extname(file)] || 'text/plain' });
            res.end(data);
        });
    });
}

async function call(browser, url, mode, source) {
    const page = await browser.newPage();
    const errors = [];
    page.on('console', (m) => { if (m.type() === 'error') errors.push(m.text()); });
    await page.goto(url);
    let timer;
    const timeout = new Promise((r) => { timer = setTimeout(() => r({ ok: false, html: `no answer in ${LIMIT_MS / 1000}s` }), LIMIT_MS); });
    const answer = page.evaluate(async ([mode, source]) => {
        const rask = await (await import('/rask.js')).load('/pkg/rask.wasm');
        if (mode === 'version') return { ok: true, html: await rask.version() };
        return mode === 'test' ? rask.test(source) : rask.run(source);
    }, [mode, source]);
    const res = await Promise.race([timeout, answer.catch((e) => ({ ok: false, html: String(e) }))]);
    clearTimeout(timer);
    await page.close({ runBeforeUnload: false }).catch(() => {});
    if (errors.length) res.html += '\n' + errors.join('\n');
    return res;
}

async function main() {
    const server = serve(__dirname).listen(0);
    await new Promise((r) => server.once('listening', r));
    const url = `http://localhost:${server.address().port}/`;
    const browser = await chromium.launch(process.env.CHROMIUM_CHANNEL ? { channel: process.env.CHROMIUM_CHANNEL } : {});
    let failed = 0;
    const fail = (what, detail) => { failed++; console.log(`FAIL ${what}\n${detail}\n`); };

    const version = await call(browser, url, 'version', '');
    if (!version.ok || !/\d+\.\d+/.test(version.html)) fail('version', version.html);

    for (const ex of examples()) {
        const t0 = Date.now();
        const res = await call(browser, url, 'run', ex.source);
        const got = normalize(plain(stdoutOnly(res.html)), ex.normalize);
        const want = normalize(ex.golden, ex.normalize);
        if (!res.ok || got !== want) {
            fail(ex.name, `--- golden\n${want}\n--- browser (ok=${res.ok})\n${got}`);
        } else {
            console.log(`ok   ${ex.name} (${Date.now() - t0} ms)`);
        }
    }

    const tests = await call(browser, url, 'test', fs.readFileSync(path.join(ROOT, 'examples/test_example.rk'), 'utf8'));
    if (!tests.ok || !/7 of 7 passed/.test(plain(tests.html))) fail('test mode (test_example.rk)', plain(tests.html));
    else console.log('ok   test mode (test_example.rk)');

    await browser.close();
    server.close();
    if (failed) {
        console.log(`${failed} failed`);
        process.exit(1);
    }
}

main().catch((e) => { console.error(e); process.exit(1); });
