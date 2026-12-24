"""Recalculate the design page's numbers without running any build or plugin."""
import argparse
import csv
import json
from math import ceil, isfinite
from pathlib import Path
from statistics import median

HERE = Path(__file__).resolve().parent
RESTART = HERE.parents[1] / "hotplug-decision" / "results" / "restart"
EMPTY = {"aios", "aios-min", "node-base", "cordis"}
PLUGINS = {"rust-lib", "rust", "node"}


def p95(values):
    return sorted(values)[ceil(0.95 * len(values)) - 1]


def read_batch(directory):
    report = json.loads((directory / "summary.json").read_text())
    meta = report["meta"]
    with (directory / "trials.csv").open() as stream:
        rows = list(csv.DictReader(stream))
    n = meta["trials"]
    labels = EMPTY | PLUGINS
    assert report["stats"].keys() == labels
    assert len(rows) == len(labels) * n
    for i in range(0, len(rows), len(labels)):
        assert {r["name"] for r in rows[i:i + len(labels)]} == labels
    for label in labels:
        group = [row for row in rows if row["name"] == label]
        summary = report["stats"][label]
        assert len(group) == n == summary["trials"]
        for row in group:
            assert {k for k, v in row.items() if v} == (summary.keys() - {"trials"}) | {"name"}
            assert int(row["ready_children"]) == int(label in ("rust", "node"))
            assert 0 < int(row["ready_pss"]) <= int(row["ready_rss"])
            assert float(row["start_us"]) > 0
            if label in PLUGINS:
                for size in ("small", "large"):
                    assert 0 < int(row[size + "_p50_ns"]) <= int(row[size + "_p95_ns"])
        for field in summary.keys() - {"trials"}:
            seq = [float(r[field]) for r in group]
            assert all(map(isfinite, seq))
            assert summary[field] == dict(min=min(seq), max=max(seq), median=median(seq), p95=p95(seq))
    files = meta["files"]
    totals = {k: sum(files[f]["bytes"] for f in group) for k, group in meta["groups"].items()}
    assert totals == meta["bytes"]
    assert totals["cordis"] == totals["node-runtime"] + totals["cordis-with-node-installed"]
    abi, = [k for k in files if k.startswith("lib") and k.endswith(".so") and not k.startswith("libstd-")]
    assert set(meta["groups"]["aios"]) == {"dynamic", abi,
                                           next(key for key in files if key.startswith("libstd-"))}
    return rows, meta


def compare(folder):
    rows = []
    batches = sorted(folder.glob("batch-*"))
    assert batches
    previous = None
    seeds = set()
    for directory in batches:
        batch, meta = read_batch(directory)
        if previous is not None:
            assert meta["files"] == previous["files"]
        assert meta["seed"] not in seeds
        seeds.add(meta["seed"])
        previous = meta
        rows.extend(batch)
    sizes = meta["bytes"]
    result = {"launches": len(rows)}
    for name in ("aios", "cordis", "aios-min", "node-base", "rust-lib", "rust", "node"):
        selected = [r for r in rows if r["name"] == name]
        if name in EMPTY:
            values = {"startup_ms": median(float(r["start_us"]) for r in selected) / 1000,
                      "idle_pss_p95_MiB": p95([int(r["ready_pss"]) for r in selected]) / 1024,
                      "idle_rss_p95_MiB": p95([int(r["ready_rss"]) for r in selected]) / 1024}
            if name in sizes:
                values["delivery_MiB"] = sizes[name] / 2**20
        else:
            values = {"plugin_KiB": sizes[name] / 1024}
            for size in ("small", "large"):
                values[size + "_us"] = median(int(r[size + "_p50_ns"]) for r in selected) / 1000
        result[name] = {k: round(v, 2) for k, v in values.items()}
    result["cordis_excluding_node_KiB"] = round(sizes["cordis-with-node-installed"] / 1024, 2)
    for group in ("native", "mixed"):
        data = json.loads((RESTART / (group + ".json")).read_text())
        values = {}
        for mode in ("fast", "live"):
            times = [r["ready_ms"] for r in data["data"][mode]]
            observed = median(times)
            assert data["summary"][mode]["ready_ms"]["p50"] == observed
            values[mode + "_ms"] = observed
        result["update_" + group] = values
    return result


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("enable Python assertions")
    ap = argparse.ArgumentParser()
    ap.add_argument("folder", nargs="?", type=Path, default=HERE / "results")
    print(json.dumps(compare(ap.parse_args().folder), indent=2))
