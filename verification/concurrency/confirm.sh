#!/usr/bin/env bash
# A new, paired run. No selection or reuse of the initial multi-mode trials.
set -euo pipefail
ulimit -c 0
if (( $# != 3 )); then
    echo "usage: bash $0 BUILDS TRACE_JSON RESULT_DIR" >&2
    exit 2
fi
cd "$(dirname "$0")/../.."
B=$(realpath "$1")
trace=$(realpath "$2")
dest=$(realpath "$3")
R="$dest/raw"
code=verification/concurrency
(cd "$B" && sha256sum -c binaries.sha256)
python3 -B "$code/run.py" --before "$B/pre/probe" --after "$B/on/probe" \
    --out "$R/confirm" --trace "$trace" --modes window4,notify4 --rounds 20 \
    --sizes 1000,2000 > "$dest/confirm.log"
python3 -B "$code/summarize.py" --out "$dest/summary" --binaries "$B/binaries.sha256" \
    "$R"/confirm/sessions.csv
python3 -B "$code/paired.py" "$R" "$dest/paired.csv"
python3 -B - "$R/confirm/sessions.csv" <<'PY' | tee "$dest/confirm.txt"
import csv
from math import comb
from statistics import median
import sys

with open(sys.argv[1]) as src:
    rows = list(csv.DictReader(src))
assert len(rows) == 80
for n in (1000, 2000):
    records = [row for row in rows if int(row["n"]) == n]
    assert all(int(r["ok"]) == n for r in records)
    pairs = []
    for i in range(20):
        group = [row for row in records if int(row["round"]) == i]
        order = ["window4", "notify4"]
        assert [row["mode"] for row in group] == (order[::-1] if i % 2 else order)
        times = {row["mode"]: float(row["last_ok_ms"]) for row in group}
        pairs.append((times["window4"], times["notify4"]))
    before, after = map(median, zip(*pairs))
    gains = [100 * (a-b) / a for a, b in pairs]
    wins, losses = sum(x > 0 for x in gains), sum(x < 0 for x in gains)
    k = wins + losses
    p = min(1.0, 2 * sum(comb(k,j) for j in range(min(wins,losses)+1)) / (2**k))
    print(f"{n}: control={before:.3f}ms scheduled={after:.3f}ms median_paired_gain={median(gains):.3f}%"
          f" wins={wins} losses={losses} ties={20-k} two_sided_sign_p={p:.9g}")
PY
