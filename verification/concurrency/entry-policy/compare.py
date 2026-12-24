"""Hold the same worker budget for the entire experiment. Only change the
number of requests that may reach the session ledger before completion.
"""
import argparse
import asyncio
from collections import defaultdict
import csv
import hashlib
import os
from pathlib import Path
from statistics import median
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from run import agent, save, summary


async def main():
    p = argparse.ArgumentParser()
    p.add_argument("binary", type=Path)
    p.add_argument("dest", type=Path)
    p.add_argument("--n", type=int, default=1000)
    p.add_argument("--rounds", type=int, default=4)
    args = p.parse_args()
    if not __debug__ or not 1 <= args.n <= 4096 or args.rounds < 1:
        p.error("enable assertions and use valid counts")
    if os.environ.get("TMPDIR") != "/dev/shm":
        p.error("set TMPDIR=/dev/shm to avoid disk pressure")
    args.dest.mkdir()
    directory = Path(__file__).parent
    with (args.dest/"inputs.sha256").open("x") as f:
        for part in ["Cargo.toml","Cargo.lock","src/main.rs","compare.py"]:
            print(hashlib.sha256((directory/part).read_bytes()).hexdigest(), " "+part, file=f)
    digest = hashlib.sha256(args.binary.read_bytes()).hexdigest()
    (args.dest/"binary.sha256").write_text(digest + "  " + args.binary.name + "\n")
    limits = [0,64,32,16]
    fields = ["ok","p50_ms","p95_ms","p99_ms","last_ok_ms","cpu_ms","rss_kib",
              "tasks_peak","queue_peak","front_queued","threads","syscw","wchar"]
    rows = defaultdict(list)
    for run in range(args.rounds):
        pos = run % len(limits)
        for cap in limits[pos:]+limits[:pos]:
            record = await agent(args.binary, str(cap), args.n, 25, True, None)
            assert record["binary_sha256"] == digest
            row = {"round":run,"n":args.n,"front_limit":cap,"front_queued":record["front_queued"],
                   **summary(record)}
            assert row["ok"] == row["follow"] == args.n
            assert row["tasks_peak"] <= (cap or 64)
            if cap:
                assert row["front_queued"] <= max(0,args.n - cap)
                assert not row["queue_peak"]
            save(args.dest, f"{run}-{cap}", record, row, "batches")
            rows[cap].append(row)
    with (args.dest/"median.csv").open("x") as f:
        writer = csv.writer(f)
        writer.writerow(["front_limit",*fields])
        for cap, group in rows.items():
            writer.writerow([cap,*[median(r[k] for r in group) for k in fields]])


if __name__=="__main__":
    asyncio.run(main())
