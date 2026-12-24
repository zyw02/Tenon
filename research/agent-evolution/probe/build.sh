#!/usr/bin/env bash
# Run in the probe directory. Only the checked-in fixtures are compiled.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
export RUSTUP_TOOLCHAIN=${RUSTUP_TOOLCHAIN:-1.98.1}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$PWD/../../../target/evolution-evidence/target"}
out=${EVO_BIN:-"$CARGO_TARGET_DIR/probe-bin"}
rustc -Vv
# Let Cargo create and mark its cache before writing our fixtures under it.
cargo build --locked --release
mkdir -p "$out"
install -m 700 "$CARGO_TARGET_DIR/release/aios-evolution-probe" "$out/linked"
rustc --edition=2024 --crate-name plugin_native_abi --crate-type=rlib -O \
    ../../../native/sdk/src/lib.rs -o "$out/libsdk.rlib"
for v in v1 v2; do
    opts=(--edition=2024 -O -Cstrip=symbols)
    if [[ $v == v2 ]]; then opts+=(--cfg revised); fi
    rustc "${opts[@]}" --crate-type cdylib --extern "plugin_native_abi=$out/libsdk.rlib" \
        artifacts/native.rs -o "$out/$v.so"
    rustc "${opts[@]}" artifacts/worker.rs -o "$out/$v-worker"
    rustc "${opts[@]}" --crate-type cdylib --target wasm32-unknown-unknown \
        -Clink-arg=-zstack-size=65536 artifacts/guest.rs -o "$out/$v.wasm"
done
for case in spin oversized capability bad_output; do
    rustc --edition=2024 -O -Cstrip=symbols --crate-type cdylib --target wasm32-unknown-unknown \
        -Clink-arg=-zstack-size=65536 --cfg "$case" artifacts/guest.rs -o "$out/$case.wasm"
done
rustc --edition=2024 -O -Cstrip=symbols --crate-type cdylib --target wasm32-unknown-unknown \
    -Clink-arg=-zstack-size=65536 artifacts/state.rs -o "$out/state.wasm"
PROBE_V1_SHA=$(sha256sum "$out/v1.so" | cut -d' ' -f1)
PROBE_V2_SHA=$(sha256sum "$out/v2.so" | cut -d' ' -f1)
export PROBE_V1_SHA PROBE_V2_SHA
for name in wasm native worker; do
    cargo build --locked --release --features "$name"
    install -m 700 "$CARGO_TARGET_DIR/release/aios-evolution-probe" "$out/$name"
done
ls -l "$out"
