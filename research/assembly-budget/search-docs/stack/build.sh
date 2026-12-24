#!/usr/bin/env bash
# Run ../build.sh first to create the trusted fixtures and SDK.
set -euo pipefail
umask 077
cd "$(dirname "$0")"/..
: "${SEARCH_WORK:?Use a dedicated absolute build directory}"
: "${TSC:?absolute path of TypeScript bin/tsc}"
: "${TS_TYPES:?absolute path to the @types directory containing node}"
: "${NODE:?absolute path of Node.js}"
: "${SRC_MODULES:?absolute path of node_modules containing Cordis and cosmokit}"
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
unset NODE_OPTIONS NODE_PATH LD_LIBRARY_PATH
export CARGO_TARGET_DIR="$SEARCH_WORK/host" RUSTFLAGS="-Cprefer-dynamic"
run="$SEARCH_WORK/run"
test -s "$run/search_docs.so"
export SEARCH_SHA
SEARCH_SHA=$(sha256sum "$run/search_docs.so" | cut -d' ' -f1)
cargo build --locked --release --features driver --bin doc-stack
cmp "$run/libplugin_abi.so" "$CARGO_TARGET_DIR/release/deps/libplugin_abi.so"
packages="$SEARCH_WORK/packages"
mkdir "$packages"
for mode in dylib rust-worker ts-worker; do
    mkdir "$packages/$mode"
    install -m 500 "$CARGO_TARGET_DIR/release/doc-stack" "$run/libplugin_abi.so" \
        "$(rustc --print target-libdir)"/libstd-*.so "$packages/$mode/"
done
install -m 500 "$run/search_docs.so" "$packages/dylib/"
install -m 500 "$run/doc-search-worker" "$packages/rust-worker/"
install -m 400 "$run/worker.js" "$packages/ts-worker/"
strip --strip-all -o "$packages/ts-worker/node" "$NODE"
chmod 500 "$packages/ts-worker/node"
test "$("$packages/ts-worker/node" -v)" = v22.16.0
test "$("$NODE" "$TSC" --version)" = "Version 6.0.3"

ts="$packages/cordis"
mkdir "$ts"
install -m 500 "$packages/ts-worker/node" "$ts/"
for name in cordis cosmokit; do
    src="$SRC_MODULES/@deepseek-ai/$name"
    dest="$ts/node_modules/@deepseek-ai/$name"
    mkdir -p "$dest/lib"
    install -m 400 "$src/package.json" "$dest/package.json"
    install -m 400 "$src/lib/index.js" "$dest/lib/index.js"
done
# Both JavaScript variants use the exact same TypeScript search function.
# Only the outer invocation differs. Cordis calls it through its service registry.
{
    sed '/^type Frame/,$d' src/worker.ts
    printf '\nexport { search }\n'
} > "$SEARCH_WORK/search.mts"
"$NODE" "$TSC" --strict --target es2022 --module nodenext --types node --typeRoots "$TS_TYPES" \
    --skipLibCheck --removeComments --outDir "$ts" "$SEARCH_WORK/search.mts"
install -m 400 stack/app.mjs "$ts/"
