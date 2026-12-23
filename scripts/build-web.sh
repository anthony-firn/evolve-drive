#!/bin/sh
# Builds the WebAssembly core into web/pkg (built in a fresh directory first; the previous web/pkg is moved
# aside under target/, never deleted). Needs the wasm32-unknown-unknown target and wasm-bindgen
# (version pinned in crates/wasm/Cargo.toml). wasm-opt is used if installed.
# FEATURES="" builds without xlsx import and export (about 0.25 MB gzip smaller).
# Also builds the scripting engine (crates/script) to web/script-pkg: a separate wasm that the page loads only
# when Scripts is opened or run, inside a Web Worker (web/script-worker.js).
# Checks vendor/ first (scripts/check_vendor.py). Builds with --locked, rewrites local paths (--remap-path-prefix) and fails if any remain (scripts/check-build-paths.sh).
set -eu
cd "$(dirname "$0")/.."
python3 -I scripts/check_vendor.py # vendor/ against THIRD_PARTY.json (offline; publish-site.sh also asks crates.io)
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
limit=""
if command -v systemd-run >/dev/null 2>&1; then limit="systemd-run --user --scope -q -p MemoryMax=3G nice -n 15"; fi
stamp="$(date +%Y%m%d-%H%M%S)-$$"

# Panic locations in the wasm name source files: without remapping they carry this machine's home folder, cargo
# registry and toolchain paths into the public file. Later prefixes win, so the most specific come last. Flags are
# passed in CARGO_ENCODED_RUSTFLAGS (separated by 0x1f), so a path with spaces stays one flag.
us="$(printf '\037')"
remap=""
add_remap() {
  if [ -n "$1" ]; then remap="$remap${remap:+$us}--remap-path-prefix=$1=$2"; fi
}
add_remap "${HOME:-}" /build/user
add_remap "${CARGO_HOME:-${HOME:+$HOME/.cargo}}" /build/cargo
add_remap "${RUSTUP_HOME:-${HOME:+$HOME/.rustup}}" /build/rustup
add_remap "$(rustc --print sysroot)" /build/rust
add_remap "$(pwd)" /build/evolve-drive

# build_pkg <cargo package> <wasm file stem> <web directory> [cargo features] [extra rustflags, 0x1f separated]:
# build, bind, optimize, check for local paths, swap in.
build_pkg() {
  pkg="$1"; stem="$2"; out="$3"; feats="${4-}"; flags="$remap${5:+$us$5}"
  if [ -n "$feats" ]; then set -- --features "$feats"; else set --; fi
  CARGO_ENCODED_RUSTFLAGS="$flags" $limit cargo build --locked -p "$pkg" --profile wasm --target wasm32-unknown-unknown "$@"
  new="target/$out-new-$stamp"
  wasm-bindgen --target web --out-dir "$new" --out-name "$stem" "target/wasm32-unknown-unknown/wasm/$stem.wasm"
  ls -l "target/wasm32-unknown-unknown/wasm/$stem.wasm" "$new/${stem}_bg.wasm"
  if command -v wasm-opt >/dev/null 2>&1; then
    wasm-opt -Oz --enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int --enable-mutable-globals \
      "$new/${stem}_bg.wasm" -o "$new/${stem}_bg.opt.wasm" \
      && mv "$new/${stem}_bg.opt.wasm" "$new/${stem}_bg.wasm"
    ls -l "$new/${stem}_bg.wasm"
  fi
  find "$new" -type f -exec scripts/check-build-paths.sh {} +
  if [ -e "web/$out" ]; then mv "web/$out" "target/$out-old-$stamp"; fi
  mv "$new" "web/$out"
}
build_pkg evolve-drive-wasm evolve_drive_wasm pkg "${FEATURES-xlsx}"
build_pkg evolve-drive-script evolve_drive_script script-pkg "" "--cfg${us}getrandom_backend=\"wasm_js\""
