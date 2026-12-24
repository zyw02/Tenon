#!/usr/bin/env bash
set -euo pipefail
umask 077
cd "$(dirname "$0")"
: "${LAB:?absolute dedicated temporary directory}"
: "${OFFM:?absolute node_modules of @deepseek-ai/dsh 0.2.2-rc.5}"
: "${NODE:?absolute standalone Node 22.16.0 executable}"
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
export CARGO_TARGET_DIR="$LAB/target" RUSTFLAGS="-Cprefer-dynamic"
unset NODE_PATH NODE_OPTIONS LD_LIBRARY_PATH
out="$LAB/bin"
deps="$CARGO_TARGET_DIR/release/deps"
mkdir -p "$LAB/input" "$out"
install -m 400 ../../../docs/*.md "$LAB/input/"
if [[ ! -e "$out/node_modules" ]]; then ln -s "$OFFM" "$out/node_modules"; fi
test "$(realpath "$out/node_modules")" = "$(realpath "$OFFM")"
strip --strip-all -o "$out/node" "$NODE"
chmod 500 "$out/node"
test "$("$out/node" -v)" = v22.16.0
install -m 400 src/bridge.mjs "$out/"
READ_SHA=no SKILL_SHA=no GREP_SHA=no cargo build --offline --locked --release --features driver --bin official-host
install -m 500 "$deps/libplugin_abi.so" "$(rustc --print target-libdir)"/libstd-*.so "$out/"
json=("$deps"/libserde_json-*.rlib)
yaml=("$deps"/libserde_yaml-*.rlib)
test "${#json[@]}" = 1 && test "${#yaml[@]}" = 1
for tool in read grep skill; do
    flags=()
    if [[ $tool == skill ]]; then flags=(--extern "serde_yaml=$yaml"); fi
    rustc --edition=2024 -O --crate-name "bench_$tool" --cfg "do_$tool" --crate-type dylib \
        -Cprefer-dynamic -Cstrip=symbols -L "dependency=$deps" --extern "serde_json=$json" \
        --extern "plugin_abi=$out/libplugin_abi.so" "${flags[@]}" src/plugin.rs -o "$out/$tool.so"
done
export READ_SHA GREP_SHA SKILL_SHA
READ_SHA=$(sha256sum "$out/read.so" |cut -d' ' -f1)
GREP_SHA=$(sha256sum "$out/grep.so" |cut -d' ' -f1)
SKILL_SHA=$(sha256sum "$out/skill.so" |cut -d' ' -f1)
cargo build --offline --locked --release --features driver --bin official-host
cmp "$out/libplugin_abi.so" "$deps/libplugin_abi.so"
install -m 500 "$CARGO_TARGET_DIR/release/official-host" "$out/"
