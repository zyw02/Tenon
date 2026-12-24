#!/usr/bin/env bash
set -euo pipefail
umask 077
cd engines
out="$HP_WORK/engines"
mkdir -p "$out"
target="$CARGO_TARGET_DIR/release"
cargo build --locked --offline --release -p hp-payload --lib --target wasm32-unknown-unknown
install -m 400 "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/hp_payload.wasm" "$out/guest.wasm"
cargo build --locked --offline --release -p hp-payload
install -m 500 "$target/libhp_payload.so" "$out/guest.so"
install -m 500 "$target/hp-worker" "$out/hp-worker"
CARGO_BUILD_JOBS=1 cargo build --locked --offline --release --features package --bin pack
(cd "$out" && "$target/pack")
ls -hl "$out"
out="$HP_WORK/engines"
target="$CARGO_TARGET_DIR/release"
(cd "$out" && sha256sum guest.so guest.wasm hp-worker *.cwasm > pinned.txt)
export HP_DIGESTS="$out/pinned.txt"
for backend in linked direct native worker interpreter jit aot component; do
    flags=()
    if [[ $backend != linked ]]; then flags=(--features "$backend"); fi
    CARGO_BUILD_JOBS=1 cargo build --offline --locked --release --bin aios-hotplug-engines "${flags[@]}"
    install -m 500 "$target/aios-hotplug-engines" "$out/$backend"
done
ls -l "$out"
