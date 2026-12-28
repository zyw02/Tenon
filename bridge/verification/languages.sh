#!/bin/sh
# Usage: sh bridge/verification/languages.sh [python] [node] [bun] [go] [swift]
set -eu
cd "$(dirname "$0")/../.."
export CARGO_TARGET_DIR="$(realpath -m "${CARGO_TARGET_DIR:-$PWD/bridge/target}")"
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.98.1}"
if [ "$#" -eq 0 ]; then set -- python node bun go swift; fi
manifest=bridge/Cargo.toml
cargo build --manifest-path "$manifest" --all-features --locked --example node --bin bridge-worker
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
for guest; do
    case "$guest" in
        python)
            program=/usr/bin/python3
            cargo test --manifest-path "$manifest" --all-features --locked --test languages python_service ;;
        node|bun) program="$(command -v "$guest")";;
        go)
            program="$scratch/guest-go"
            (cd bridge/go && go vet ./... && CGO_ENABLED=0 go build -mod=readonly -o "$program" ./cmd/worker) ;;
        swift)
            program="$scratch/guest-swift"
            swiftc -swift-version 6 -warnings-as-errors bridge/swift/Bridge.swift \
                bridge/examples/lang/Worker.swift -o "$program"
            swiftc -swift-version 6 -warnings-as-errors -D BRIDGE_PACKET_TEST bridge/swift/*.swift \
                bridge/examples/lang/Worker.swift bridge/verification/SwiftChannel.swift -o "$program-channel"
            timeout 20 "$program-channel" --self-test
            AIOS_PROGRAM="$program-channel" AIOS_GUEST=swift cargo test --manifest-path "$manifest" \
                --all-features --locked --test languages external_workers -- --ignored --nocapture ;;
        *) echo "unknown guest $guest" >&2; exit 2 ;;
    esac
    if [ "$guest" != python ]; then
        AIOS_PROGRAM="$program" AIOS_GUEST="$guest" cargo test --manifest-path "$manifest" \
            --all-features --locked --test languages external_workers -- --ignored --nocapture
    fi
    python3 -IB bridge/verification/worker.py "$CARGO_TARGET_DIR/debug" "$guest" "$program" --wss
done
