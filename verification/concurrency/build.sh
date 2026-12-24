#!/usr/bin/env bash
# Same harness and dependencies, no edits to either input source tree.
set -euo pipefail
if (( $# != 2 )); then
    echo "usage: bash $0 PRE_CHANGE_SOURCE FRESH_OUTPUT_DIR" >&2
    exit 2
fi
root=$(realpath "$(dirname "$0")/../..")
old=$(realpath "$1")
mkdir "$2"
out=$(realpath "$2")
mkdir -p "$out"/{old,new,pre,off,on}
if [[ -z "${CARGO_TARGET_DIR:-}" ]]; then export CARGO_TARGET_DIR="$out/build"; fi
CARGO_TARGET_DIR=$(realpath -m "$CARGO_TARGET_DIR")
export CARGO_TARGET_DIR
export CARGO_INCREMENTAL=0
src=(Cargo.toml Cargo.lock src examples agent/Cargo.toml agent/Cargo.lock agent/src agent/examples
     native/Cargo.toml native/Cargo.lock native/src native/sdk/Cargo.toml native/sdk/src)
for input in old new; do
    dir="$out/$input"
    source="$root"
    if [[ "$input" == old ]]; then source="$old"; fi
    tar -C "$source" -cf - "${src[@]}" | tar -C "$dir" -xf -
    (cd "$dir"; find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$out/$input.sha256"
    # Historical snapshots kept the standalone Agent binary next to the library.
    if [[ ! -f "$dir/agent/examples/cli/agent.rs" && -f "$dir/agent/src/main.rs" ]]; then
        mkdir -p "$dir/agent/examples/cli"
        cp "$dir/agent/src/main.rs" "$dir/agent/examples/cli/agent.rs"
    fi
    mkdir -p "$dir/verification/concurrency"
    cp -r "$root/verification/concurrency/"{Cargo.lock,Cargo.toml,src} "$dir/verification/concurrency/"
done
# The old packages have no scheduling Cargo feature. The benchmark source is identical.
sed -i 's/^scheduled = .*/scheduled = []/' "$out/old/verification/concurrency/Cargo.toml"
diff -r "$out/old/verification/concurrency/src" "$out/new/verification/concurrency/src"
(cd "$out/new/verification/concurrency"; sha256sum Cargo.* src/*.rs) > "$out/probe.sha256"
build() (
    cd "$out/$1"
    dest="$out/$2"
    features=()
    probe=()
    # Cargo considers the root package relative to the workspace. With one
    # shared target directory two historical copies can otherwise look fresh.
    touch src/lib.rs agent/src/lib.rs agent/examples/cli/agent.rs examples/native_profiles.rs verification/concurrency/src/main.rs
    if [[ -f agent/src/main.rs ]]; then touch agent/src/main.rs; fi
    if [[ "$2" == on ]]; then features=(--features scheduling); probe=(--features scheduled); fi
    cargo build --release --locked --example native_profiles "${features[@]}"
    cp "$CARGO_TARGET_DIR/release/examples/native_profiles" "$dest"
    cargo build --release --locked --manifest-path agent/Cargo.toml --bin aios-agent \
        --features provider-http "${features[@]}"
    cp "$CARGO_TARGET_DIR/release/aios-agent" "$dest"
    cargo build --release --locked --manifest-path verification/concurrency/Cargo.toml "${probe[@]}"
    cp "$CARGO_TARGET_DIR/release/aios-scheduling-probe" "$dest/probe"
)
build old pre
build new off
build new on
(cd "$out"; sha256sum {pre,off,on}/* > binaries.sha256)

