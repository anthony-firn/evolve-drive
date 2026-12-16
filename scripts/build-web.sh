#!/bin/sh
# Builds the WebAssembly core into web/pkg (built in a fresh directory first; the previous web/pkg is moved
# aside under target/, never deleted). Needs the wasm32-unknown-unknown target and wasm-bindgen
# (version pinned in crates/wasm/Cargo.toml). wasm-opt is used if installed.
# FEATURES="" builds without xlsx import and export (about 0.25 MB gzip smaller).
set -eu
cd "$(dirname "$0")/.."
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
limit=""
if command -v systemd-run >/dev/null 2>&1; then limit="systemd-run --user --scope -q -p MemoryMax=3G nice -n 15"; fi
$limit cargo build -p evolve-drive-wasm --profile wasm --target wasm32-unknown-unknown --features "${FEATURES-xlsx}"
stamp="$(date +%Y%m%d-%H%M%S)-$$"
new="target/web-pkg-new-$stamp"
wasm-bindgen --target web --out-dir "$new" --out-name evolve_drive_wasm \
  target/wasm32-unknown-unknown/wasm/evolve_drive_wasm.wasm
ls -l target/wasm32-unknown-unknown/wasm/evolve_drive_wasm.wasm "$new/evolve_drive_wasm_bg.wasm"
if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt -Oz --enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int --enable-mutable-globals \
    "$new/evolve_drive_wasm_bg.wasm" -o "$new/evolve_drive_wasm_bg.opt.wasm" \
    && mv "$new/evolve_drive_wasm_bg.opt.wasm" "$new/evolve_drive_wasm_bg.wasm"
  ls -l "$new/evolve_drive_wasm_bg.wasm"
fi
if [ -e web/pkg ]; then mv web/pkg "target/web-pkg-old-$stamp"; fi
mv "$new" web/pkg
