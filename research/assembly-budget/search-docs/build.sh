#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$(dirname "$0")"
: "${SEARCH_WORK:?Use a new absolute build directory}"
: "${TSC:?absolute path of TypeScript bin/tsc}"
: "${TS_TYPES:?absolute path to the @types directory containing node}"
: "${NODE:?absolute path of Node.js}"
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
unset RUSTFLAGS NODE_OPTIONS NODE_PATH
out="$SEARCH_WORK/run"
mkdir -p "$out/docs"
install -m 400 ../../../docs/*.md "$out/docs/"
"$NODE" "$TSC" --strict --target es2022 --module commonjs --types node --typeRoots "$TS_TYPES" \
    --skipLibCheck --removeComments --outDir "$out" src/worker.ts
CARGO_TARGET_DIR="$SEARCH_WORK/static" cargo build --release --locked --bin doc-search-worker
install -m 500 "$SEARCH_WORK/static/release/doc-search-worker" "$out/doc-search-worker"
export CARGO_TARGET_DIR="$SEARCH_WORK/host" RUSTFLAGS="-Cprefer-dynamic"
# Build the host's exact SDK first. Pin the approved plugin before execution.
SEARCH_SHA=unapproved cargo build --release --locked --features driver --bin doc-search-check
sdk="$CARGO_TARGET_DIR/release/deps/libplugin_abi.so"
install -m 500 "$sdk" "$out/libplugin_abi.so"
rustc --edition=2024 --crate-name search_docs --crate-type dylib -O -Cprefer-dynamic \
    -Cstrip=symbols --extern "plugin_abi=$out/libplugin_abi.so" src/plugin.rs -o "$out/search_docs.so"
export SEARCH_SHA
SEARCH_SHA=$(sha256sum "$out/search_docs.so" | cut -d' ' -f1)
cargo build --release --locked --features driver --bin doc-search-check
cmp "$out/libplugin_abi.so" "$sdk"
install -m 500 "$CARGO_TARGET_DIR/release/doc-search-check" "$out/check"
