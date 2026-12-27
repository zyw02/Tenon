#!/usr/bin/env sh
set -eu

cd "$(dirname "$0")/.."
case "${1:-}" in
    ''|--mutations) ;;
    *) echo 'usage: sh verification/check.sh [--mutations]' >&2; exit 2 ;;
esac
jar=${AIOS_TLA_JAR:-"$PWD/target/tla2tools.jar"}
if [ ! -f "$jar" ]; then
    echo "Set AIOS_TLA_JAR to tla2tools.jar 1.7.4. See verification/README.md" >&2
    exit 1
fi
python3 verification/model_mutations.py "$jar" --baselines
if [ "${1:-}" = '--mutations' ]; then
    python3 verification/model_mutations.py "$jar"
fi
