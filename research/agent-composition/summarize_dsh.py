"""Summarize existing DSH --dump-config output without evaluating !!js."""
from pathlib import Path
import sys
import json
import yaml

root = Path(sys.argv[1])
summary = {}
for profile in ("web", "headless", "sdk", "sdk-minimal", "acp"):
    package = root / "home" / "profiles" / profile / "package.json"
    spec = json.loads(package.read_text())["dsh"]["profile"]
    rows = yaml.load((root / (profile + ".out")).read_text(), Loader=yaml.BaseLoader)
    ids = [x["id"] for x in rows]
    assert len(ids) == len(set(ids))
    presets = {x["config"]["id"]: [p["id"] for p in x["config"]["plugins"]]
               for x in rows if x.get("name") == "@deepseek-ai/dsh-agent-preset"}
    summary[profile] = {
        "bundles": spec["bundles"], "rootEntries": ids,
        "disabledExplicitly": [x["id"] for x in rows if x.get("disabled") == "true"],
        "presets":presets,
    }
    print(profile, len(ids), [(key,len(val)) for key,val in presets.items()])
Path(sys.argv[2]).write_text(json.dumps(summary,ensure_ascii=False,indent=2)+"\n")
