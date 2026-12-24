#!/usr/bin/env bash
# All build outputs remain under the main project's ignored target/ by default.
set -euo pipefail
umask 077
cd "$(dirname "$0")"
export RUSTUP_TOOLCHAIN=${RUSTUP_TOOLCHAIN:-1.98.1}
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2}
export CARGO_INCREMENTAL=0
export PROBE_WASMI_SCOPE=version
export PYTHONDONTWRITEBYTECODE=1
unset PYTHONOPTIMIZE
work="$(cd ../../.. && pwd)/target/evolution-evidence"
mkdir -p "$work/tmp"
export TMPDIR="$work/tmp"
export CARGO_TARGET_DIR="$work/target"
export EVO_BIN="$CARGO_TARGET_DIR/probe-bin"
bash build.sh
python3 -B compare.py "$EVO_BIN" > "$work/results.json"
python3 -B learn.py "$EVO_BIN" > "$work/learn.json"
python3 -B rolling.py "$EVO_BIN" > "$work/rolling.json"
for mode in linked global instance version; do
    if [[ $mode == linked ]]; then
        python3 -B soak.py --mode linked "$EVO_BIN" > "$work/$mode.json"
    else
        PROBE_WASMI_SCOPE="$mode" python3 -B soak.py "$EVO_BIN" > "$work/$mode.json"
    fi
done
python3 -B - "$work" <<'PY'
from pathlib import Path
import sys,json
folder = Path(sys.argv[1])
def read(name):
    return json.loads((folder / (name+".json")).read_text())

for name,stats in read("results")["medians"].items():
    print(name, stats)
print("policy selection", read("learn")["groups"])
print("distinct replacements", read("rolling")["versions"])
for name in ("linked","global","instance","version"):
    data=read(name)
    print(name, "idle PSS KiB",[(r["round"], r["idle"]["pss_kib"]) for r in data["samples"]])
print("Results:", folder)
PY
