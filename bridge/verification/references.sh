#!/bin/sh
# Each worker first calls a Rust publisher, then publishes to the Rust reader.
set -eu
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
if [ "$#" -eq 0 ]; then set -- python go swift; fi
# Cargo exits successfully when a renamed test matches nothing.
run_reference_test() {
    if ! cargo test --locked --all-features --test references -- --include-ignored --exact "$1" --nocapture >"$work/result" 2>&1; then
        cat "$work/result" >&2
        return 1
    fi
    cat "$work/result"
    grep -q 'test result: ok. 1 passed; 0 failed;' "$work/result"
}

python_checked=false
for guest; do
    case "$guest" in
        python)
            /usr/bin/python3 -ISB verification/python_references.py --self-test
            python_checked=true ;;
        go)
            (cd go && go test ./... && CGO_ENABLED=0 go build -mod=readonly -o "$work/go" ./cmd/references-worker)
            export BRIDGE_GO_REFERENCES_BIN="$work/go" ;;
        swift)
            swiftc -swift-version 6 -warnings-as-errors swift/*.swift verification/SwiftReferences.swift -o "$work/swift"
            export BRIDGE_SWIFT_REFERENCES_BIN="$work/swift" ;;
        *) echo 'usage: sh bridge/verification/references.sh [python] [go] [swift]' >&2; exit 2 ;;
    esac
    run_reference_test "languages::${guest}_references"
done
if "$python_checked" && [ -x "$work/go" ] && [ -x "$work/swift" ]; then
    sh verification/identities.sh "$work/certs" origin reader relay
    export BRIDGE_REFERENCE_CERTS="$work/certs"
    run_reference_test network::references_across_language_pairs
fi
