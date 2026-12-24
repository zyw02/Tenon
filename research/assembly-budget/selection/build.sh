#!/usr/bin/env bash
# Reuse the actual release host, plugin and worker code used for the AIOS budget.
set -euo pipefail
cd "$(dirname "$0")"/..
: "${AB_NODE:?absolute path to Node 22.16.0}"
: "${AB_PACKAGES:?node_modules containing @deepseek-ai/cordis and cosmokit}"
: "${AB_TSC:?absolute path to TypeScript 6.0.3 bin/tsc}"
: "${AB_TYPE_ROOTS:?absolute path to the @types directory containing node}"
: "${AB_WORK:?scratch directory for this experiment}"
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
unset RUSTFLAGS NODE_OPTIONS NODE_PATH
umask 077
out="$AB_WORK/dist"
mkdir -p "$out"
for pkg in cordis cosmokit; do
    src="$AB_PACKAGES/@deepseek-ai/$pkg"
    dest="$out/node_modules/@deepseek-ai/$pkg"
    mkdir -p "$dest/lib"
    install -m 400 "$src/package.json" "$dest/package.json"
    install -m 400 "$src/lib/index.js" "$dest/lib/index.js"
done
install -m 400 selection/cordis.mjs "$out/cordis.mjs"
install -m 400 selection/baseline.mjs "$out/baseline.mjs"
# Use a new executable. Do not strip an installed Node binary in place.
strip --strip-all -o "$out/node" "$AB_NODE"
chmod 500 "$out/node"
test "$("$out/node" -v)" = v22.16.0
test "$("$AB_NODE" "$AB_TSC" --version)" = "Version 6.0.3"
"$AB_NODE" "$AB_TSC" --strict --module commonjs --target es2022 --removeComments \
    --skipLibCheck --types node --typeRoots "$AB_TYPE_ROOTS" --outDir "$out" src/child.ts
rustc --edition=2024 -O -Cstrip=symbols src/child.rs -o "$out/hash-child"
export CARGO_TARGET_DIR="$AB_WORK/compiled"
for route in bare worker; do
    mode=()
    if [[ "$route" = worker ]]; then mode=(--features worker); fi
    cargo build --locked --release --bin budget "${mode[@]}"
    install -m 500 "$CARGO_TARGET_DIR/release/budget" "$out/$route"
done

export CARGO_TARGET_DIR="$AB_WORK/shared" RUSTFLAGS="-Cprefer-dynamic"
DY_HASH=not-approved cargo build --locked --release --bin budget --features dynamic
sdk="$CARGO_TARGET_DIR/release/deps/libplugin_abi.so"
install -m 500 "$sdk" "$out/libplugin_abi.so"
install -m 500 "$(rustc --print target-libdir)"/libstd-*.so "$out/"
rustc --edition=2024 -O --crate-type=dylib -Cprefer-dynamic -Cstrip=symbols \
    --extern "plugin_abi=$out/libplugin_abi.so" src/plugin.rs -o "$out/hash.so"
DY_HASH=$(sha256sum "$out/hash.so" | cut -d' ' -f1)
export DY_HASH
cargo build --locked --release --bin budget --features dynamic
cmp "$sdk" "$out/libplugin_abi.so"
install -m 500 "$CARGO_TARGET_DIR/release/budget" "$out/dynamic"
echo "Ready in $out"
