#!/usr/bin/env bash
# Linux GNU only, offline. The fixture process only sees local loopback.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
root="$(cd ../../.. && pwd)"
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_NET_OFFLINE=true CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
mkdir -p "$root/target"
work=$(mktemp -d "$root/target/mixed-check.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
export CARGO_TARGET_DIR="$work/build" TMPDIR="$work/tmp"
mkdir "$TMPDIR"
agent="$root/target/native-unload-check/verified/aios-agent"
expected=$(python3 -B -c 'import json; print(json.load(open("../results/builds.json"))["agent"]["sha256"])')
if [[ ! -x "$agent" || "$(sha256sum "$agent" | cut -d' ' -f1)" != "$expected" ]]; then
    cargo build --offline --locked --release --manifest-path "$root/agent/Cargo.toml" \
        --features provider-http,native-plugins --bin aios-agent
    agent="$CARGO_TARGET_DIR/release/aios-agent"
fi
install -m 0500 "$agent" "$work/agent"
cargo build --quiet --offline --locked --release
install -m 0500 "$CARGO_TARGET_DIR/release/libmixed.so" "$work/v1.so"
cargo build --quiet --offline --locked --release --features v2
install -m 0500 "$CARGO_TARGET_DIR/release/libmixed.so" "$work/v2.so"
bwrap --unshare-net --unshare-pid --unshare-uts --unshare-ipc --die-with-parent --new-session \
    --clearenv --ro-bind /usr /usr --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
    --symlink usr/bin /bin --symlink usr/sbin /sbin --ro-bind /etc /etc --proc /proc \
    --dev /dev --tmpfs /tmp --tmpfs /dev/shm --tmpfs /run --ro-bind "$work" /lab \
    --ro-bind "$root/agent/tests" /repo/agent/tests \
    --ro-bind "$PWD" /repo/research/hotplug-decision/mixed-plugin \
    --chdir /repo/research/hotplug-decision/mixed-plugin --setenv HOME /tmp \
    --setenv PATH /usr/bin:/bin --setenv LANG C.UTF-8 \
    timeout 75s python3 -B check.py --agent /lab/agent --builds /lab
