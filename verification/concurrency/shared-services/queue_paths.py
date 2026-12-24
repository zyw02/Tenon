"""Paired probes for cancellation, mixed job classes and fixed serial replicas.

Use the *same* queue_paths.rs and shared-services clients for both kernels.
The queue driver asserts accounting and order before printing each result.
Its timed operations are not end-to-end request latencies.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import random
from statistics import median
import subprocess
import tempfile

import compare

HERE = Path(__file__).resolve().parent
DRIVER = HERE.parent / "queue_paths.rs"
DEPTHS = (1000, 2000, 8192)
BURSTS = (1, 1000, 2000, 4000, 8192)
PROBES = ("hot-key", "many-keys", "one-source", "many-sources", "mixed")
CASES = [(name, n) for name in PROBES for n in DEPTHS]
CASES += [("burst-cache", n) for n in BURSTS] + [("steady-cache", n) for n in DEPTHS[:2]]
NAMES = [f"{side}-{kind}" for side in compare.LABELS for kind in ("real", "queue")]


def sources():
    files = [DRIVER, Path(__file__), HERE / "compare.py", HERE / "Cargo.toml",
             HERE / "Cargo.lock", *sorted((HERE / "src").rglob("*.rs"))]
    return {str(p.relative_to(HERE.parent)): compare.digest(p) for p in files}


def sample(bins: Path, label: str, name: str, depth: int) -> dict:
    if name not in PROBES:
        cmd = [bins / f"{label}-real", name.removeprefix("burst-"), str(depth), "8",
               "--queue-ingress"]
        return json.loads(subprocess.check_output(cmd, timeout=60))
    cmd = [bins / f"{label}-queue", name, str(depth)]
    row = subprocess.check_output(cmd, timeout=90, text=True).strip().split(",")
    assert row[:2] == [name, str(depth)]
    keys = ("enqueue_ns", "cancel_ns", "independent_ns", "cancelled",
            "start_rss_kib", "queued_rss_kib", "end_rss_kib")
    result = dict(zip(keys, map(int, row[2:]), strict=True))
    result["extra_rss_kib"] = result["queued_rss_kib"] - result["start_rss_kib"]
    return result


def validate(name: str, depth: int, row: dict) -> list[str]:
    if name in PROBES:
        assert row["enqueue_ns"] > 0 and row["cancel_ns"] > 0
        assert row["cancelled"] == (depth if name in ("hot-key", "many-keys")
                                     else depth - (depth + 7) // 8)
        assert (row["independent_ns"] > 0) == (name == "mixed")
        for key in ("start_rss_kib", "queued_rss_kib", "end_rss_kib"):
            assert row[key] > 0
        assert row["extra_rss_kib"] == row["queued_rss_kib"] - row["start_rss_kib"]
        return ["enqueue_ns", "cancel_ns", "extra_rss_kib", "queued_rss_kib",
                "end_rss_kib"] + (["independent_ns"] if name == "mixed" else [])
    steady = name == "steady-cache"
    total = 64_000 if steady else depth
    assert (row["mode"], row["workers"], row["blocking_limit"]) == ("cache", 4, 2)
    assert row["replicas"] == row["slots"] == len(row["hits"]) == 8
    assert (row["ok"], row["calls"], row["remaining"]) == (total, 4 * total, 0)
    assert sum(row["hits"]) == row["calls"]
    assert 0 < row["peak_running"] <= 8 and 0 <= row["peak_queued"] <= 8192
    assert 0 < row["p50_ns"] <= row["p95_ns"] <= row["p99_ns"]
    if steady:
        assert (row["clients"], row["warmup_per_client"]) == (depth, 4)
        assert abs(row["requests_per_second"] * row["wall_ns"] / 1e9 - total) < 1e-6
    else:
        assert (row["tasks"], row["queue_full"], row["entry_queue"]) == (depth, 0, True)
        assert (row["titles_ok"], row["search_ok"]) == ((depth + 1) // 2, depth // 2)
        assert row["p99_ns"] <= row["last_ns"]
    return ["p50_ns", "p95_ns", "p99_ns", "titles_p95_ns", "search_p95_ns",
            "cpu_ns", "peak_rss_kib"] + (["wall_ns", "requests_per_second"] if steady
                                         else ["last_ns"])


def summary(out: Path, bins: Path | None = None) -> list[dict]:
    meta = json.loads((out / "conditions.json").read_text())
    assert meta["drivers"] == sources()
    assert sorted(meta["binaries"]) == sorted(NAMES)
    if bins:
        assert meta["binaries"] == {name: compare.digest(bins / name) for name in NAMES}
    rounds = meta["rounds"]
    assert rounds > 0 and meta["seed"] == compare.SEED
    seen = {}
    metrics = {}
    with (out / "paths.jsonl").open() as f:
        for line in f:
            s = json.loads(line)
            case = s["case"], s["n"]
            pair, pos = s["pair"], s["position"]
            assert pos in (0, 1) and 0 <= pair < rounds
            label = compare.LABELS[(pair + CASES.index(case) + pos) % 2]
            assert label == s["variant"] and (case, pair, label) not in seen
            seen[case, pair, label] = s["sample"]
            metrics[case] = validate(*case, s["sample"])
    assert len(seen) == 2 * rounds * len(CASES)
    rows = []
    for case in CASES:
        for key in metrics[case]:
            pairs = [tuple(seen[case, i, label][key] for label in compare.LABELS)
                     for i in range(rounds)]
            a, b = map(median, zip(*pairs))
            # RSS sampled before and after a queue can be flat or even shrink.
            gain, lo, hi = ("", "", "")
            if min(x for x, y in pairs) > 0:
                gain, lo, hi = compare.gains(pairs)
            if key == "requests_per_second":
                gain, lo, hi = -gain, -hi, -lo
            rows.append(dict(case=case[0], n=case[1], pairs=rounds, metric=key,
                             before=a, after=b, improvement_pct=gain, low95=lo, high95=hi))
    return rows


def run(bins: Path, out: Path, rounds: int) -> None:
    out.mkdir(parents=True, exist_ok=False)
    meta = dict(drivers=sources(), binaries={p: compare.digest(bins / p) for p in NAMES},
                seed=compare.SEED, rounds=rounds, cpus=sorted(os.sched_getaffinity(0)),
                compiler=subprocess.check_output(["rustc", "-Vv"], text=True),
                ram=Path("/proc/meminfo").read_text().splitlines()[0])
    (out / "conditions.json").write_text(json.dumps(meta, indent=2) + "\n")
    rng = random.Random(compare.SEED)
    with (out / "paths.jsonl").open("w") as f:
        for pair in range(rounds):
            cases = list(enumerate(CASES))
            rng.shuffle(cases)
            for i, (name, n) in cases:
                order = compare.LABELS if (pair + i) % 2 == 0 else compare.LABELS[::-1]
                for pos, label in enumerate(order):
                    result = sample(bins, label, name, n)
                    validate(name, n, result)
                    row = dict(pair=pair, position=pos, variant=label, case=name, n=n, sample=result)
                    print(json.dumps(row), file=f, flush=True)
            print(f"queues and replicas {pair + 1}/{rounds}", flush=True)
    compare.write_table(out / "paths-summary.csv", summary(out, bins))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    src = parser.add_mutually_exclusive_group(required=True)
    src.add_argument("--verify", action="store_true")
    src.add_argument("--bins", type=Path)
    src.add_argument("--before-root", type=Path)
    parser.add_argument("--after-root", type=Path, default=compare.ROOT)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=16)
    args = parser.parse_args()
    if not __debug__ or args.rounds < 1:
        parser.error("positive rounds and Python assertions required")
    if not args.verify:
        os.environ.setdefault("RUSTUP_TOOLCHAIN", "1.98.1")
        with tempfile.TemporaryDirectory(prefix="aios-queues-") as d:
            bins = args.bins.resolve() if args.bins else Path(d)
            if not args.bins:
                for side, root in zip(compare.LABELS, [args.before_root, args.after_root]):
                    compare.build(bins, side, root.resolve(), os.environ.copy())
                    lib = bins / side / "libaios_kernel.rlib"
                    subprocess.run(["rustc", "--edition=2024", "-C", "opt-level=3", "--extern",
                                    f"aios_kernel={lib}", DRIVER, "-o", bins / f"{side}-queue"],
                                   check=True)
            run(bins, args.out, args.rounds)
    with tempfile.TemporaryDirectory() as d:
        table = Path(d) / "paths-summary.csv"
        compare.write_table(table, summary(args.out))
        assert table.read_bytes() == (args.out / table.name).read_bytes()
    print(f"Verified {len((args.out / 'paths.jsonl').read_text().splitlines())} queue and replica probes.")


if __name__ == "__main__":
    main()
