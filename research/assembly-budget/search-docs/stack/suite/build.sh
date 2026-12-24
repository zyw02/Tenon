#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$(dirname "$0")"/../..
: "${SEARCH_WORK:?Use the search-docs build directory}"
: "${NODE:?absolute path of Node.js}"
: "${TSC:?absolute path of TypeScript bin/tsc}"
: "${TS_TYPES:?absolute path to the @types directory containing node}"
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
unset NODE_OPTIONS NODE_PATH LD_LIBRARY_PATH
export CARGO_TARGET_DIR="$SEARCH_WORK/host" RUSTFLAGS="-Cprefer-dynamic"
base="$SEARCH_WORK/packages"
out="$SEARCH_WORK/suite"
native="$out/dylib"
mkdir "$out"
mkdir "$native" "$out/cordis" "$out/ts-worker" "$out/mixed"
sdk="$base/dylib/libplugin_abi.so"
install -m 500 "$base/dylib/search_docs.so" "$native/"
json_lib=("$CARGO_TARGET_DIR"/release/deps/libserde_json-*.rlib)
test "${#json_lib[@]}" = 1
for plugin in match_skills tool_stats; do
    extra=()
    if [[ $plugin = tool_stats ]]; then
        extra=(--extern "serde_json=$json_lib" -L "dependency=$CARGO_TARGET_DIR/release/deps")
    fi
    rustc --edition=2024 --crate-name "$plugin" --crate-type dylib -O -Cprefer-dynamic \
        -Cstrip=symbols --extern "plugin_abi=$sdk" "${extra[@]}" \
        "stack/suite/$plugin.rs" -o "$native/$plugin.so"
done
export SEARCH_SHA MATCH_SHA STATS_SHA
SEARCH_SHA=$(sha256sum "$native/search_docs.so" | cut -d' ' -f1)
MATCH_SHA=$(sha256sum "$native/match_skills.so" | cut -d' ' -f1)
STATS_SHA=$(sha256sum "$native/tool_stats.so" | cut -d' ' -f1)
cargo build --release --locked --features driver --bin tool-suite
cmp "$sdk" "$CARGO_TARGET_DIR/release/deps/libplugin_abi.so"
for dir in "$native" "$out/ts-worker" "$out/mixed"; do
    install -m 500 "$sdk" "$base"/dylib/libstd-*.so "$dir/"
    install -m 500 "$CARGO_TARGET_DIR/release/tool-suite" "$dir/doc-stack"
done
"$NODE" "$TSC" --strict --target es2022 --module nodenext --types node --typeRoots "$TS_TYPES" \
    --skipLibCheck --removeComments --outDir "$SEARCH_WORK/compiled-ts" stack/suite/*.mts
for dir in "$out/cordis" "$out/ts-worker"; do
    install -m 500 "$base/cordis/node" "$dir/"
    install -m 400 "$base/cordis/search.mjs" "$SEARCH_WORK"/compiled-ts/*.mjs \
        stack/suite/plugins.mjs "$dir/"
done
cp -R "$base/cordis/node_modules" "$out/cordis/"
install -m 400 stack/suite/app.mjs "$out/cordis/"
install -m 400 stack/suite/worker.mjs "$out/ts-worker/"
install -m 500 "$native/search_docs.so" "$native/tool_stats.so" "$base/cordis/node" "$out/mixed/"
install -m 400 "$out/ts-worker/match_skills.mjs" stack/suite/worker.mjs "$out/mixed/"
install -m 400 stack/suite/skill_only.mjs "$out/mixed/plugins.mjs"
