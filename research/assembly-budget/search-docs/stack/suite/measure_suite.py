"""Run three tool plugins together. All three TypeScript plugins share one process."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import random
import statistics
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from compare import artifacts, cpu_clock, exchange, load_results, memory, processes, p95, verify
from measure import reference, read

TOOLS = ("match_skills", "search_docs", "tool_stats")
MODES = ("dylib", "cordis", "ts-worker", "mixed")
SEEDS = (3957214, 461673)
ROUNDS = 12
BLOCKS = 5
CALLS = 200
WARMUP = 80


def inputs(work, skills, write=False):
    import yaml
    docs = work / "run" / "docs"
    catalog = work / "skills.tsv"
    log = work / "latency.json"
    manifest, queries, results = reference(docs)
    table = {}
    for file in sorted(skills.glob("*/SKILL.md")):
        assert file.is_file() and not file.is_symlink()
        header = yaml.safe_load(file.read_text().split("---", 2)[1])
        name = header["name"]
        assert name == file.parent.name and name not in table
        table[name] = " ".join(header["description"].split())
    assert table
    tsv = "".join(f"{k}\t{v}\n" for k, v in table.items()).encode()
    timings = [ns for row in json.loads((HERE.parents[1] / "trials.json").read_text())["rows"]
               for ns in row["ns"]]
    assert 0 < min(timings) and max(timings) < 2**32
    payload = json.dumps(timings, separators=(",", ":")).encode()
    for file, content in ((catalog, tsv), (log, payload)):
        if write and not file.exists():
            with file.open("xb") as f:
                f.write(content)
            file.chmod(0o400)
        assert file.read_bytes() == content
    skills_expected = []
    for q in ["GitHub issues", "calendar", "audio", "missingSkill_9381"]:
        hits = [n for n, d in table.items() if all(t in (n+" "+d).lower() for t in q.lower().split())]
        skills_expected.append((q, "".join(n+"\n" for n in hits)))
    stats_expected = []
    ordered = sorted(timings)
    n = len(ordered)
    for limit in [1_000_000, 0, ordered[n//2], ordered[-1]]:
        count = sum(x > limit for x in timings)
        value = ordered[(95*n+99)//100-1]
        stats_expected.append((str(limit), f"{n},{count},{value}"))
    info = {
        "documents": manifest, "search": results, "skill_count": len(table),
        "skill_catalog_sha256": hashlib.sha256(tsv).hexdigest(),
        "record_count": n, "timings_sha256": hashlib.sha256(payload).hexdigest(),
        "matches": skills_expected[0][1].splitlines(), "stats": stats_expected[0][1],
    }
    cases = dict(match_skills=skills_expected, search_docs=queries, tool_stats=stats_expected)
    def encode(name, text):
        return json.dumps(dict(name=name, text=text), ensure_ascii=False).encode()+b"\n"
    frames = {name: [(encode(name,q), answer) for q, answer in tests] for name, tests in cases.items()}
    return [docs, catalog, log], frames, info


def exercise(p, pids, folder, cases, mode, order, smoke):
    for name in TOOLS:
        for msg, reply in cases[name]:
            verify(exchange(p, msg)[0], reply)
    for _ in range(2 if smoke else WARMUP):
        for name in TOOLS:
            msg, reply = cases[name][0]
            verify(exchange(p, msg)[0], reply)
    clocks = [cpu_clock(pid) for pid in pids]
    blocks = []
    for _ in range(1 if smoke else BLOCKS):
        for name in order:
            msg, reply = cases[name][0]
            durations = []
            before = list(map(time.clock_gettime_ns, clocks))
            for _ in range(3 if smoke else CALLS):
                line, _, duration = exchange(p, msg)
                verify(line, reply)
                durations.append(duration)
            cpu = [time.clock_gettime_ns(c) - begin for c, begin in zip(clocks, before)]
            mem = [memory(pid) for pid in pids]
            assert processes(p.pid, folder, mode) == pids
            blocks.append({"name": name, "cpu": cpu, "kib": mem, "ns": durations})
    return blocks


def trial(work, paths, cases, mode, order, smoke):
    folder = work / "suite" / mode
    cmd = [folder / "node", "app.mjs"] if mode == "cordis" else [folder / "doc-stack", mode]
    env = {"LANG": "C.UTF-8", "PATH": "/usr/bin:/bin", "LD_LIBRARY_PATH": str(folder)}
    first, expected = cases["search_docs"][0]
    start = time.perf_counter_ns()
    p = subprocess.Popen([*cmd, *paths], cwd=folder, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    try:
        raw, end, _ = exchange(p, first)
        verify(raw, expected)
        pids = processes(p.pid, folder, mode)
        row = {"mode": mode, "first_ns": end-start, "first_kib": [memory(pid) for pid in pids]}
        row["blocks"] = exercise(p, pids, folder, cases, mode, order, smoke)
        if mode == "mixed":
            response, _, delay = exchange(p, b'{"name":"replace_skill"}\n')
            verify(response, "replaced")
            assert processes(p.pid, folder, "dylib") == [p.pid]
            assert not Path(f"/proc/{pids[1]}").exists()
            row["replace_ns"] = delay
            row["after"] = exercise(p, [p.pid], folder, cases, "dylib", order, smoke)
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


def schedule():
    for batch, seed in enumerate(SEEDS, 1):
        rng = random.Random(seed)
        for i in range(1, ROUNDS+1):
            modes, order = list(MODES), list(TOOLS)
            rng.shuffle(modes)
            rng.shuffle(order)
            for mode in modes:
                yield batch, i, mode, order


def run(work, skills, smoke):
    paths, cases, info = inputs(work, skills, write=True)
    files = artifacts(work/"suite", MODES)
    meta = {
        "os": platform.system(), "arch": platform.machine(), "rustc": read(["rustc", "-V"]),
        "node": read([work / "suite" / "cordis" / "node", "--version"]),
        "tsc": read([os.environ["NODE"], os.environ["TSC"], "--version"]),
        "cordis": json.loads((work / "suite/cordis/node_modules/@deepseek-ai/cordis/package.json")
                             .read_text())["version"],
        "inputs": info, "artifacts": files,
        "seeds": SEEDS, "rounds": ROUNDS, "warmup": WARMUP, "blocks": BLOCKS, "calls": CALLS,
    }
    for mode in MODES:
        sample = trial(work, paths, cases, mode, TOOLS, True)
        print(mode, "preflight passed", len(sample["first_kib"]), "process(es)", flush=True)
    if smoke:
        return
    rows = []
    for batch, i, mode, order in schedule():
        row = trial(work, paths, cases, mode, order, False)
        rows.append(dict(batch=batch, round=i, **row))
        if len(rows) % (3 * len(MODES)) == 0:
            print(f"Batch {batch}, {i}/{ROUNDS} rounds verified.", flush=True)
    assert files == artifacts(work/"suite", MODES)
    assert (paths, cases, info) == inputs(work, skills)
    return dict(meta=meta, rows=rows)


def validate(data):
    meta, rows = data["meta"], data["rows"]
    assert (tuple(meta["seeds"]), meta["rounds"], meta["warmup"], meta["blocks"], meta["calls"]) == (
        SEEDS, ROUNDS, WARMUP, BLOCKS, CALLS)
    files = meta["artifacts"]
    std, = [f for f in files["dylib"] if f.startswith("libstd-")]
    for asset in ("doc-stack", "libplugin_abi.so", std):
        assert files["dylib"][asset] == files["ts-worker"][asset]
    for asset in ("doc-stack", "libplugin_abi.so", std, "search_docs.so", "tool_stats.so"):
        assert files["dylib"][asset] == files["mixed"][asset]
    for asset in ("node", "match_skills.mjs", "worker.mjs"):
        assert files["mixed"][asset] == files["ts-worker"][asset]
    assert "match_skills.so" not in files["mixed"] and len(files["mixed"]) == 9
    for asset in ("node", "plugins.mjs", "search.mjs", "tool_stats.mjs", "match_skills.mjs"):
        assert files["cordis"][asset] == files["ts-worker"][asset]
    assert set(files["dylib"]) == {std, "doc-stack", "libplugin_abi.so", *(f"{t}.so" for t in TOOLS)}
    assert len(files["ts-worker"]) == 9 and len(files["cordis"]) == 10
    assert all(len(v["sha256"]) == 64 and v["bytes"] > 0 for fs in files.values() for v in fs.values())
    assert len(rows) == len(MODES) * ROUNDS * len(SEEDS)
    for row, (batch, i, mode, order) in zip(rows, schedule(), strict=True):
        assert (row["batch"], row["round"], row["mode"]) == (batch, i, mode)
        n = 1 + int(mode in ("ts-worker", "mixed"))
        assert row["first_ns"] > 0 and len(row["first_kib"]) == n
        readings = list(row["first_kib"])
        assert [b["name"] for b in row["blocks"]] == order * BLOCKS
        for block in row["blocks"]:
            assert len(block["cpu"]) == len(block["kib"]) == n
            assert block["cpu"][0] > 0
            # The mixed worker only receives skill requests. A sleeping child
            # can consume zero CPU while the two native tools run in Rust.
            if mode == "mixed" and block["name"] != "match_skills":
                assert block["cpu"][1] >= 0
            else:
                assert min(block["cpu"]) > 0
            assert len(block["ns"]) == CALLS and min(block["ns"]) > 0
            readings.extend(block["kib"])
        if mode == "mixed":
            assert row["replace_ns"] > 0
            assert [b["name"] for b in row["after"]] == order * BLOCKS
            for block in row["after"]:
                assert len(block["cpu"]) == len(block["kib"]) == 1 and block["cpu"][0] > 0
                assert len(block["ns"]) == CALLS and min(block["ns"]) > 0
                readings.extend(block["kib"])
        assert all(0 < m["Pss_Anon"] <= m["Pss"] <= m["Rss"] for m in readings)


def summarize(data, batch=None):
    rows = [r for r in data["rows"] if batch is None or r["batch"] == batch]
    files = data["meta"]["artifacts"]
    summary = {}
    for mode in MODES:
        group = [r for r in rows if r["mode"] == mode]
        assets = files[mode]
        size = sum(f["bytes"] for f in assets.values())
        runtime = assets.get("node", {}).get("bytes", 0)
        blocks = [b for row in group for b in row["blocks"]]
        n = len(group)
        mem = [sum(p["Pss"] for p in b["kib"])/1024 for b in blocks]
        stats = dict(delivery_MiB=size/2**20, exclude_node_KiB=(size-runtime)/1024,
                     first_ms=statistics.median(r["first_ns"] for r in group)/1e6,
                     first_P95_ms=p95([r["first_ns"] for r in group])/1e6,
                     mean_PSS_MiB=statistics.mean(mem), P95_PSS_MiB=p95(mem),
                     mean_CPU_ms_per_3000=sum(sum(b["cpu"]) for b in blocks)/n/1e6)
        summary[mode] = stats
        if mode == "mixed":
            after = [b for r in group for b in r["after"]]
            stats["after_PSS_MiB"] = statistics.mean(b["kib"][0]["Pss"] for b in after)/1024
            stats["released_MiB"] = stats["mean_PSS_MiB"] - stats["after_PSS_MiB"]
            stats["after_CPU_ms_per_3000"] = sum(b["cpu"][0] for b in after)/n/1e6
            stats["replacements"] = n
            stats["min_released_MiB"] = min(
                statistics.mean(sum(p["Pss"] for p in b["kib"]) for b in r["blocks"])/1024
                - statistics.mean(b["kib"][0]["Pss"] for b in r["after"])/1024 for r in group)
        for i in range(len(blocks[0]["kib"])):
            key = "main" if i == 0 else "child"
            stats[key+"_PSS_MiB"] = statistics.mean(b["kib"][i]["Pss"] for b in blocks)/1024
            stats[key+"_CPU_ms_per_3000"] = sum(b["cpu"][i] for b in blocks)/n/1e6
        for tool in TOOLS:
            selected = [b for b in blocks if b["name"] == tool]
            times = [v for b in selected for v in b["ns"]]
            assert len(times) == 1000*n
            stats[tool] = dict(calls=len(times), median_ms=statistics.median(times)/1e6,
                               P95_ms=p95(times)/1e6,
                               mean_CPU_ms_per_1000=sum(sum(b["cpu"]) for b in selected)/n/1e6)
        assert math.isclose(sum(stats[t]["mean_CPU_ms_per_1000"] for t in TOOLS),
                            stats["mean_CPU_ms_per_3000"])
    return summary


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("keep Python assertions enabled")
    parser = argparse.ArgumentParser()
    src = parser.add_mutually_exclusive_group()
    src.add_argument("--run", type=Path, help="dedicated build directory")
    src.add_argument("--input", type=Path, default=HERE / "results.json.gz")
    parser.add_argument("--smoke", action="store_true", help="only preflight the packaged applications")
    parser.add_argument("--skills", type=Path, help="OpenClaw skills directory")
    parser.add_argument("--batch", type=int, choices=range(1, len(SEEDS)+1))
    args = parser.parse_args()
    if args.run:
        if not args.skills:
            parser.error("--run requires --skills")
        output = args.run / "suite.json"
        if output.exists() and not args.smoke:
            raise FileExistsError(output)
        results = run(args.run.resolve(strict=True), args.skills.resolve(strict=True), args.smoke)
        if args.smoke:
            sys.exit(0)
    elif args.smoke or args.skills:
        parser.error("--smoke and --skills require --run")
    else:
        results = load_results(args.input)
    validate(results)
    if args.run:
        with output.open("x") as f:
            json.dump(results, f, ensure_ascii=False, separators=(",", ":"))
            f.write("\n")
    print(json.dumps(summarize(results, args.batch), indent=2))
