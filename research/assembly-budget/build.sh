#!/usr/bin/env bash
# A separate Cargo workspace keeps all benchmark dependencies out of the kernel.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
repo=$(cd ../.. && pwd)
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=1
: "${AB_NODE:?absolute path of Node.js}"
: "${AB_TSC:?absolute path of TypeScript bin/tsc}"
: "${AB_TYPE_ROOTS:?path of @types containing node}"
work=${AB_WORK:-"$repo/target/assembly-budget"}
out="$work/budget"
mkdir -p "$out"
unset RUSTFLAGS
flags=(--locked --release)
if [[ ${CARGO_NET_OFFLINE:-} == true ]]; then flags+=(--offline); fi
"$AB_NODE" "$AB_TSC" --strict --module commonjs --target es2022 --skipLibCheck \
  --types node --typeRoots "$AB_TYPE_ROOTS" --outDir "$out" src/child.ts
rustc --edition=2024 -O -Cstrip=symbols src/child.rs -o "$out/hash-child"
rustc --edition=2024 --target=wasm32-unknown-unknown --crate-type=cdylib -O -Cstrip=symbols \
  src/guest.rs -o "$out/hash.wasm"

export CARGO_TARGET_DIR="$work/ab-native"
for route in bare worker interpreter; do
    mode=()
    if [[ "$route" != bare ]]; then mode=(--features "$route"); fi
    cargo build "${flags[@]}" --bin budget "${mode[@]}"
    install -m 500 "$CARGO_TARGET_DIR/release/budget" "$out/$route"
done
export CARGO_TARGET_DIR="$work/budget-target"
cargo build "${flags[@]}" --features pack --bin pack
(cd "$out"; "$CARGO_TARGET_DIR/release/pack")
AOT_HASH=$(sha256sum "$out/hash.cwasm" | cut -d' ' -f1)
export AOT_HASH
cargo build "${flags[@]}" --features aot --bin budget
install -m 500 "$CARGO_TARGET_DIR/release/budget" "$out/aot"

# Obtain the exact SDK generated for this host build. A separate Cargo build
# of the same SDK sources can have a different Rust symbol disambiguator.
export CARGO_TARGET_DIR="$work/ab-dynamic" RUSTFLAGS="-Cprefer-dynamic"
DY_HASH=not-approved cargo build "${flags[@]}" --features dynamic --bin budget
sdk="$CARGO_TARGET_DIR/release/deps/libplugin_abi.so"
install -m 500 "$sdk" "$out/libplugin_abi.so"
rustc --edition=2024 -O --crate-type=dylib -Cprefer-dynamic -Cstrip=symbols \
  --extern "plugin_abi=$out/libplugin_abi.so" src/plugin.rs -o "$out/hash.so"
DY_HASH=$(sha256sum "$out/hash.so" | cut -d' ' -f1)
export DY_HASH
cargo build "${flags[@]}" --features dynamic --bin budget
cmp "$sdk" "$out/libplugin_abi.so"
install -m 500 "$CARGO_TARGET_DIR/release/budget" "$out/dynamic"
readelf -d "$out/dynamic" | grep -F 'Shared library: [libplugin_abi.so]'
readelf -W -S "$out/hash.so" | grep -F '.rustc'
echo "$out"
