#!/bin/sh
# Use the installed, pinned DSH packages as a behavior reference only.
set -eu
here=$(CDPATH="" cd -- "$(dirname -- "$0")" && pwd)
data=$(CDPATH="" cd -- "$1" && pwd)
out=$2
if [ ! -f "$data/stock-999-9.txt" ]; then echo 'Need at least 1000 orders' >&2; exit 1; fi
mkdir "$out"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
module_root=${DSH_PTC_ROOT:-$here}
node=$(command -v node)
for n in 1 1000; do
    window=1
    if [ "$n" = 1000 ]; then window=8; fi
    for case_key in stock-10 mixed-10 stock-1; do
        name=${case_key%-*}
        width=${case_key#*-}
        output="$out/dsh-$n-$case_key.json"
        env -i HOME="$work" PATH="$PATH" TMPDIR="$work" LANG=C.UTF-8 \
            DSH_PTC_ROOT="$module_root" "$node" "$here/dsh.mjs" \
            "$data" "$n" "$window" 10 "$name" 25 "$width" > "$work/result.json"
        mv "$work/result.json" "$output"
        echo "Verified $output"
    done
done
