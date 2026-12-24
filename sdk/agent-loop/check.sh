#!/bin/sh
# Local, deterministic end-to-end check using public SDK entry points.
set -eu
here=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
out=$1
suite=${2:-quick}
case "$suite" in
  quick) count=1000 ;;
  full) count=5000 ;;
  *) echo 'Use sh check.sh OUTPUT [quick|full]' >&2; exit 1 ;;
esac
mkdir "$out"
out=$(CDPATH="" cd -- "$out" && pwd)
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$here/target"}
export PYTHONDONTWRITEBYTECODE=1
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2}
cd "$here"
cargo test --locked --release --all-targets
cargo build --locked --release --bins --examples
bin="$CARGO_TARGET_DIR/release"
python3 fixtures.py "$out/data" --sessions "$count"
"$bin/aios-ptc" --manifest > "$out/plugins.json"
"$bin/aios-ptc" "$out/data" > "$out/turn.json"
python3 benchmark.py "$out/burst" --data "$out/data" --bin "$bin/examples/load" --suite "$suite"
python3 benchmark.py "$out/burst" --verify
if [ "$suite" = full ]; then
  python3 steady.py "$out/steady" --data "$out/data" --bin "$bin/examples/steady"
  python3 steady.py "$out/steady" --verify
fi
echo "Results in $out"
