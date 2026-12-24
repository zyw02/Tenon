"""Cross-check the stored audit data; export non-sensitive rows for the design page."""
import argparse
import csv
import json
from math import isfinite
from pathlib import Path
from statistics import median

CASES = {
    "bare": "纯底座",
    "rust-empty": "底座及 Rust 动态库加载能力",
    "worker-empty": "底座及子进程适配器（未启动子进程）",
    "rust": "Rust 常驻子进程",
    "node": "TypeScript 编译为 JavaScript，运行于 Node.js 子进程",
    "rust-lib": "Rust 动态库，专用执行线程",
    "wasmi-thread": "Wasm 解释执行，Wasmi 专用线程",
    "wasmtime-thread": "Wasm 预编译，Wasmtime 专用线程",
    "wasmi": "Wasm 解释执行，Wasmi 调用线程",
    "wasmtime": "Wasm 预编译，Wasmtime 调用线程",
}
EMPTY = {"bare", "rust-empty", "worker-empty"}
DATA = Path(__file__).resolve().parent / "results"
METRICS = [
    ("start_us", 1000, "启动至就绪（毫秒）"),
    ("ready_pss", 1024, "就绪合计 PSS（MiB）"),
    ("warm_pss", 1024, "预热合计 PSS（MiB）"),
    ("warm_child_pss", 1024, "预热子进程 PSS（MiB）"),
    ("small_p50_ns", 1000, "1 KiB P50（微秒）"),
    ("small_p95_ns", 1000, "1 KiB P95（微秒）"),
    ("large_p50_ns", 1000, "64 KiB P50（微秒）"),
    ("large_p95_ns", 1000, "64 KiB P95（微秒）"),
    ("end_pss", 1024, "测量结束时合计 PSS（MiB）"),
]


def check(folder, n, writer=None):
    report = json.loads((folder / "summary.json").read_text())
    stats = report["stats"]
    assert stats.keys() == CASES.keys()
    with (folder / "trials.csv").open() as f:
        rows = list(csv.DictReader(f))
    trials = stats["bare"]["trials"]
    assert len(rows) == trials * len(CASES) and trials > 0
    for index in range(0, len(rows), len(CASES)):
        assert {r["name"] for r in rows[index:index+len(CASES)]} == CASES.keys()
    for name, label in CASES.items():
        selected = [r for r in rows if r["name"] == name]
        assert len(selected) == stats[name]["trials"] == trials
        for i, r in enumerate(selected, 1):
            observed = {k for k, v in r.items() if k != "name" and v}
            assert observed == stats[name].keys() - {"trials"}
            assert float(r["start_us"]) > 0
            for stage in (["ready"] if name in EMPTY else ["ready", "warm", "end"]):
                child = int(r[stage + "_child_pss"])
                assert int(r[stage + "_children"]) == int(name in ("node", "rust"))
                assert 0 <= child < int(r[stage + "_pss"]) <= int(r[stage + "_rss"])
                assert (child > 0) == (name in ("node", "rust"))
            if name not in EMPTY:
                for size in ("small", "large"):
                    assert 0 < int(r[size + "_p50_ns"]) <= int(r[size + "_p95_ns"])
            if writer:
                writer.writerow([n, i, label] + [
                    round(float(r[k]) / scale, 6) if r[k] else "" for k, scale, _ in METRICS
                ])
        for field in stats[name].keys() - {"trials"}:
            values = sorted(float(r[field]) for r in selected)
            assert all(map(isfinite, values))
            actual = dict(min=values[0], max=values[-1], median=median(values),
                          p95=values[(trials * 95 + 99) // 100 - 1])
            assert actual == stats[name][field], (name, field, actual, stats[name][field])
        if name in EMPTY:
            print(name, "idle P95", round(stats[name]["ready_pss"]["p95"] / 1024, 3), "MiB")
        else:
            print(name, *(f"{stats[name][k]['median']/scale:.2f}"
                          for k, scale, _ in METRICS if k in
                          ("start_us", "warm_pss", "small_p50_ns", "large_p50_ns")))
    files = report["meta"]["artifacts"]
    std, = [k for k in files if k.startswith("libstd-") and k.endswith(".so")]
    abi, = [k for k in files if k.startswith("lib") and k.endswith(".so") and k != std]
    for mode, names in [("bare", ["bare"]), ("rust-empty", ["dynamic", abi, std])]:
        size = sum(files[k]["bytes"] for k in names)
        print(mode, "distribution", size, "bytes", round(size / 2**20, 2), "MiB")
    print(f"Batch {n} passed ({len(rows)} launches, {trials} per route)")


def main():
    if not __debug__:
        raise RuntimeError("enable Python assertions")
    ap = argparse.ArgumentParser()
    ap.add_argument("--export", type=Path)
    ap.add_argument("folders", nargs="*", type=Path, default=[DATA, DATA / "repeat"])
    args = ap.parse_args()
    if args.export:
        with args.export.open("x", encoding="utf-8-sig", newline="") as f:
            writer = csv.writer(f)
            writer.writerow(["批次", "轮次", "运行方式"] + [title for _, _, title in METRICS])
            for n, folder in enumerate(args.folders, 1):
                check(folder, n, writer)
    else:
        for n, folder in enumerate(args.folders, 1):
            check(folder, n)


if __name__ == "__main__":
    main()
