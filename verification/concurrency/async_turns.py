"""Paired tests of the same Rust Agent, through service channels in all modes."""
import argparse
import asyncio
import csv
import gzip
import itertools
import json
import sys
from pathlib import Path
from run import agent, summary

LIMIT = {"sync4": 4, "io4": 4, "sync64": 64, "io64": 64}


def check(row, paths, expect_overload):
    mode, n = row["mode"], row["n"]
    assert (row["peak_async"] > 0) == mode.startswith("io")
    assert (row["peak_blocking"] > 0) == mode.startswith("sync")
    assert row["tasks_peak"] <= LIMIT[mode]
    assert row["model_peak"] <= row["tasks_peak"] and row["queue_left"] == 0
    assert row["ok"] == paths["admitted"] > 0
    assert row["http"] == 3 * row["ok"] and row["tools"] == 2 * row["ok"]
    assert paths["model"]["calls"] == row["http"]
    assert paths["executor"]["calls"] == row["tools"]
    # One catalog query and both executions use the same plugin instance.
    assert paths["plugin"]["calls"] == 3 * row["ok"]
    assert all(1 <= paths[k]["peak"] <= row["tasks_peak"] for k in ("model", "executor", "plugin"))
    assert paths["expired"] == paths["cancelled"] == 0
    assert paths["max_bytes"] <= 32 * 1024 * 1024
    if expect_overload:
        assert row["error"] == paths["refused"] > 0
        assert all("queue_full" in reason for reason in json.loads(row["errors"]))
        assert row["ok"] + row["error"] == n
    else:
        assert row["ok"] == n, row


def evaluate(result):
    """Recheck an archived burst without running the agent or trusting a report."""
    case, paths = result["benchmark"], result["load"]
    n = result["n"]
    workers = case["tokio_workers"]
    if workers is not None:
        # The only other thread in the armed probe is main.
        assert result["armed"]["threads"] == workers + 1, result["armed"]
    samples = result["samples"]
    assert all(0 <= s["observed"] <= s["issued"] <= s["submitted"] <= s["end"] for s in samples)
    assert result["end_us"] == max(s["end"] for s in samples)
    rejected = [s["end"] / 1000 for s in samples if s["status"] != "ok"]
    expected = {(s["id"], i) for s in samples if s["status"] == "ok" for i in range(3)}
    assert expected == {(i, j) for i, j, _, _ in result["trace"]}
    assert all(0 < start <= end for _, _, start, end in result["trace"])
    row = dict(**case, n=n,
               peak_async=paths["peak_async"], peak_blocking=paths["peak_blocking"],
               binary_sha256=result["binary_sha256"], input_sha256=result["input_sha256"],
               last_reject_ms=max(rejected, default=None), **summary(result))
    row.update(tool_peak=paths["executor"]["peak"], plugin_peak=paths["plugin"]["peak"],
               model_channel_peak=paths["model"]["peak"])
    check(row, paths, case["expect_overload"])
    return row


def replay(directory):
    records = sorted(directory.glob("*.json.gz"))
    if not records:
        raise SystemExit("no per-burst records found")
    rows, inputs, binaries, keys = [], {}, set(), set()
    for path in records:
        with gzip.open(path, "rt") as fp:
            row = evaluate(json.load(fp))
        key = tuple(row[k] for k in ("n", "delay", "mode", "durable", "round", "tokio_workers"))
        assert key not in keys, path
        keys.add(key)
        assert inputs.setdefault(row["n"], row["input_sha256"]) == row["input_sha256"]
        binaries.add(row["binary_sha256"])
        rows.append(row)
    assert len(binaries) == 1, "compare different binaries in separate datasets"
    columns = list(dict.fromkeys(key for row in rows for key in row))
    writer = csv.DictWriter(sys.stdout, fieldnames=columns, lineterminator="\n")
    writer.writeheader()
    writer.writerows(rows)


async def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path, nargs="?")
    p.add_argument("output", type=Path, nargs="?")
    p.add_argument("--recheck", type=Path, help="verify saved rounds and write CSV on stdout")
    p.add_argument("--n", type=int, default=1000)
    p.add_argument("--delay", type=int, default=25, help="ms per loopback HTTP request")
    p.add_argument("--rounds", type=int, default=1)
    p.add_argument("--durable", action="store_true")
    p.add_argument("--expect-overload", action="store_true",
                   help="require prompt queue_full refusals and correct accepted tasks")
    p.add_argument("--modes", nargs="+", default=list(LIMIT), choices=list(LIMIT))
    p.add_argument("--workers", nargs="+", type=int,
                   help="explicit Tokio worker counts; service and task limits stay fixed")
    opts = p.parse_args()
    if not __debug__:
        p.error("run with Python assertions enabled")
    if opts.recheck is not None:
        return replay(opts.recheck)
    if not (opts.binary and opts.output):
        p.error("provide BINARY and OUTPUT or --recheck DIRECTORY")
    if not 1 <= opts.n <= 10000 or opts.rounds < 1 or opts.delay < 0:
        p.error("requires 1..10000 sessions, a positive round count and a nonnegative delay")
    if opts.workers and (min(opts.workers) < 1 or len(set(opts.workers)) != len(opts.workers)):
        p.error("specify unique, positive worker counts")
    out = opts.output
    out.mkdir(parents=True, exist_ok=True)
    storage = "file" if opts.durable else "memory"
    binary_hash = input_hash = None
    cases = list(itertools.product(opts.workers or [None], opts.modes))
    for r in range(opts.rounds):
        for workers, mode in (cases if r % 2 == 0 else reversed(cases)):
            tag = f"{storage}-{mode}-{opts.n}-{opts.delay}-{r}"
            if workers is not None:
                tag += f"-w{workers}"
            raw = out / (tag + ".json.gz")
            if raw.exists():
                p.error(f"refusing to overwrite {raw}")
            result = await agent(opts.binary.resolve(), mode, opts.n, opts.delay, opts.durable, None,
                                 tokio_workers=workers)
            binary_hash = binary_hash or result["binary_sha256"]
            input_hash = input_hash or result["input_sha256"]
            assert result["binary_sha256"] == binary_hash and result["input_sha256"] == input_hash
            result["benchmark"] = dict(mode=mode, delay=opts.delay, round=r, tokio_workers=workers,
                                       durable=opts.durable, expect_overload=opts.expect_overload)
            with gzip.open(raw, "xt") as fp:
                json.dump(result, fp, ensure_ascii=False)
            row = evaluate(result)
            print(json.dumps(row, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    asyncio.run(main())
