#!/usr/bin/env bash
set -euo pipefail
export DSH_CORDIS_ENTRY="$AIOS_DSH_ROOT/node_modules/@deepseek-ai/cordis/lib/index.js"
"$AIOS_NODE" --test "$HP_REPO/tests/behavior_compare/cordis.test.mjs"
"$AIOS_NODE" --expose-internals cordis.mjs
python3 -B "$HP_REPO/agent/tests/native_libraries.py" --agent "$HP_BINDIR/agent" --versions 24 --cycles 48 \
  --node "$AIOS_NODE" --dsh-root "$AIOS_DSH_ROOT" --openclaw-core "$AIOS_OPENCLAW_CORE" --example "$HP_BINDIR/v1.so"
python3 -B - <<'PY'
from restart import *
import hot_update
args=SimpleNamespace(agent=BINS/"agent",node=os.environ["AIOS_NODE"],dsh_root=os.environ["AIOS_DSH_ROOT"],
                     openclaw_core=os.environ["AIOS_OPENCLAW_CORE"], esbuild=None)
with fixture() as server:
    for test in (hot_update.shared_release,hot_update.watch_release,hot_update.recover_crash,hot_update.mixed_release):
        with tempfile.TemporaryDirectory(prefix="hp-compat-") as folder:
            server.requests.clear()
            test(args,Path(folder),server)
PY
