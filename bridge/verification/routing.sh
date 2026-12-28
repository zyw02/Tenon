#!/bin/sh
# Private container networks. No host port, storage service or credentials.
set -eu
cd "$(dirname "$0")/../.."
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-1.97.1}"
build=bridge/Cargo.toml
case "${1:-}" in
    --docker)
        shift
        command -v docker >/dev/null
        command -v openssl >/dev/null
        target=routing
        # Do not assume target/debug, the package hash or a specific target dir.
        artifacts=$(mktemp)
        trap 'rm -f "$artifacts"' EXIT
        cargo test --manifest-path "$build" --locked --release --all-features \
            --test "$target" --no-run --message-format=json-render-diagnostics > "$artifacts"
        binary=$(python3 -c '
import json, sys
paths = [item["executable"] for item in map(json.loads, sys.stdin)
         if item.get("executable") and item["target"]["name"] == sys.argv[1]
         and "test" in item["target"]["kind"]]
if len(paths) != 1:
    raise SystemExit("expected one matching test executable")
print(paths[0])
' < "$artifacts" "$target")
        python3 -B -u bridge/verification/routing_cluster.py "$binary" "$@"
        ;;
    '')
        cargo test --manifest-path "$build" --locked --all-features --test routing
        ;;
    *)
        echo 'usage: sh bridge/verification/routing.sh [--docker [--load 1 1000 2000] [--ingress-limit 16] [--entry-width 8] [--index-width 8] [--guests c1 w1 p1]]' >&2
        exit 2
        ;;
esac
