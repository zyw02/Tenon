#!/bin/sh
# Launch from any directory. Supply a locked npm installation to opt into JS.
set -eu
cd "$(dirname "$0")/../.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/bridge/target}"
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.98.1}"
export BRIDGE_BURST=1
node="${PLUGIN_SDK_NODE:-node}"
cordis=false
dsh=false
guests=false
mutations=false
only_ipc=false
for arg; do
    case "$arg" in
        --cordis) cordis=true ;;
        --dsh) cordis=true; dsh=true ;;
        --mutations) mutations=true ;;
        --guests) guests=true ;;
        --ipc-only) only_ipc=true ;;
        *) echo 'usage: sh bridge/verification/check.sh [--cordis | --dsh] [--mutations] [--guests] [--ipc-only]' >&2; exit 2 ;;
    esac
done
if "$only_ipc" && { "$guests" || "$mutations"; }; then
    echo 'Network checks require the tls feature.' >&2
    exit 2
fi
if "$dsh"; then
    export AIOS_DSH_ROOT="${AIOS_DSH_ROOT:-$PWD/verification/concurrency/cordis-sdk}"
    test -d "$AIOS_DSH_ROOT/node_modules/@deepseek-ai/dsh-skill" ||
        { echo 'Missing locked DSH fixtures. See bridge/README.md.' >&2; exit 1; }
else
    unset AIOS_DSH_ROOT
fi
build=bridge/Cargo.toml
demo="$CARGO_TARGET_DIR/debug/examples/node"
cargo fmt --manifest-path "$build" --all --check
cargo clippy --manifest-path "$build" --locked --all-targets --no-default-features -- -D warnings
cargo test --manifest-path "$build" --locked --all-targets --no-default-features -- --nocapture
cargo build --manifest-path "$build" --locked --no-default-features --example node
python3 -B bridge/verification/processes.py "$demo" --local-only
if "$cordis"; then
    "$node" --test bridge/verification/events.test.mjs bridge/verification/cordis-unload.test.mjs
    "$node" --test bridge/verification/references.test.mjs bridge/verification/values.test.mjs
    "$node" bridge/verification/cordis-peer.mjs "$demo"
fi
if "$only_ipc"; then exit 0; fi
# Typical library users enable routing with default TLS, without the CLI.
cargo clippy --manifest-path "$build" --locked --features routing --all-targets -- -D warnings
cargo clippy --manifest-path "$build" --locked --all-features --all-targets -- -D warnings
cargo test --manifest-path "$build" --locked --all-features --all-targets -- --nocapture
cargo test --manifest-path "$build" --locked --all-features --doc
cargo build --manifest-path "$build" --locked --example node
python3 -B bridge/verification/processes.py "$demo"
if "$cordis"; then
    "$node" bridge/verification/cordis-peer.mjs "$demo" --tls
    AIOS_NODE="$(command -v "$node")" cargo test --manifest-path "$build" --locked --all-features \
        --test host -- --ignored --nocapture
    AIOS_NODE="$(command -v "$node")" cargo test --manifest-path "$build" --locked --all-features \
        --test sessions -- --ignored --exact approved_runtime_opens_runs_and_cleans_up_three_process_sessions
    AIOS_NODE="$(command -v "$node")" cargo test --manifest-path "$build" --locked --all-features \
        --test references -- --ignored --exact native_cordis_references_share_results_and_release_independent_grants
    AIOS_NODE="$(command -v "$node")" cargo test --manifest-path "$build" --locked --all-features \
        --test typed_values -- --ignored --exact native_cordis_values_round_trip_without_changing_plain_json
fi
if "$dsh"; then
    types="$AIOS_DSH_ROOT/node_modules"
    "$node" "$types/typescript/bin/tsc" --noEmit --target es2024 --lib es2024,dom --strict \
        --module NodeNext --moduleResolution NodeNext --types node --typeRoots "$types/@types" \
        bridge/verification/types.mts
fi
if "$mutations"; then
    CARGO_INCREMENTAL=1 python3 -B bridge/verification/mutations.py
fi
if "$guests"; then
    cargo build --manifest-path "$build" --locked --release --example node
    python3 -B bridge/verification/two_guests.py "$CARGO_TARGET_DIR/release/examples/node" --burst
    if "$dsh"; then
        python3 -B bridge/verification/two_guests.py "$CARGO_TARGET_DIR/release/examples/node" --burst --dsh "$AIOS_DSH_ROOT"
    fi
fi
