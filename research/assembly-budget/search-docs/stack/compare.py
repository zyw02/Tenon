"""Measure the same search in complete, independently deployable application fixtures."""
import argparse
import ctypes
import gzip
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import random
import select
import statistics
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from measure import TERMS, read, reference

MODES = ("dylib", "rust-worker", "ts-worker", "cordis")
WORKERS = {"rust-worker": "doc-search-worker", "ts-worker": "node", "mixed": "node"}
SEEDS = (20261214, 356617)
ROUNDS = 15
WARMUP = 48
BLOCKS = 5
CALLS = 200
BASELINE = HERE.parents[1] / "selection" / "baseline.mjs"
LIBC = ctypes.CDLL(None)
LIBC.clock_getcpuclockid.argtypes = [ctypes.c_int, ctypes.POINTER(ctypes.c_int)]
LIBC.clock_getcpuclockid.restype = ctypes.c_int


def load_results(path):
    if path.suffix == ".gz":
        with gzip.open(path, "rt", encoding="utf-8") as stream:
            return json.load(stream)
    return json.loads(path.read_text())


def cpu_clock(pid):
    clock = ctypes.c_int()
    result = LIBC.clock_getcpuclockid(pid, ctypes.byref(clock))
    if result:
        raise OSError(result, os.strerror(result))
    return clock.value


def children(pid):
    found = set()
    for thread in Path(f"/proc/{pid}/task").iterdir():
        try:
            found.update(map(int, (thread / "children").read_text().split()))
        except FileNotFoundError:
            continue
    return sorted(found)


def processes(root, directory, mode):
    pids = [root, *children(root)]
    names = ["node" if mode in ("node-only", "cordis") else "doc-stack"]
    if mode in WORKERS:
        names.append(WORKERS[mode])
    assert len(names) == len(pids)
    for pid, name in zip(pids, names):
        assert Path(f"/proc/{pid}/exe").readlink() == directory / name
    assert all(not children(pid) for pid in pids[1:])
    return pids


def memory(pid):
    # Linux reports these fields in KiB. PSS apportions each shared page.
    lines = Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()
    fields = {key: int(line.split()[1]) for line in lines
              if (key := line.split()[0].rstrip(":")) in ("Pss", "Pss_Anon", "Rss")}
    assert 0 < fields["Pss_Anon"] <= fields["Pss"] <= fields["Rss"]
    return fields


def artifacts(packages, modes=MODES):
    out = {}
    for mode in modes:
        root = packages / mode
        out[mode] = {}
        for file in sorted(root.rglob("*")):
            assert not file.is_symlink()
            if file.is_file():
                with file.open("rb") as stream:
                    sha = hashlib.file_digest(stream, "sha256").hexdigest()
                out[mode][str(file.relative_to(root))] = {"bytes": file.stat().st_size, "sha256": sha}
    return out


def exchange(proc, request):
    start = time.perf_counter_ns()
    if request:
        proc.stdin.write(request)
        proc.stdin.flush()
    if not select.select([proc.stdout], [], [], 8)[0]:
        raise TimeoutError("no response")
    response = proc.stdout.readline()
    end = time.perf_counter_ns()
    if not response.endswith(b"\n"):
        raise RuntimeError("incomplete response")
    return response, end, end - start


def verify(line, expected):
    if json.loads(line) != expected:
        raise ValueError("different query result")


def trial(packages, docs, mode, queries, smoke=False):
    idle = mode == "node-only"
    root = packages / ("cordis" if idle else mode)
    if idle:
        cmd = [root / "node", BASELINE]
    elif mode == "cordis":
        cmd = [root / "node", "app.mjs", docs]
    else:
        cmd = [root / "doc-stack", mode, docs]
    env = {"LANG": "C.UTF-8", "PATH": "/usr/bin:/bin", "LD_LIBRARY_PATH": str(root)}
    request, expected = queries[0]
    started = time.perf_counter_ns()
    p = subprocess.Popen(cmd, cwd=root, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    try:
        response, end, _ = exchange(p, None if idle else request)
        if idle:
            assert response == b"ready\n"
        else:
            verify(response, expected)
        pids = processes(p.pid, root, mode)
        row = {"mode": mode, "first_ns": end - started, "first_kib": [memory(pid) for pid in pids]}
        if idle:
            p.stdin.write(b"end\n")
        else:
            for message, answer in queries[1:]:
                verify(exchange(p, message)[0], answer)
            for _ in range(3 if smoke else WARMUP):
                verify(exchange(p, request)[0], expected)
            clocks = [cpu_clock(pid) for pid in pids]
            blocks = []
            for _ in range(1 if smoke else BLOCKS):
                timings = []
                before = list(map(time.clock_gettime_ns, clocks))
                for _ in range(5 if smoke else CALLS):
                    raw, _, duration = exchange(p, request)
                    verify(raw, expected)
                    timings.append(duration)
                cpu = [time.clock_gettime_ns(c) - start for c, start in zip(clocks, before)]
                mem = [memory(pid) for pid in pids]
                assert pids == processes(p.pid, root, mode)
                blocks.append({"cpu_ns": cpu, "kib": mem, "ns": timings})
            row["blocks"] = blocks
        p.stdin.close()
        assert p.wait(timeout=8) == 0 and p.stdout.read() == b""
        assert all(not Path(f"/proc/{pid}").exists() for pid in pids)
        return row
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
        p.stdin.close()
        p.stdout.close()


def run(work, smoke):
    work = work.resolve(strict=True)
    docs, packages = work / "run" / "docs", work / "packages"
    manifest, replies, answers = reference(docs)
    queries = [(json.dumps({"text": word}, ensure_ascii=False).encode() + b"\n", answer)
               for word, answer in replies]
    files = artifacts(packages)
    meta = {
        "os": platform.system(), "arch": platform.machine(), "rustc": read(["rustc", "-V"]),
        "node": read([packages / "cordis" / "node", "--version"]),
        "tsc": read([os.environ["NODE"], os.environ["TSC"], "--version"]),
        "cordis": json.loads((packages / "cordis/node_modules/@deepseek-ai/cordis/package.json")
                             .read_text())["version"],
        "documents": manifest, "validation": answers, "term": TERMS[0], "artifacts": files,
        "seeds": SEEDS, "rounds": ROUNDS, "warmup": WARMUP, "blocks": BLOCKS, "calls": CALLS,
    }
    modes = (*MODES, "node-only")
    for mode in modes:
        sample = trial(packages, docs, mode, queries, smoke=True)
        print(mode, "preflight passed", round(sample["first_ns"]/1e6, 2), "ms", flush=True)
    if smoke:
        return
    rows = []
    for batch, seed in enumerate(SEEDS, 1):
        rng = random.Random(seed)
        for i in range(1, ROUNDS+1):
            order = list(modes)
            rng.shuffle(order)
            for mode in order:
                row = trial(packages, docs, mode, queries)
                rows.append({"batch": batch, "round": i, **row})
            if i % 5 == 0:
                print(f"Batch {batch}, {i}/{ROUNDS} rounds verified.", flush=True)
    assert files == artifacts(packages)
    assert (manifest, replies, answers) == reference(docs)
    return {"meta": meta, "rows": rows}


def validate(data):
    meta, rows = data["meta"], data["rows"]
    assert meta["term"] == TERMS[0] and meta["validation"][TERMS[0]]["lines"] > 0
    assert meta["validation"][TERMS[-1]]["lines"] == 0
    assert (tuple(meta["seeds"]), meta["rounds"], meta["warmup"], meta["blocks"], meta["calls"]) == (
        SEEDS, ROUNDS, WARMUP, BLOCKS, CALLS)
    files = meta["artifacts"]
    std, = [f for f in files["dylib"] if f.startswith("libstd-")]
    for asset in ("doc-stack", "libplugin_abi.so", std):
        assert files["dylib"][asset] == files["rust-worker"][asset] == files["ts-worker"][asset]
    assert files["ts-worker"]["node"] == files["cordis"]["node"]
    assert set(files["dylib"]) == {std, "doc-stack", "libplugin_abi.so", "search_docs.so"}
    assert len(files["ts-worker"]) == 5 and len(files["rust-worker"]) == 4
    assert len(files["cordis"]) == 7
    assert all(len(v["sha256"]) == 64 and v["bytes"] > 0 for fs in files.values() for v in fs.values())
    modes = (*MODES, "node-only")
    assert len(rows) == len(modes) * ROUNDS * len(SEEDS)
    for batch, seed in enumerate(SEEDS, 1):
        rng = random.Random(seed)
        for i in range(1, ROUNDS+1):
            order = list(modes)
            rng.shuffle(order)
            sample = [r for r in rows if r["batch"] == batch and r["round"] == i]
            assert [r["mode"] for r in sample] == order
    for row in rows:
        n = 1 + int(row["mode"] in WORKERS)
        assert row["first_ns"] > 0 and len(row["first_kib"]) == n
        readings = list(row["first_kib"])
        if row["mode"] != "node-only":
            assert len(row["blocks"]) == BLOCKS
            for block in row["blocks"]:
                assert len(block["cpu_ns"]) == len(block["kib"]) == n and min(block["cpu_ns"]) > 0
                assert len(block["ns"]) == CALLS and min(block["ns"]) > 0
                readings.extend(block["kib"])
        assert all(0 < m["Pss_Anon"] <= m["Pss"] <= m["Rss"] for m in readings)


def p95(values):
    return sorted(values)[math.ceil(0.95 * len(values)) - 1]


def summarize(data, batch=None):
    rows = [r for r in data["rows"] if batch is None or r["batch"] == batch]
    files = data["meta"]["artifacts"]
    summary = {}
    for mode in (*MODES, "node-only"):
        group = [r for r in rows if r["mode"] == mode]
        idle = mode == "node-only"
        assets = {"node": files["cordis"]["node"]} if idle else files[mode]
        size = sum(f["bytes"] for f in assets.values())
        runtime = assets.get("node", {}).get("bytes", 0)
        initial = [sum(p["Pss"] for p in r["first_kib"]) / 1024 for r in group]
        stats = dict(delivery_MiB=size/2**20, exclude_node_KiB=(size-runtime)/1024,
                     first_ms=statistics.median(r["first_ns"] for r in group)/1e6,
                     first_PSS_MiB=statistics.mean(initial), first_PSS_P95_MiB=p95(initial))
        summary[mode] = stats
        if idle:
            continue
        blocks = [b for row in group for b in row["blocks"]]
        timings = [t for block in blocks for t in block["ns"]]
        mem = [sum(m["Pss"] for m in b["kib"]) / 1024 for b in blocks]
        cpu = [sum(sum(b["cpu_ns"]) for b in r["blocks"]) / 1e6 for r in group]
        stats.update(calls=len(timings), median_ms=statistics.median(timings)/1e6,
                     P95_ms=p95(timings)/1e6, mean_PSS_MiB=statistics.mean(mem),
                     P95_PSS_MiB=p95(mem), mean_CPU_ms_per_1000=statistics.mean(cpu),
                     median_CPU_ms_per_1000=statistics.median(cpu))
        for i in range(len(blocks[0]["kib"])):
            label = "main" if i == 0 else "child"
            stats[label+"_PSS_MiB"] = statistics.mean(b["kib"][i]["Pss"] for b in blocks)/1024
            stats[label+"_CPU_ms_per_1000"] = sum(b["cpu_ns"][i] for b in blocks)/len(group)/1e6
    return summary


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("keep Python assertions enabled")
    parser = argparse.ArgumentParser()
    src = parser.add_mutually_exclusive_group()
    src.add_argument("--run", type=Path, help="fresh directory created by build.sh and stack/build.sh")
    src.add_argument("--input", type=Path, default=HERE / "results.json.gz")
    parser.add_argument("--smoke", action="store_true", help="only preflight the packaged applications")
    parser.add_argument("--check-source", action="store_true")
    parser.add_argument("--batch", type=int, choices=range(1, len(SEEDS)+1))
    options = parser.parse_args()
    if options.run:
        output = options.run / "stack.json"
        if output.exists() and not options.smoke:
            raise FileExistsError(output)
        results = run(options.run, options.smoke)
        if options.smoke:
            sys.exit(0)
    elif options.smoke:
        parser.error("--smoke requires --run")
    else:
        results = load_results(options.input)
    validate(results)
    if options.check_source:
        docs, _, correct = reference(HERE.parents[3] / "docs")
        assert docs == results["meta"]["documents"] and correct == results["meta"]["validation"]
    if options.run:
        with output.open("x") as f:
            json.dump(results, f, ensure_ascii=False, separators=(",", ":"))
            f.write("\n")
    print(json.dumps(summarize(results, options.batch), indent=2))
