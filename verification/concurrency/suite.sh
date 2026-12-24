#!/usr/bin/env bash
# Linux. Use a quiet host. Never run two cases at the same time.
set -euo pipefail
ulimit -c 0
if (( $# != 3 )); then
    echo "usage: bash $0 BUILDS TRACE_JSON FRESH_RESULT_DIR" >&2
    exit 2
fi
cd "$(dirname "$0")/../.." || exit 2
B=$(realpath "$1")
trace=$(realpath "$2")
mkdir "$3"
dest=$(realpath "$3")
R="$dest/raw"
mkdir "$R"
export PYTHONDONTWRITEBYTECODE=1
code=verification/concurrency

(cd "$B" && sha256sum -c binaries.sha256)
sha256sum "$trace"
{
    date -u
    uname -srmo
    lscpu | grep -E 'Architecture:|CPU\(s\):|Thread\(s\) per core:|Core\(s\) per socket:|Model name:'
    grep MemTotal /proc/meminfo
    grep Cpus_allowed_list /proc/self/status
    rustc -Vv
    cargo -V
    python3 -V
    strip --version | head -1
} > "$dest/environment.txt"

probe_case() {
    local dir="$1" other="$B/on/probe"
    shift
    if [[ "$dir" == control ]]; then other="$B/off/probe"; fi
    echo "$(date -u '+%T') start $dir"
    python3 -B "$code/run.py" --before "$B/pre/probe" --after "$other" --off "$B/off/probe" \
        --out "$R/$dir" "$@" > "$dest/$dir.log"
    echo "$(date -u '+%T') finish $dir"
}

python3 -B "$code/footprint.py" "$B" "$R/footprint.csv"
probe_case cpu --trace "$trace" --modes before,window,pool,notify,window4,pool4,notify4 --sizes 1,64,1000,2000 --rounds 7
probe_case scale --scale --sizes 1000,2000 --rounds 9
probe_case http250 --sizes 1,64,1000,2000 --delay 250 --rounds 5
probe_case http25 --sizes 1,1000,2000 --delay 25 --rounds 6
probe_case mechanics --mechanisms --sizes 1000,2000 --rounds 9
probe_case control --modes before,passive --sizes 1,64,1000 --rounds 5 --delay 25
probe_case passive --modes before,passive --sizes 1,64,1000 --rounds 5 --delay 25
probe_case overload --modes notify --sizes 4096,4500 --rounds 3 --delay 25
python3 -B "$code/dispatch.py" "$B" "$dest/dispatch.csv"
# Keep large numbers of snapshot rewrites off the physical disk. This is
# deliberately separate from in-memory scheduling and actual SSD durability.
export TMPDIR=/dev/shm
python3 -B "$code/idle.py" "$B" "$dest/idle.csv"
probe_case durable --modes before,off,passive,notify --sizes 1,64,128 --rounds 3 --delay 25 --durable
probe_case durable1k --modes before,off,passive,notify --sizes 1000 --rounds 1 --delay 25 --durable
python3 -B "$code/summarize.py" --out "$dest/summary" --binaries "$B/binaries.sha256" "$R"/footprint.csv "$R"/*/*.csv
python3 -B "$code/paired.py" "$R" "$dest/paired.csv"
echo "$(date -u '+%T') verified"
