#!/bin/sh
# Compile an independent Go plugin and exercise the common native event test.
set -eu
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
(cd go && go vet ./... && CGO_ENABLED=0 go build -mod=readonly -o "$work/worker" ./cmd/events-worker)
BRIDGE_GO_EVENTS_BIN="$work/worker" cargo test --locked --all-features \
    --test language_events -- --ignored --exact go_events_cross_process_in_both_directions
