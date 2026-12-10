// SPDX-License-Identifier: (MIT OR Apache-2.0)
//
// The "Try Rask" box on the front page.
//
// The interpreter is a 16 MB wasm module. Loading that to render a landing page
// would be indefensible, so nothing loads until the first Run — the box is a
// textarea and a button until someone actually wants to run something, and then
// it says what it's doing while the module arrives.
//
// No editor library either. CodeMirror is the right call in the full playground,
// where you write real programs; here it would be a second download for a
// fifteen-line snippet, and a textarea takes the same typing.

// What the box starts with.
//
// It has to read without comments, so it shows things a reader recognises on
// sight: an error type that carries its own message, a function that returns
// a value or an error with no wrapper around either, and a caller that
// handles the error where it happens.
//
// Lines stay under about 48 characters so the box needs no sideways scroll on
// a phone.
import { highlight } from '/rask-highlight.js?v=1bdc284fbe43';

const SNIPPET = `@message
enum OrderError {
    @message("we don't sell {name}")
    Unknown(name: string)
    @message("only {left} {name} left")
    Short(name: string, left: i64)
}

func order(
    stock: Map<string, i64>,
    name: string,
    count: i64,
) -> i64 or OrderError {
    let left = stock.get(name)
        ?? return OrderError.Unknown(name)
    if left < count {
        return OrderError.Short(name, left)
    }
    return left - count
}

func main() {
    mut stock = Map.new()
    stock.insert("coffee", 12)
    stock.insert("milk", 1)

    for name in ["coffee", "milk", "tea"] {
        let left = order(stock, name, 2)
            catch e => {
                println("sorry, {e}")
                continue
            }
        println("{name}: {left} left")
    }
}`;

const PLAYGROUND = '/app/';

// A textarea can't colour its own text, so the box is a highlighted <pre> with
// a transparent textarea sitting exactly on top of it: you type into the
// textarea, you read the <pre>. The two have to agree on every metric that
// moves a glyph — font, size, line height, padding, wrapping — or the caret
// drifts away from the letters, so the CSS sets those on both together.
//
// Colouring is shared with the showcase pages (shared/rask-highlight.js).

let wasm = null;
let loading = null;

/// Fetch and start the interpreter, once.
function interpreter() {
    if (!loading) {
        // Both URLs carry the build stamp. The binary needs its own: the glue
        // resolves it as `new URL('rask_wasm_bg.wasm', import.meta.url)`, and
        // resolving a relative path against a URL drops the query, so stamping
        // the glue alone would leave the 6 MB module on a fixed name.
        loading = import('/app/pkg/rask_wasm.js?v=1bdc284fbe43')
            .then(async module => {
                await module.default({ module_or_path: '/app/pkg/rask_wasm_bg.wasm?v=1bdc284fbe43' });
                wasm = new module.Playground();
                return wasm;
            })
            .catch(err => {
                // Let the next press try again rather than wedging the box.
                loading = null;
                throw err;
            });
    }
    return loading;
}

function grow(area) {
    area.style.height = 'auto';
    area.style.height = `${area.scrollHeight}px`;
}

/// Wire an editor and a Run control to the interpreter.
///
/// Both skins on the page are this: the hero, where Run is a filled button
/// under the code, and the examples further down, where it is a word in the
/// window's caption and no output shows until someone asks for it. What
/// differs is the chrome, so that is all the callers pass.
function runner({ area, paint, run, out, onEdit }) {
    function repaint() {
        paint.innerHTML = highlight(area.value);
    }

    repaint();
    // An editor in a tab that isn't showing has no height to measure, and a
    // phone turned sideways rewraps the lines. Either way the width changes,
    // so that is when to measure again.
    let width = -1;
    new ResizeObserver(() => {
        if (area.clientWidth !== width) {
            width = area.clientWidth;
            grow(area);
        }
    }).observe(area);
    area.addEventListener('input', () => {
        repaint();
        grow(area);
        if (onEdit) { onEdit(area.value); }
    });
    // The textarea scrolls on its own when a line runs long; the paint layer
    // has to follow or the two drift apart.
    area.addEventListener('scroll', () => {
        paint.parentElement.scrollTop = area.scrollTop;
        paint.parentElement.scrollLeft = area.scrollLeft;
    });

    const base = out.className.split(' ')[0];
    function say(text, kind) {
        out.hidden = false;
        out.textContent = text;
        out.className = `${base}${kind ? ` ${kind}` : ''}`;
    }

    async function press() {
        run.disabled = true;
        say(wasm ? 'Running…' : 'Starting the interpreter…');

        try {
            const rask = await interpreter();
            const result = rask.run(area.value);
            say(result || '(no output)', 'ok');
        } catch (error) {
            // `Playground::run` answers `Result<String, String>`, so a compiler
            // or runtime diagnostic arrives as a string, already escaped by the
            // Rust side with spans for its colours. Anything else means the
            // module itself fell over, or never arrived.
            if (typeof error === 'string') {
                // The spans inside do the colouring, so the block keeps the
                // normal code foreground. `bad` would paint the source line
                // and the text after `fix:` red along with everything else.
                out.hidden = false;
                out.innerHTML = error;
                out.className = `${base} diag`;
            } else {
                say(`Couldn't start the interpreter: ${error.message || error}\n\n` +
                    'The full playground may have better luck.', 'bad');
            }
        } finally {
            run.disabled = false;
        }
    }

    run.addEventListener('click', press);
    area.addEventListener('keydown', event => {
        if (event.key === 'Enter' && (event.ctrlKey || event.metaKey)) {
            event.preventDefault();
            press();
        }
    });
}

const EDITOR = `
    <pre class="try-paint" aria-hidden="true"><code></code></pre>
    <textarea spellcheck="false" autocapitalize="off" autocomplete="off"
              autocorrect="off" aria-label="Rask code"></textarea>`;

export function mountTry(root) {
    if (!root) { return; }

    root.innerHTML = `
        <div class="try-editor">${EDITOR}</div>
        <div class="try-bar">
            <button type="button" class="btn solid try-run">Run</button>
            <a class="try-open" href="${PLAYGROUND}">Open in the playground &rarr;</a>
        </div>
        <pre class="try-output" aria-live="polite"></pre>`;

    const area = root.querySelector('textarea');
    const open = root.querySelector('.try-open');
    area.value = SNIPPET;

    runner({
        area,
        paint: root.querySelector('.try-paint > code'),
        run: root.querySelector('.try-run'),
        out: root.querySelector('.try-output'),
        // Carry whatever is in the box through to the full playground.
        onEdit: text => { open.href = `${PLAYGROUND}?code=${btoa(encodeURIComponent(text))}`; },
    });
}

/// Upgrade a code window in the page into a runnable one.
///
/// The markup starts as a plain `<pre><code>` holding the program, so the
/// example reads the same with JavaScript off — just without colour and
/// without a Run. The quiet half of the brief is here: Run is a word in the
/// caption rather than a button under the code, and the output element stays
/// hidden until it has something to say, so a reader scrolling past sees an
/// ordinary code sample.
export function mountExample(figure) {
    const source = figure.querySelector('pre > code').textContent.replace(/\n$/, '');
    const caption = figure.querySelector('figcaption');

    figure.querySelector('pre').outerHTML = `
        <div class="try-editor">${EDITOR}</div>
        <pre class="try-output" aria-live="polite" hidden></pre>`;

    const run = document.createElement('button');
    run.type = 'button';
    run.className = 'window-run';
    run.textContent = 'Run';
    caption.appendChild(run);

    const area = figure.querySelector('textarea');
    area.value = source;

    runner({
        area,
        paint: figure.querySelector('.try-paint > code'),
        run,
        out: figure.querySelector('.try-output'),
    });
}

mountTry(document.getElementById('try-rask'));
document.querySelectorAll('figure.window.runnable').forEach(mountExample);
