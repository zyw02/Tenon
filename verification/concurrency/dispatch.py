"""Measure the steady cost of one dependency call and an event, Linux."""
import argparse
import csv
import hashlib
import json
import subprocess
from pathlib import Path


def main():
    p = argparse.ArgumentParser()
    p.add_argument("build", type=Path)
    p.add_argument("output", type=Path)
    p.add_argument("--rounds", type=int, default=7)
    p.add_argument("--calls", type=int, default=100_000)
    args = p.parse_args()
    if not __debug__ or args.rounds < 1 or args.calls < 4 or args.calls % 4:
        p.error("enable assertions, choose positive rounds and calls divisible by four")
    modes = [("pre", "before"), ("off", "before"), ("on", "before"), ("on", "pool")]
    with args.output.open("x") as f:
        writer = csv.writer(f)
        writer.writerow(["round", "build", "admission", "callers", "calls", "elapsed_ns",
                         "calls_per_sec", "ns_per_call", "sha256"])
        for run in range(args.rounds):
            for width in [1, 4]:
                offset = run % len(modes)
                for variant, mode in modes[offset:] + modes[:offset]:
                    exe = args.build / variant / "probe"
                    data = json.loads(subprocess.check_output(
                        [exe, "dispatch", mode, str(width), str(args.calls)], timeout=60))
                    assert data["events"] == args.calls and data["threads"] == width
                    ns = data["elapsed_ns"]
                    writer.writerow([run, variant, mode == "pool", width, args.calls, ns,
                                     round(args.calls * 1e9 / ns), round(ns / args.calls, 2),
                                     hashlib.sha256(exe.read_bytes()).hexdigest()])
                    f.flush()


if __name__ == "__main__":
    main()
