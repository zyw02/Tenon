#!/usr/bin/env bash
set -euo pipefail
: "${PL_ROOT:?}" "${PL_WORK:?}" "${HP_BINDIR:?}" "${CARGO_TARGET_DIR:?}"
agent="$PL_ROOT/target/native-unload-check/verified/aios-agent"
expected=$(python3 -B -c 'import json; print(json.load(open("../results/builds.json"))["agent"]["sha256"])')
if [[ ! -x "$agent" || "$(sha256sum "$agent" | cut -d' ' -f1)" != "$expected" ]]; then
    cargo build --offline --locked --release --manifest-path "$PL_ROOT/agent/Cargo.toml" --bin aios-agent --features provider-http,native-plugins
    agent="$CARGO_TARGET_DIR/release/aios-agent"
fi
install -m 0500 "$agent" "$HP_BINDIR/agent"
for v in v1 v2; do
    AIOS_TOOL_VERSION="$v" cargo build --offline --locked --release
    install -m 0500 "$CARGO_TARGET_DIR/release/libhp_counter.so" "$HP_BINDIR/$v.so"
    install -m 0500 "$CARGO_TARGET_DIR/release/hp-counter-worker" "$HP_BINDIR/$v-worker"
done
(cd "$HP_BINDIR" && sha256sum agent v1* v2*)
