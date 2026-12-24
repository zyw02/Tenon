#!/bin/sh
# Run from the repository root. Optional PRE must be a pre-change snapshot.
# Build both copies with the same compiler, crate flags and workload.
set -eu
if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    echo "usage: sh verification/concurrency/routing_cost.sh OUTPUT [PRE]" >&2
    exit 2
fi
out=$1
mkdir -p "$out"
tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT
build_service_probe() {
    rustc --edition=2024 -C opt-level=3 --crate-name aios_kernel --crate-type rlib \
        --cfg 'feature="transport"' --cfg 'feature="scheduling"' "$1/src/lib.rs" \
        -o "$tmp/lib$2.rlib"
    rustc --edition=2024 -C opt-level=3 --extern aios_kernel="$tmp/lib$2.rlib" \
        verification/concurrency/service_cost.rs -o "$tmp/$2"
}
build_service_probe . current
rustc --edition=2024 -C opt-level=3 --extern aios_kernel="$tmp/libcurrent.rlib" \
    verification/concurrency/routing_cost.rs -o "$tmp/index"
if [ "$#" = 2 ]; then
    build_service_probe "$2" previous
    python3 -B verification/concurrency/paired_service_cost.py "$tmp/previous" "$tmp/current" > "$out/public.csv"
fi
"$tmp/index" > "$out/index.csv"
