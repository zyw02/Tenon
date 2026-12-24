#!/usr/bin/env bash
# Reuse the unchanged AIOS mixed-plugin integration test with a typed adapter.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
root="$(cd ../../.. && pwd)"
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_NET_OFFLINE=true CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
mkdir -p "$root/target"
work=$(mktemp -d "$root/target/typed-check.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
export CARGO_TARGET_DIR="$work/build" TMPDIR="$work/tmp"
mkdir "$TMPDIR"
cargo build --quiet --locked --offline --release
install -m 0500 "$CARGO_TARGET_DIR/release/libmixed.so" "$work/v1.so"
cargo build --quiet --locked --offline --release --features v2
install -m 0500 "$CARGO_TARGET_DIR/release/libmixed.so" "$work/v2.so"

# Inject exactly one plugin signature mistake in an isolated copy.
cp fixture.rs "$work/"
sed 's/guard(\&self, _text: \&str)/guard(\&self, _text: \&[u8])/' plugin.rs > "$work/plugin.rs"
deps="$CARGO_TARGET_DIR/release/deps"
serde=("$deps"/libserde-*.rlib)
sdk=("$deps"/libtext_tool_sdk-*.rlib)
if rustc --edition 2024 --crate-type cdylib --emit=metadata -L "dependency=$deps" \
    --extern serde="${serde[0]}" --extern text_tool_sdk="${sdk[0]}" \
    "$work/plugin.rs" --out-dir "$work" 2>"$work/negative.log"; then
    echo 'Expected the incorrect guard signature to fail' >&2
    exit 1
fi
grep -F 'error[E0053]' "$work/negative.log" >&2 || { cat "$work/negative.log" >&2; exit 1; }

agent="$root/target/native-unload-check/verified/aios-agent"
expected=$(python3 -B -c 'import json; print(json.load(open("../results/builds.json"))["agent"]["sha256"])')
if [[ ! -x "$agent" || "$(sha256sum "$agent" | cut -d' ' -f1)" != "$expected" ]]; then
    cargo build --offline --locked --release --manifest-path "$root/agent/Cargo.toml" \
        --features provider-http,native-plugins --bin aios-agent
    agent="$CARGO_TARGET_DIR/release/aios-agent"
fi
install -m 0500 "$agent" "$work/agent"
bwrap --unshare-net --unshare-pid --unshare-uts --unshare-ipc --die-with-parent --new-session \
    --clearenv --ro-bind /usr /usr --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
    --symlink usr/bin /bin --symlink usr/sbin /sbin --ro-bind /etc /etc --proc /proc \
    --dev /dev --tmpfs /tmp --tmpfs /dev/shm --tmpfs /run --ro-bind "$work" /lab \
    --ro-bind "$root/agent/tests" /repo/agent/tests \
    --ro-bind "$root/research/hotplug-decision/mixed-plugin" /repo/research/hotplug-decision/mixed-plugin \
    --chdir /repo/research/hotplug-decision/mixed-plugin --setenv HOME /tmp \
    --setenv PATH /usr/bin:/bin --setenv LANG C.UTF-8 \
    timeout 75s python3 -B check.py --agent /lab/agent --builds /lab
