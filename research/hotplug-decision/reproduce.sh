#!/usr/bin/env bash
# Reproduce in a dedicated repository target directory. Keep reviewed results intact.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
export HP_ROOT="$PWD"
export HP_REPO="$(cd ../.. && pwd)"
export HP_WORK="$HP_REPO/target/hotplug-evidence"
export CARGO_TARGET_DIR="$HP_WORK/build" HP_BINDIR="$HP_WORK/bin" TMPDIR="$HP_WORK/tmp"
export CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_STRIP=symbols
export PYTHONDONTWRITEBYTECODE=1 CARGO_PROFILE_RELEASE_DEBUG=false CARGO_PROFILE_TEST_DEBUG=0
export RUSTUP_TOOLCHAIN=1.98.1

case "${1:-verify}" in
    verify)
        python3 -B evidence.py
        (cd "$HP_REPO" && sha256sum --quiet -c "$HP_ROOT/results/sources.sha256")
        exit 0 ;;
    all|smoke) ;;
    *) echo "usage: bash reproduce.sh [verify|smoke|all]" >&2; exit 2 ;;
esac
: "${AIOS_DSH_ROOT:?installed DSH home containing node_modules}"
: "${AIOS_OPENCLAW_CORE:?absolute path to OpenClaw dist/plugin-sdk/agent-core.js}"
: "${AIOS_NODE:?absolute path to the Node 24 executable}"
export DSH_CORDIS_ENTRY="$AIOS_DSH_ROOT/node_modules/@deepseek-ai/cordis/lib/index.js"
test -d "$AIOS_DSH_ROOT" && test -f "$AIOS_OPENCLAW_CORE" && test -x "$AIOS_NODE" || exit 2
mkdir -p "$HP_WORK" "$HP_BINDIR" "$TMPDIR"
if [[ "$1" == smoke ]]; then
    # Optional quick check after a build, with independent output paths.
    python3 -B restart.py --rounds 1 --heavy 1 --case static-add native mixed --dir "$HP_WORK/smoke/restart"
    python3 -B guest_compare.py --rounds 1 --dir "$HP_WORK/smoke"
    python3 -B engines.py --rounds 1 --ms 1 --folder "$HP_WORK/engines" --out "$HP_WORK/smoke"
    exit 0
fi

python3 -B build_agent.py
bash build_engines.sh
export HP_DIGESTS="$HP_WORK/engines/pinned.txt"
python3 -B build_guest.py
python3 -B build_cost.py
python3 -B restart.py --rounds 41 --heavy 23 --dir "$HP_WORK/restart"
python3 -B serving.py --rounds 15 >"$HP_WORK/serving.json"
python3 -B guest_compare.py --rounds 25 --dir "$HP_WORK/engine-results"
python3 -B engines.py --rounds 31 --ms 12 --folder "$HP_WORK/engines" --out "$HP_WORK/engine-results"
python3 -B scale.py
python3 -B concurrent_load.py
bash parity.sh 2>&1 | tee "$HP_WORK/parity.log"
{
    cargo test --offline --manifest-path "$HP_REPO/Cargo.toml" --locked \
        --test behavior_compare --test composability --test extension_contract \
        --test inline_events --test assembly --test assembly_exhaustive
    cargo test --offline --manifest-path "$HP_REPO/native/Cargo.toml" --locked --test lifecycle
} 2>&1 | tee "$HP_WORK/kernel-check.log"
if [[ "${HP_INCLUDE_PROOFS:-0}" == 1 ]]; then
    (cd "$HP_REPO" && sh verification/prove.sh --mutations) >"$HP_WORK/verus.log" 2>&1
    (cd "$HP_REPO" && sh verification/check.sh --mutations) >"$HP_WORK/tlc.log" 2>&1
    (cd "$HP_REPO" && python3 -B verification/runtime_mutations.py) >"$HP_WORK/runtime-mutations.log" 2>&1
fi
python3 -B evidence.py --snapshot --folder "$HP_WORK/verified"
echo "Validated output is in $HP_WORK/verified"
