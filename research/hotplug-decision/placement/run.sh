#!/usr/bin/env bash
# Recreate placement evidence in a dedicated target directory.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_PROFILE_RELEASE_DEBUG=false
export CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_PROFILE_RELEASE_STRIP=symbols
export PL_ROOT="$(cd ../../.. && pwd)"
export PL_WORK="$PL_ROOT/target/hotplug-placement"
export CARGO_TARGET_DIR="$PL_WORK/build" HP_BINDIR="$PL_WORK/bin" TMPDIR="$PL_WORK/tmp"
unset PL_ROUNDS
case "${1:-verify}" in
    verify) python3 -B verify.py results; exit ;;
    all) ;;
    *) echo "usage: bash run.sh [all|verify]" >&2; exit 2 ;;
esac
mkdir -p "$HP_BINDIR" "$TMPDIR"
bash build.sh
python3 -B paired.py
python3 -B faults.py
python3 -B group_build.py
python3 -B groups.py
python3 -B verify.py "$PL_WORK"
echo "Output in $PL_WORK"
