# Rask Playground

Browser-based interactive playground for trying Rask code.

## Architecture

- **Frontend**: CodeMirror 6 editor with One Dark theme
- **Backend**: the compiler, `rask-miri` and the C runtime compiled to wasm64 (`compiler/crates/rask-wasm`)
- **Features**: Live execution, example programs, URL sharing

## Development

### Building Examples

Examples are loaded from `../../examples/*.rk` files. When you add or modify examples:

```bash
cd docs/playground
node build-examples.js
```

This generates `examples.js` with all examples organized into:
- **Learn Rask** (01-07): Pedagogical examples teaching concepts
- **More Examples**: Full programs (HTTP server, grep clone, etc.)

### Adding New Examples

1. Create a `.rk` file in `examples/`:
   - Learning examples: Use prefix `01_`, `02_`, etc.
   - Other examples: Use descriptive names

2. Rebuild examples:
   ```bash
   node build-examples.js
   ```

3. Examples automatically populate the dropdown

### Building WASM

```bash
pip install ziglang          # clang 19+ for the C runtime; or set RASK_WASM_CC
rustup toolchain install nightly --component rust-src
sh docs/playground/build-wasm.sh
```

That writes `pkg/rask.wasm`. To run every example with a golden output in
headless Chromium and compare:

```bash
NODE_PATH=$(npm root -g) node docs/playground/smoke.js
```

### Local Development

Serve with any static server:
```bash
python3 -m http.server 8000
# or
npx serve .
```

Open http://localhost:8000

## Files

- `index.html` - Main playground UI
- `playground.js` - CodeMirror setup, WASM integration, event handlers
- `playground.css` - Styling
- `examples.js` - **Auto-generated** from `examples/*.rk`
- `build-examples.js` - Build script for examples
- `rask.js` - Loads `pkg/rask.wasm` and runs the scheduler's task switches
- `build-wasm.sh` - Builds `pkg/rask.wasm`
- `smoke.js` - Runs the examples in a browser against their golden output
- `pkg/` - The WASM module

## Deployment

Deployed to GitHub Pages via `.github/workflows/docs.yml`:
- Builds WASM module
- Generates examples.js
- Deploys to `https://rask-lang.dev/app/`
