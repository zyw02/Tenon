#!/usr/bin/env bash
# Isolate async service traffic from Agent execution and blocking workers.
set -euo pipefail
if (( $# != 3 )); then
    echo "usage: bash $0 BUILDS SCRATCH_DIR RESULT_DIR" >&2
    exit 2
fi
B=$(realpath "$1")
mkdir "$2" "$3"
work=$(realpath "$2")
out=$(realpath "$3")
here=$(realpath "$(dirname "$0")")
export CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$work/build"
for variant in old new; do
    dir="$work/$variant/verification/concurrency/async-service"
    mkdir -p "$dir"
    (cd "$B/$variant" && sha256sum -c --quiet "../$variant.sha256")
    cp -r "$B/$variant"/{Cargo.toml,Cargo.lock,src} "$work/$variant/"
    cp -r "$here"/{Cargo.toml,Cargo.lock,src} "$dir/"
    features=()
    if [[ $variant == old ]]; then
        sed -i 's/^scheduled = .*/scheduled = []/' "$dir/Cargo.toml"
    else
        features=(--features scheduled)
    fi
    touch "$dir/src/main.rs" "$work/$variant/src/lib.rs"
    cargo clippy --manifest-path "$dir/Cargo.toml" --locked --all-targets "${features[@]}" -- -D warnings
    cargo build --release --manifest-path "$dir/Cargo.toml" --locked "${features[@]}"
    cp "$CARGO_TARGET_DIR/release/aios-async-service-check" "$work/$variant/probe"
done
(cd "$work"; sha256sum old/probe new/probe) > "$out/binaries.sha256"
(cd "$here"; sha256sum Cargo.* src/main.rs compare.*) > "$out/source.sha256"
python3 -B "$here/compare.py" "$work" "$out"
