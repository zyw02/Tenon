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
    echo "Set AIOS_VERUS to the Verus $version executable. See verification/README.md" >&2
    exit 1
fi
"$verus" --version | grep -F "Version: $version"
"$verus" --no-cheating --crate-type lib --triggers-mode silent verification/kernel_proof.rs
AIOS_Z3="${AIOS_Z3:-$(dirname "$verus")/z3}" python3 verification/concurrency/theory/check_bounds.py
if [ "${1:-}" = '--mutations' ]; then
    python3 verification/proof_mutations.py "$verus"
fi
