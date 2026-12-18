#!/bin/sh
# Builds the WebAssembly core into web/pkg (built in a fresh directory first; the previous web/pkg is moved
# aside under target/, never deleted). Needs the wasm32-unknown-unknown target and wasm-bindgen
# (version pinned in crates/wasm/Cargo.toml). wasm-opt is used if installed.
# FEATURES="" builds without xlsx import and export (about 0.25 MB gzip smaller).
# Also builds the scripting engine (crates/script) to web/script-pkg: a separate wasm that the page loads only
# when Scripts is opened or run, inside a Web Worker (web/script-worker.js).
set -eu
cd "$(dirname "$0")/.."
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
limit=""
if command -v systemd-run >/dev/null 2>&1; then limit="systemd-run --user --scope -q -p MemoryMax=3G nice -n 15"; fi
stamp="$(date +%Y%m%d-%H%M%S)-$$"

# build_pkg <cargo package> <wasm file stem> <web directory> [cargo features] [rustflags]: build, bind, optimize, swap in.
build_pkg() {
  pkg="$1"; stem="$2"; out="$3"; feats="${4-}"; flags="${5-}"
  if [ -n "$feats" ]; then set -- --features "$feats"; else set --; fi
  RUSTFLAGS="$flags" $limit cargo build -p "$pkg" --profile wasm --target wasm32-unknown-unknown "$@"
  new="target/$out-new-$stamp"
  wasm-bindgen --target web --out-dir "$new" --out-name "$stem" "target/wasm32-unknown-unknown/wasm/$stem.wasm"
  ls -l "target/wasm32-unknown-unknown/wasm/$stem.wasm" "$new/${stem}_bg.wasm"
  if command -v wasm-opt >/dev/null 2>&1; then
    wasm-opt -Oz --enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int --enable-mutable-globals \
      "$new/${stem}_bg.wasm" -o "$new/${stem}_bg.opt.wasm" \
      && mv "$new/${stem}_bg.opt.wasm" "$new/${stem}_bg.wasm"
    ls -l "$new/${stem}_bg.wasm"
  fi
  if [ -e "web/$out" ]; then mv "web/$out" "target/$out-old-$stamp"; fi
  mv "$new" "web/$out"
}
build_pkg evolve-drive-wasm evolve_drive_wasm pkg "${FEATURES-xlsx}"
build_pkg evolve-drive-script evolve_drive_script script-pkg "" '--cfg getrandom_backend="wasm_js"'
