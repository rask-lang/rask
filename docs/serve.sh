#!/bin/bash
# SPDX-License-Identifier: (MIT OR Apache-2.0)
set -e

cd "$(dirname "$0")"

build_site() {
    echo "Building website..."

    # The palette lives in shared/tokens.css and is served from the site root.
    # The book's theme @imports it from there, so it has to exist before mdbook
    # runs for the book to come out in the right colours.
    mkdir -p build
    cp shared/tokens.css build/tokens.css
    # Rask's words, read by the book, the playground and the Try box alike.
    cp shared/rask-vocabulary.js build/rask-vocabulary.js
    cp shared/rask-highlight.js build/rask-highlight.js

    cd book
    mdbook build -d ../build/book
    cd ..

    cp landing/index.html build/index.html
    cp landing/landing.css build/landing.css
    cp landing/try.js build/try.js

    mkdir -p build/showcase
    cp -r showcase/* build/showcase/

    # Rebuild playground examples from examples/*.rk
    node playground/build-examples.js

    # Copy playground to /app/ if it exists (playground/build-wasm.sh makes pkg/)
    if [ -d "playground/pkg" ]; then
        mkdir -p build/app
        cp -r playground/*.html playground/*.js playground/*.css playground/*.png build/app/ 2>/dev/null || true
        cp -r playground/pkg build/app/
    fi

    # The blog. Rendered from writing/*.md by examples/markdown_renderer.rk,
    # so it needs the compiler built: `cargo build --release -p rask-cli`.
    node blog/build.js

    # Same cache-busting the deploy does, with the clock instead of a commit:
    # locally every rebuild should be a new URL, since you're rebuilding
    # precisely because something changed. Last, so everything is in build/.
    STAMP="$(date +%s)"
    find build -type f \( -name '*.html' -o -name '*.css' -o -name '*.js' \) -print0 \
      | xargs -0 sed -i "s/?v=dev/?v=$STAMP/g"

    echo "Build complete at $(date +%H:%M:%S)"
}

# Initial build
build_site

echo ""
echo "Server running at http://localhost:8080"
echo "Watching for changes in book/, landing/, showcase/, blog/, shared/ and writing/..."
echo "Press Ctrl+C to stop"
echo ""

# Start server in background
python3 -m http.server 8080 --directory build &
SERVER_PID=$!

# Cleanup on exit
trap "kill $SERVER_PID 2>/dev/null" EXIT

# Watch for changes and rebuild
while true; do
    inotifywait -qr -e modify,create,delete book/src book/theme landing/ showcase/ shared/ blog/ ../writing/ ../examples/ 2>/dev/null && {
        echo ""
        build_site
    }
done
