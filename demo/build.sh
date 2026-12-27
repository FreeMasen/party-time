#!/bin/sh
# Builds the browser-only demo into a folder ready for GitHub Pages (or any
# static host).
#
#   demo/build.sh [BASE] [OUT]
#
# BASE is the path the site is served at: "/<repo>" for a GitHub Pages
# project site (the default, "/party-time"), or "" at a domain's root.
# OUT defaults to target/demo-site.
#
# Needs: rustup target add wasm32-unknown-emscripten, and Emscripten's emcc
# on PATH. The other build settings are in .cargo/config.toml.
set -eu
cd "$(dirname "$0")/.."

BASE="${1-/party-time}"
OUT="${2:-target/demo-site}"

cargo rustc --locked --profile demo --target wasm32-unknown-emscripten \
    --features browser-demo --bin party-demo -- \
    -C link-arg=--embed-file -C "link-arg=$PWD/public/templates@/public/templates" \
    -C link-arg=-sENVIRONMENT=worker \
    -C link-arg=-sMODULARIZE=1 \
    -C link-arg=-sEXPORT_NAME=PartyDemo \
    -C link-arg=-sEXPORTED_RUNTIME_METHODS=FS,HEAPU8

BUILT=target/wasm32-unknown-emscripten/demo
rm -rf "$OUT"
mkdir -p "$OUT"
cp "$BUILT/party-demo.js" "$BUILT/party_demo.wasm" "$OUT/"
cp demo/worker.js "$OUT/demo-worker.js"
cp -R public/css public/js "$OUT/"
sed "s#__BASE__#$BASE#" demo/index.html > "$OUT/index.html"
cp "$OUT/index.html" "$OUT/404.html"
# GitHub Pages runs Jekyll otherwise, which skips some files.
touch "$OUT/.nojekyll"

echo "Built the demo in $OUT for $BASE/"
