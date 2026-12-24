"""Matched process-readiness and tool-call comparisons, with disk sizes."""
import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import platform
import random
import subprocess
import sys
from time import perf_counter_ns

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import measure

GROUPS = {
    "aios": ["dynamic", "bare"],
    "aios-min": ["bare", "bare"],
    "cordis": ["node", "cordis.mjs"],
    "node-base": ["node", "baseline.mjs"],
}
ROUTES = [*GROUPS, "rust", "node", "rust-lib"]


def empty(folder, env, name):
    exe, entry = GROUPS[name]
    cmd = [str(folder / exe), entry]
    start = perf_counter_ns()
    p = subprocess.Popen(cmd, cwd=folder, env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE)
    try:
        ready = measure.read(p)
        elapsed = perf_counter_ns() - start
        assert ready == "ready"
        stats = measure.snapshot(p)
        assert stats["children"] == 0
        p.stdin.write(b"end\n")
        p.stdin.flush()
        p.stdin.close()
        assert p.wait(timeout=10) == 0
        return dict(name=name, start_us=elapsed / 1000,
                    **{"ready_" + k: value for k, value in stats.items()})
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
        p.stdin.close()
        p.stdout.close()


def artifacts(folder):
    std, = folder.glob("libstd-*.so")
    files = {}
    for file in sorted(folder.rglob("*")):
        if not file.is_file():
            continue
        with file.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        files[str(file.relative_to(folder))] = {
            "bytes": file.stat().st_size,
            "sha256": digest,
        }
    js = [key for key in files if key.startswith("node_modules/")]
    assert len(js) == 4
    groups = {
        "aios": ["dynamic", "libplugin_abi.so", std.name],
        "aios-min": ["bare"],
        "cordis": ["node", "cordis.mjs", *js],
        "cordis-with-node-installed": ["cordis.mjs", *js],
        "node-runtime": ["node"],
        "rust-lib": ["hash.so"],
        "rust": ["hash-child"],
        "node": ["child.js"],
    }
    return files, groups


def run(folder, dest, batch, trials):
    dest.mkdir(parents=True, exist_ok=False)
    files, groups = artifacts(folder)
    for pkg, expected in (("cordis", "4.1.0"), ("cosmokit", "1.9.0")):
        data = folder / "node_modules" / "@deepseek-ai" / pkg / "package.json"
        assert json.loads(data.read_text())["version"] == expected
    os.environ.pop("NODE_OPTIONS", None)
    os.environ.pop("NODE_PATH", None)
    os.environ.pop("LD_LIBRARY_PATH", None)
    os.environ["AB_NODE"] = str(folder / "node")
    normal_env = dict(os.environ)
    dynamic_env = dict(normal_env, LD_LIBRARY_PATH=str(folder))
    metadata = {
        "rustc": subprocess.check_output(["rustc", "-V"], text=True).strip(),
        "node": subprocess.check_output([folder / "node", "-v"], text=True).strip(),
        "platform": platform.platform(),
        "cpus": len(os.sched_getaffinity(0)),
        "seed": 4352817 + batch,
        "trials": trials,
        "typescript": "6.0.3",
        "files": files,
        "groups": groups,
        "bytes": {k: sum(files[f]["bytes"] for f in group) for k, group in groups.items()},
    }

    def once(name):
        if name in GROUPS:
            return empty(folder, dynamic_env if name == "aios" else normal_env, name)
        return measure.once(folder, name, dynamic_env)

    for name in ROUTES:
        once(name)
    rng = random.Random(metadata["seed"])
    rows = []
    order = list(ROUTES)
    for _ in range(trials):
        rng.shuffle(order)
        rows.extend(once(name) for name in order)
    results = measure.summarise(rows)
    assert artifacts(folder) == (files, groups)
    with (dest / "trials.csv").open("w", newline="") as target:
        columns = ["name"] + sorted(set().union(*(row.keys() for row in rows)) - {"name"})
        writer = csv.DictWriter(target, fieldnames=columns, lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)
    (dest / "summary.json").write_text(
        json.dumps({"meta": metadata, "stats": results}, sort_keys=True, indent=2) + "\n"
    )
    print("batch", batch, "bytes", metadata["bytes"])
    for case in ROUTES:
        r = results[case]
        print(case, r["trials"], "start_ms %.3f" % (r["start_us"]["median"]/1000),
              "PSS_p95_MiB %.3f" % (r["ready_pss"]["p95"]/1024),
              *(f"{k} {r[k]['median']}" for k in ("small_p50_ns", "large_p50_ns") if k in r))


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    ap = argparse.ArgumentParser()
    ap.add_argument("work", type=Path)
    ap.add_argument("--trials", type=int, default=51)
    ap.add_argument("--batches", type=int, default=2)
    args = ap.parse_args()
    if min(args.trials, args.batches) < 1:
        ap.error("counts must be positive")
    folder = (args.work / "dist").resolve(strict=True)
    for batch in range(1, args.batches + 1):
        run(folder, args.work / f"batch-{batch}", batch, args.trials)
