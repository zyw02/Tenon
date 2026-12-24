#!/usr/bin/env bash
# Both sides use the same buffered snapshot format. Queue on the caller
# with the feature off, or in the kernel with completion notification.
set -euo pipefail
ulimit -c 0
if (( $# != 2 )); then
    echo "usage: bash $0 BUILDS RESULT_DIR" >&2
    exit 2
fi
cd "$(dirname "$0")/../.."
B=$(realpath "$1")
dest=$(realpath "$2")
R="$dest/raw"
code=verification/concurrency
(cd "$B" && sha256sum -c binaries.sha256)
TMPDIR=/dev/shm python3 -B "$code/run.py" --before "$B/pre/probe" --off "$B/off/probe" \
    --after "$B/on/probe" --out "$R/ledger-budget" --durable --delay 25 \
    --modes off_window,notify,off_window4,notify4 --rounds 4 --sizes 1000 > "$dest/ledger-budget.log"
python3 -B "$code/summarize.py" --out "$dest/summary" --binaries "$B/binaries.sha256" \
    "$R"/ledger-budget/sessions.csv
python3 -B "$code/paired.py" "$R" "$dest/paired.csv"
