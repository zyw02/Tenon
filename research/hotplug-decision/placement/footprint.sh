#!/usr/bin/env bash
# Compare identical plugin binaries using the Release and size-optimized Agent.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_PROFILE_RELEASE_DEBUG=false
export CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_PROFILE_RELEASE_STRIP=symbols
export PL_ROOT="$(cd ../../.. && pwd)"
export PL_WORK="$PL_ROOT/target/hotplug-placement"
export CARGO_TARGET_DIR="$PL_WORK/build" HP_BINDIR="$PL_WORK/bin" TMPDIR="$PL_WORK/tmp"
case "${1:-verify}" in
    verify) python3 -B footprint.py results/footprint-ab.json; exit ;;
    all) ;;
    *) echo "usage: bash footprint.sh [all|verify]" >&2; exit 2 ;;
esac
mkdir -p "$HP_BINDIR" "$TMPDIR"
bash build.sh
python3 -B group_build.py
cargo build --offline --locked --manifest-path "$PL_ROOT/Cargo.toml" --release --lib --example native_profiles
rustc -O --edition=2024 -Cstrip=symbols footprint.rs \
    --extern aios_kernel="$CARGO_TARGET_DIR/release/libaios_kernel.rlib" \
    -L dependency="$CARGO_TARGET_DIR/release/deps" -o "$PL_WORK/footprint"
CARGO_TARGET_DIR="$PL_WORK/size-build" CARGO_PROFILE_RELEASE_OPT_LEVEL=z \
    CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
    cargo build --release --locked --offline --manifest-path "$PL_ROOT/agent/Cargo.toml" \
    --bin aios-agent --features provider-http,native-plugins
python3 -B footprint.py
echo "New measurements in $PL_WORK/footprint-ab.json"
