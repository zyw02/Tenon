"""Alternate identical public SDK clients between two local kernel snapshots."""
from __future__ import annotations

import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
from statistics import median
import subprocess
import tempfile
import sys

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
LABELS = ("before", "after")
SEED = 1222


def build(work: Path, name: str, root: Path, env: dict) -> None:
    # Copy only the driver. Do not modify either kernel's source tree.
    p = work / name
    p.mkdir()
    shutil.copytree(HERE / "src", p / "src")
    shutil.copy(HERE / "Cargo.lock", p)
    deps = (HERE / "Cargo.toml").read_text().replace('"../../../sdk"', json.dumps(str(root / "sdk")))
    (p / "Cargo.toml").write_text(deps)
    target = work / "build"
    subprocess.run(["cargo", "build", "--locked", "--offline", "--release",
                    "--manifest-path", str(p / "Cargo.toml")], check=True,
                   env={**env, "CARGO_TARGET_DIR": str(target)})
    shutil.copy(target / "release/shared-services", work / f"{name}-real")
    lib = p / "libaios_kernel.rlib"
    flags = ["rustc", "--edition=2024", "-C", "opt-level=3"]
    subprocess.run([*flags, "--crate-name", "aios_kernel", "--crate-type", "rlib",
                    "--cfg", 'feature="ctx"', "--cfg", 'feature="scheduling"',
                    "--cfg", 'feature="contract-metadata"', str(root / "src/lib.rs"),
                    "-o", str(lib)], env=env, check=True)
    subprocess.run([*flags, "--extern", f"aios_kernel={lib}", str(HERE.parent / "managed_calls.rs"),
                    "-o", str(work / f"{name}-probe")], env=env, check=True)


def digest(file: Path) -> str:
    return hashlib.sha256(file.read_bytes()).hexdigest()


def write_table(path: Path, rows: list[dict]) -> None:
    with path.open("w", newline="") as f:
        out = csv.DictWriter(f, fieldnames=list(rows[0]))
        out.writeheader()
        out.writerows(rows)


def gains(pairs: list[tuple]) -> tuple[float, float, float]:
    # Resample *pairs*, never individual requests inside the same burst.
    def change(items):
        before, after = zip(*items)
        return 100.0 * (1.0 - median(after) / median(before))
    rng = random.Random(SEED)
    dist = sorted(change(rng.choices(pairs, k=len(pairs))) for _ in range(2000))
    return change(pairs), dist[49], dist[1949]


def summarize(data: list[dict], out: Path) -> None:
    by_case = {}
    for rec in data:
        tag = (rec["mode"], rec["tasks"], rec["replicas"], rec["entry_queue"])
        by_case.setdefault(tag, {}).setdefault(rec["pair"], {})[rec["variant"]] = rec
    rows = []
    for (mode, tasks, replicas, entry_queue), pairs in by_case.items():
        name = dict(mode=mode, tasks=tasks, replicas=replicas, entry_queue=entry_queue,
                    pairs=len(pairs))
        for pair in pairs.values():
            assert set(pair) == set(LABELS)
            for key in ("mode", "tasks", "entry_queue", "workers", "blocking_limit",
                        "slots", "replicas", "queue", "reads", "ok", "calls",
                        "queue_full", "remaining", "recovery_checked"):
                assert pair["before"][key] == pair["after"][key], (name, key)
        for label in LABELS:
            s = [v[label] for v in pairs.values()]
            assert all(r["remaining"] == 0 and r["ok"] + r["queue_full"] == tasks for r in s)
            assert all(r["recovery_checked"] == (mode == "overload") for r in s)
            row = dict(**name, variant=label)
            for metric in ("p50_ns", "p95_ns", "p99_ns", "last_ns", "cpu_ns",
                           "titles_p95_ns", "search_p95_ns", "slowest_rejection_ns"):
                row[metric.replace("_ns", "_ms")] = median(r[metric] for r in s) / 1e6
            for metric in ("idle_rss_kib", "waiting_rss_kib", "peak_rss_kib"):
                row[metric.replace("_kib", "_mib")] = median(r[metric] for r in s) / 1024
            for metric in ("ok", "calls", "queue_full", "live_threads", "peak_running", "peak_queued"):
                row[metric] = median(r[metric] for r in s)
            row["burst_tasks_per_sec"] = (tasks * 1000 / row["last_ms"]) if mode != "overload" else ""
            row["p95_reduction_pct"], row["low95"], row["high95"] = ("", "", "")
            if label == "after":
                row["p95_reduction_pct"], row["low95"], row["high95"] = gains([
                    (p["before"]["p95_ns"], p["after"]["p95_ns"]) for p in pairs.values()
                ])
            rows.append(row)
    write_table(out / "summary.csv", rows)


STEADY_GROUPS = (("serial", 1), ("cache", 1), ("keyed", 8), ("file", 8))


def sustained(bins: Path, out: Path, rounds: int) -> None:
    # Closed clients, restored to a fresh process per variant. Reuse each
    # plugin activation, service binding and route throughout that run.
    records = []
    with (out / "steady.jsonl").open("w") as f:
        for i in range(rounds):
            order = list(enumerate(STEADY_GROUPS))
            random.Random(SEED + i).shuffle(order)
            for j, (mode, replicas) in order:
                labels = LABELS if (i + j) % 2 == 0 else LABELS[::-1]
                for pos, label in enumerate(labels):
                    cmd = [bins / f"{label}-real", "steady-" + mode, "1000", str(replicas), "--queue-ingress"]
                    rec = json.loads(subprocess.check_output(cmd, timeout=50))
                    assert (rec["ok"], rec["calls"], rec["remaining"]) == (64000, 256000, 0)
                    rec.update(variant=label, pair=i, position=pos)
                    records.append(rec)
                    print(json.dumps(rec), file=f, flush=True)
            print(f"steady {i + 1}/{rounds}", flush=True)
    summarize_sustained(records, out, rounds)


def summarize_sustained(records: list[dict], out: Path, rounds: int) -> None:
    rows = []
    for mode, _ in STEADY_GROUPS:
        matched = [r for r in records if r["mode"] == mode]
        samples = {
            v: sorted((r for r in matched if r["variant"] == v), key=lambda r: r["pair"])
            for v in LABELS
        }
        for label in LABELS:
            assert [r["pair"] for r in samples[label]] == list(range(rounds))
        for label in LABELS:
            group = samples[label]
            row = dict(mode=mode, variant=label, pairs=rounds)
            for key in ("requests_per_second", "p50_ns", "p95_ns", "p99_ns", "wall_ns", "cpu_ns",
                        "titles_p95_ns", "search_p95_ns", "peak_rss_kib", "peak_running", "peak_queued"):
                row[key] = median(r[key] for r in group)
            for metric in ("p95_ns", "wall_ns"):
                gain, low, high = gains([(x[metric], y[metric]) for x, y in zip(*[samples[v] for v in LABELS])])
                row[metric + "_reduction_pct"] = gain
                row[metric + "_low95"] = low
                row[metric + "_high95"] = high
            rows.append(row)
    write_table(out / "steady-summary.csv", rows)


def idle(bins: Path, out: Path) -> None:
    sys.path.insert(0, str(HERE.parent))
    import footprint
    values = []
    sizes = {}
    with tempfile.TemporaryDirectory(prefix="aios-size-") as d:
        path = Path(d)
        for k in ("probe", "real"):
            for label in LABELS:
                file = bins / f"{label}-{k}"
                stripped = path / "release"
                subprocess.run(["strip", "--strip-all", "-o", str(stripped), str(file)], check=True)
                sizes[file.name] = {"bytes": file.stat().st_size,
                                    "stripped_bytes": stripped.stat().st_size}
        for i in range(40):
            for label in LABELS if i % 2 == 0 else LABELS[::-1]:
                row = footprint.sample(bins / f"{label}-probe", True, path)
                assert row["threads"] == 1
                values.append(dict(pair=i, variant=label, **row))
    write_table(out / "idle.csv", values)
    (out / "sizes.json").write_text(json.dumps(sizes, indent=2) + "\n")


def burst_cases() -> list[tuple]:
    # The primary comparison exercises queueable upstream and downstream
    # plugins. An ingress with no wait budget is an independent control.
    cases = [(mode, size, count, True)
             for mode, count in (("serial", 1), ("cache", 1), ("file", 8), ("keyed", 8))
             for size in (1, 1000, 2000, 4000, 8192)]
    cases += [(mode, size, count, True)
              for mode, count in (("skew", 1), ("overload", 8))
              for size in (1000, 2000)]
    cases += [(mode, 1000, count, False) for mode, count in (("serial", 1), ("file", 8))]
    return cases


def trials(bins: Path, out: Path, rounds: int, micro_rounds: int, steady_rounds: int) -> None:
    names = [f"{name}-{kind}" for kind in ("real", "probe") for name in LABELS]
    meta = {
        "seed": SEED, "rounds": rounds, "micro_rounds": micro_rounds, "steady_rounds": steady_rounds,
        "compiler": subprocess.check_output(["rustc", "-Vv"], text=True),
        "cpus": sorted(os.sched_getaffinity(0)),
        "ram": Path("/proc/meminfo").read_text().splitlines()[0],
        "binaries": {name: digest(bins/name) for name in names},
        "drivers": {p.name: digest(p) for p in (HERE / "src/benchmark.rs", HERE / "src/sustain.rs", HERE.parent / "managed_calls.rs",
                                               HERE / "Cargo.toml", HERE / "Cargo.lock", HERE.parent / "footprint.py", Path(__file__))},
    }
    (out / "conditions.json").write_text(json.dumps(meta, indent=2) + "\n")
    idle(bins, out)
    cases = burst_cases()
    rng = random.Random(SEED)
    data = []
    with (out / "requests.jsonl").open("w") as f:
        for i in range(-1, rounds):
            schedule = list(enumerate(cases))
            rng.shuffle(schedule)
            for index, (mode, tasks, count, wait) in schedule:
                for pos, label in enumerate(LABELS if (i + index) % 2 == 0 else LABELS[::-1]):
                    cmd = [bins/f"{label}-real", mode, str(tasks), str(count)]
                    if wait:
                        cmd.append("--queue-ingress")
                    rec = json.loads(subprocess.check_output(cmd, timeout=45))
                    if i >= 0:
                        rec.update(variant=label, pair=i, position=pos)
                        data.append(rec)
                        print(json.dumps(rec), file=f, flush=True)
            print(f"SDK {i+1}/{rounds}", flush=True)
    summarize(data, out)
    raw = []
    for i in range(-1, micro_rounds):
        for pos, label in enumerate(LABELS if i % 2 == 0 else LABELS[::-1]):
            buf = subprocess.check_output([bins / f"{label}-probe", "16"], text=True, timeout=45)
            if i < 0:
                continue
            for row in csv.DictReader(buf.splitlines()):
                raw.append(dict(variant=label, pair=i, position=pos, **row))
    write_table(out / "probes.csv", raw)
    summarize_probes(raw, out)
    if steady_rounds:
        sustained(bins, out, steady_rounds)


def summarize_probes(raw: list[dict], out: Path) -> None:
    probes = []
    for op in sorted(set(r["operation"] for r in raw)):
        vals = {v: median(int(r["total_ns_or_bytes"])/int(r["count"]) for r in raw
                          if r["operation"] == op and r["variant"] == v) for v in LABELS}
        probes.append(dict(operation=op, unit="bytes" if op.endswith("bytes") else "ns",
                           **vals, reduction_pct=(1-vals["after"]/vals["before"])*100))
    write_table(out / "probe-summary.csv", probes)


def verify(out: Path) -> None:
    """Check complete pairs and recalculate every published aggregate offline."""
    with (out / "conditions.json").open() as f:
        meta = json.load(f)
    assert len(meta["binaries"]) == 4 and all(
        meta["binaries"]["before-" + kind] != meta["binaries"]["after-" + kind]
        for kind in ("real", "probe")
    )
    rounds, micro, steady = (meta[k] for k in ("rounds", "micro_rounds", "steady_rounds"))
    assert min(rounds, micro) >= 1 and steady >= 0
    with (out / "requests.jsonl").open() as f:
        runs = [json.loads(line) for line in f]
    with (out / "probes.csv").open() as f:
        raw = list(csv.DictReader(f))
    operations = {r["operation"] for r in raw}
    assert len(operations) == 18
    assert len(raw) == len(operations) * 2 * micro
    assert {(r["operation"], int(r["pair"]), r["variant"]) for r in raw} == {
        (op, pair, label) for op in operations for pair in range(micro) for label in LABELS
    }
    assert all(int(r["count"]) > 0 and int(r["total_ns_or_bytes"]) > 0 for r in raw)
    with (out / "idle.csv").open() as f:
        idle_samples = list(csv.DictReader(f))
    assert len(idle_samples) == 80
    assert {(int(r["pair"]), r["variant"]) for r in idle_samples} == {
        (i, label) for i in range(40) for label in LABELS
    }
    assert all(int(r["threads"]) == 1 and int(r["rss_kib"]) >= int(r["pss_kib"]) > 0
               for r in idle_samples)
    sizes = json.loads((out / "sizes.json").read_text())
    assert sizes.keys() == meta["binaries"].keys()
    assert all(row["bytes"] >= row["stripped_bytes"] > 0 for row in sizes.values())
    groups = burst_cases()
    assert len(runs) == 2 * rounds * len(groups)
    seen = set()
    for r in runs:
        mode, tasks = r["mode"], r["tasks"]
        idx = groups.index((mode, tasks, r["replicas"], r["entry_queue"]))
        key = (idx, r["pair"], r["variant"])
        assert key not in seen and 0 <= r["pair"] < rounds and r["position"] in (0, 1)
        assert LABELS[(idx + r["pair"] + r["position"]) % 2] == r["variant"]
        seen.add(key)
        assert r["slots"] == (1 if mode in ("serial", "skew") else 8)
        assert r["queue"] == (64 if mode == "overload" else 8192)
        assert r["reads"] == (1 if mode == "overload" else 4)
        assert r["ok"] == (72 if mode == "overload" else tasks)
        assert r["ok"] == r["titles_ok"] + r["search_ok"]
        assert r["calls"] == sum(r["hits"]) == r["ok"] * r["reads"]
        assert r["peak_queued_bytes"] <= 128 * r["queue"]
        assert r["peak_queued"] <= r["queue"]
        if mode == "overload":
            assert (r["peak_running"], r["peak_queued"]) == (8, 64)
        else:
            assert r["search_ok"] == tasks // (100 if mode == "skew" else 2)
        assert r["p99_ns"] <= r["last_ns"]
    long_runs = []
    if steady:
        with (out / "steady.jsonl").open() as f:
            long_runs = [json.loads(line) for line in f]
        assert len(long_runs) == 2 * steady * len(STEADY_GROUPS)
        for r in long_runs:
            idx = STEADY_GROUPS.index((r["mode"], r["replicas"]))
            assert r["position"] in (0, 1)
            assert LABELS[(idx + r["pair"] + r["position"]) % 2] == r["variant"]
            assert (r["clients"], r["warmup_per_client"]) == (1000, 4)
            assert r["slots"] == (1 if r["mode"] == "serial" else 8)
            assert (r["ok"], r["calls"], r["remaining"]) == (64000, 256000, 0)
            assert r["calls"] == sum(r["hits"]) and r["peak_queued"] <= 8192
            assert abs(r["requests_per_second"] * r["wall_ns"] / 1e9 - r["ok"]) < 1e-6
    for r in runs + long_runs:
        assert (r["workers"], r["blocking_limit"]) == (4, 2)
        assert 0 < r["peak_running"] <= r["slots"] and len(r["hits"]) == r["replicas"]
        assert 0 < r["p50_ns"] <= r["p95_ns"] <= r["p99_ns"]
        assert r["peak_rss_kib"] > 0
    with tempfile.TemporaryDirectory() as d:
        root = Path(d)
        summarize(runs, root)
        summarize_probes(raw, root)
        if steady:
            summarize_sustained(long_runs, root, steady)
        for table in root.iterdir():
            assert table.read_bytes() == (out / table.name).read_bytes(), table.name
    print(f"Verified {len(runs)} bursts, {len(long_runs)} sustained runs, "
          f"{len(raw)} probes and {len(idle_samples)} idle samples.")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    src = parser.add_mutually_exclusive_group(required=True)
    src.add_argument("--verify", action="store_true", help="validate raw data and reproduce summaries")
    src.add_argument("--before-root", type=Path)
    src.add_argument("--bins", type=Path, help="prebuilt before/after-real and before/after-probe")
    parser.add_argument("--after-root", type=Path, default=ROOT)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=24)
    parser.add_argument("--micro-rounds", type=int, default=18)
    parser.add_argument("--steady-rounds", type=int, default=12)
    args = parser.parse_args()
    if not __debug__:
        parser.error("run Python with assertions enabled")
    if args.verify:
        verify(args.out)
        return
    if min(args.rounds, args.micro_rounds) < 1 or args.steady_rounds < 0:
        parser.error("positive sample counts required")
    args.out.mkdir(parents=True, exist_ok=False)
    os.environ.setdefault("RUSTUP_TOOLCHAIN", "1.98.1")
    with tempfile.TemporaryDirectory(prefix="aios-runs-") as d:
        bins = Path(d) if args.bins is None else args.bins.resolve()
        if args.bins is None:
            for label, root in zip(LABELS, (args.before_root, args.after_root)):
                build(bins, label, root.resolve(), os.environ.copy())
        trials(bins, args.out, args.rounds, args.micro_rounds, args.steady_rounds)
    verify(args.out)


if __name__ == "__main__":
    main()
