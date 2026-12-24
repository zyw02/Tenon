#!/usr/bin/env bash
# GNU/Linux. Only run the locally compiled stateless fixtures, using the offline Cargo cache.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_PROFILE_RELEASE_DEBUG=false
export CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_PROFILE_RELEASE_STRIP=symbols
export PL_ROOT="$(cd ../../.. && pwd)"
export PL_WORK="$PL_ROOT/target/hotplug-placement/scale"
export CARGO_TARGET_DIR="$PL_WORK/build" HP_BINDIR="$PL_WORK/bin" TMPDIR="$PL_WORK/tmp"
case "${1:-verify}" in
    verify)
        python3 -B scale/measure.py verify
        python3 -B scale/admission.py verify
        python3 -B scale/rotate.py verify
        exit
        ;;
    rotate)
        mkdir -p "$HP_BINDIR" "$TMPDIR"
        bash build.sh
        (cd scale && python3 -B -c 'import build; build.main(all_versions=True)')
        cp scale/switch.rs "$PL_WORK/group/main.rs"
        PL_PINS="$PL_WORK/fixture/allowed.json" cargo build --locked --offline --release \
            --manifest-path "$PL_WORK/group/Cargo.toml"
        install -m 0500 "$CARGO_TARGET_DIR/release/hp-group" "$PL_WORK/fixture/switch"
        python3 -B scale/rotate.py
        echo "Rotation measurements written to $PL_WORK/rotate.json"
        exit
        ;;
    all) ;;
    *) echo "usage: bash scale/run.sh [all|rotate|verify]" >&2; exit 2 ;;
esac
mkdir -p "$HP_BINDIR" "$TMPDIR"
bash build.sh
CARGO_TARGET_DIR="$PL_WORK/size-build" CARGO_PROFILE_RELEASE_OPT_LEVEL=z \
    CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
    cargo build --release --locked --offline --manifest-path "$PL_ROOT/agent/Cargo.toml" \
    --bin aios-agent --features provider-http,native-plugins
python3 -B scale/build.py
python3 -B scale/measure.py
python3 -B scale/admission.py
echo "Measurements written to $PL_WORK/scale.json and $PL_WORK/admission.json"
