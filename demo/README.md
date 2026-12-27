# Browser-only demo

The whole site, running in a visitor's browser with no server, for GitHub
Pages. Nothing anyone does in it leaves their browser.

## How it works

- `party-demo` (`src/demo_main.rs`, `src/demo.rs`) is the real router,
  templates and DuckDB database compiled to WebAssembly with Emscripten.
  The build leaves out what a browser can't do: sending email or browser
  notifications, the admin API, the installer. `build.rs` sets
  `cfg(browser)` for it; what has a browser version lives in pairs of files
  picked by path (`src/platform.rs` / `src/platform_browser.rs`,
  `src/push/deliver.rs` / `src/push/no_deliver.rs`), so few lines need it.
- `worker.js` is a service worker that answers every request for the site's
  pages with it. The database is a file in the module's memory, saved to
  IndexedDB after each request and restored when the worker starts again.
  Stylesheets and scripts come from the static site as usual.
- `index.html` (also served as `404.html`) installs the worker, then
  reloads into the demo's front page (`/demo`), where visitors choose a
  host or guest to be. "Start over" there wipes the saved database.

Because service workers can't see or set cookies, the demo keeps its own
cookie jar. Because GitHub Pages serves a project under `/<repo>/`, it takes
that prefix off requests and puts it back on links and redirects.

## Building

Needs `rustup target add wasm32-unknown-emscripten` and Emscripten's `emcc`
on `PATH` (tested with 7.0.5).

```sh
demo/build.sh                   # for https://<owner>.github.io/party-time/
demo/build.sh "" target/site    # for a site at a domain's root
```

The output folder (`target/demo-site` by default) is a static site. To try it
locally, serve it at the same path it was built for, e.g.:

```sh
mkdir -p /tmp/www && ln -sfn "$PWD/target/demo-site" /tmp/www/party-time
python3 -m http.server -d /tmp/www 8000   # then open http://localhost:8000/party-time/
```

`.github/workflows/demo.yml` builds and publishes it on every push to `main`
(turn on Settings > Pages > Source: GitHub Actions first).

## Tests

The library's tests also run as WebAssembly under Node:

```sh
CARGO_TARGET_WASM32_UNKNOWN_EMSCRIPTEN_RUNNER=node \
    cargo test --target wasm32-unknown-emscripten --lib
```
