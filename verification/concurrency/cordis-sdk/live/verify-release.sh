#!/usr/bin/env bash
# Run against the SDK in the supplied release archive, never a developer build.
set -euo pipefail
src=$(cd "$(dirname "$0")/../../../.." && pwd)
archive=$(realpath "${1:?supply plugin-sdk-<version>.zip}")
rounds=${2:-1}
[[ $rounds =~ ^[1-9][0-9]?$ ]] || { echo 'expected 1..99 rounds' >&2; exit 2; }
name=$(basename "$archive" .zip)
[[ $name =~ ^plugin-sdk-[0-9]+\.[0-9]+\.[0-9]+$ ]] || exit 2
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
out=$(mktemp "$PWD/$name-live-XXXXXXXX.jsonl")
if [[ -f "$archive.sha256" ]]; then
  (cd "$(dirname "$archive")" && sha256sum --check "$name.zip.sha256")
fi
unzip -q "$archive" -d "$work"
cd "$work/$name"
sha256sum --quiet --check SHA256SUMS

base=verification/concurrency
dev=$base/cordis-sdk
full=$base/experiment-one/dsh
mkdir -p "$dev/live" "$full" agent/adapters
cp "$src"/agent/adapters/plugin-manifest.mjs agent/adapters/
cp "$src/$base"/{dsh-contract,manifest,envelope}.test.mjs "$base/"
cp "$src/$dev"/*.test.mjs "$dev/"
cp "$src/$dev/live"/{Cargo.toml,Cargo.lock,main.rs,events.rs,native.rs,sessions.mjs,capacity.mjs} "$dev/live/"
for dir in "$dev" "$full"; do cp "$src/$dir"/{package,package-lock}.json "$dir/"; done
# Existing fixtures are read-only. Otherwise npm uses only the temporary tree.
use_fixture() {
  local rel=$1 existing=$2
  if [[ -n "$existing" ]]; then
    [[ "$existing" = /* && -d "$existing/node_modules" ]]
    cmp "$rel/package-lock.json" "$existing/package-lock.json"
    ln -s "$existing/node_modules" "$rel/node_modules"
  else
    npm ci --ignore-scripts --no-fund --no-audit --prefix "$rel"
  fi
}
use_fixture "$dev" "${AIOS_VERIFICATION_DEPS:-}"
use_fixture "$full" "${AIOS_LIVE_DEPS:-}"
export AIOS_DSH_ROOT="$PWD/$dev" NODE_PATH="$PWD/$dev/node_modules"
export CARGO_TARGET_DIR="$work/build" CARGO_NET_OFFLINE=true CARGO_INCREMENTAL=0
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2} CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
unset AIOS_CORDIS_CONSUMER
node -v
cargo +1.98.1 --version
node "$NODE_PATH/typescript/bin/tsc" --noEmit --target es2024 --lib es2024,dom \
  --strict --module NodeNext --moduleResolution NodeNext --types node \
  --typeRoots "$NODE_PATH/@types" sdk/cordis/tests/types.mts
cargo +1.98.1 test --offline --locked --workspace --all-features --manifest-path sdk/Cargo.toml
node --test sdk/cordis/tests/*.test.mjs "$dev"/*.test.mjs "$base"/{dsh-contract,manifest,envelope}.test.mjs
cargo +1.98.1 build --offline --locked --all-features --manifest-path sdk/Cargo.toml --examples
node sdk/cordis/examples/roundtrip.mjs "$CARGO_TARGET_DIR/debug/examples/cordis_bridge"
node sdk/cordis/examples/burst.mjs "$CARGO_TARGET_DIR/debug/examples/cordis_load" "$AIOS_DSH_ROOT"
export AIOS_DSH_ROOT="$PWD/$full" NODE_PATH="$PWD/$full/node_modules"
features=()
if ! grep -Fq 'pub fn service_backpressure(' src/runtime.rs; then
  features=(--no-default-features --features local-channel,decoded-ingress)
fi
cargo +1.98.1 build --offline --locked --release --manifest-path "$dev/live/Cargo.toml" "${features[@]}"
bridge="$CARGO_TARGET_DIR/release/aios-cordis-live"
"$CARGO_TARGET_DIR/release/aios-native-live" 4 1000
"$CARGO_TARGET_DIR/release/aios-event-live" 1000 4 1000
node "$dev/live/sessions.mjs" 1000 "$bridge" wire-index --service
node "$dev/live/capacity.mjs" "$bridge"
for ((i=1; i<=rounds; i++)); do
  if ((i % 2)); then paths=(direct kernel wire-index local indexed); else paths=(indexed local wire-index kernel direct); fi
  for n in 1 1000; do
    for mode in "${paths[@]}"; do
      if [[ $mode = direct ]]; then
        node "$dev/live/sessions.mjs" "$n" direct | tee -a "$out"
      else
        node "$dev/live/sessions.mjs" "$n" "$bridge" "$mode" | tee -a "$out"
      fi
    done
  done
done
sha256sum --quiet --check SHA256SUMS
printf 'Session results saved in %s\n' "$out"
