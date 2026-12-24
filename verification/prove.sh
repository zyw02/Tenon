#!/usr/bin/env sh
# The official Verus release below targets the same Rust compiler as this crate.
set -eu
cd "$(dirname "$0")/.."
case "${1:-}" in
    ''|--mutations) ;;
    *) echo 'usage: sh verification/prove.sh [--mutations]' >&2; exit 2 ;;
esac
version=0.2026.10.04.426d8b0
export RUSTUP_TOOLCHAIN=1.98.1
verus=${AIOS_VERUS:-"$PWD/target/proof-verus/verus-x86-linux/verus"}
if [ ! -x "$verus" ]; then
    if [ -n "${AIOS_VERUS:-}" ]; then
        echo "AIOS_VERUS is not executable" >&2
        exit 1
    fi
    scratch=$(mktemp -d)
    trap 'rm -r "$scratch"' EXIT
    file="verus-$version-x86-linux.zip"
    curl --fail --silent --show-error --location --retry 3 \
        "https://github.com/verus-lang/verus/releases/download/release/$version/$file" \
        --output "$scratch/verus.zip"
    printf '%s  %s\n' 624018662868563a7bec0dd07be5e4dd0c3d61124b4b55105765884bf2d4d1a0 \
        "$scratch/verus.zip" | sha256sum --check
    # Omit the compiler's intermediate artifacts and the bundled Cargo build tree.
    for entry in verus rust_verify z3 libverus_builtin.rlib libverus_builtin_macros.so \
        libverus_state_machines_macros.so libvstd.rlib vstd.vir version.json; do
        unzip -q "$scratch/verus.zip" "verus-x86-linux/$entry" -d "$scratch"
    done
    verus="$scratch/verus-x86-linux/verus"
fi
"$verus" --version | grep -F "Version: $version"
"$verus" --no-cheating --crate-type lib --triggers-mode silent verification/kernel_proof.rs
AIOS_Z3="${AIOS_Z3:-$(dirname "$verus")/z3}" python3 verification/concurrency/theory/check_bounds.py
if [ "${1:-}" = '--mutations' ]; then
    python3 verification/proof_mutations.py "$verus"
fi
