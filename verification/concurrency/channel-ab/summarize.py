"""Verify raw results across arms and aggregate repeated fresh-process trials."""

import argparse
import csv
import gzip
import hashlib
import json
import statistics
from collections import Counter, defaultdict
from pathlib import Path
from types import SimpleNamespace

from run import encoded, expected, prompt, q, specs, summary


def read_trial(folder, cfg, case, waves, rep, arm, digest):
    filename = folder / f"{case}-{rep:02}-{arm}.json.gz"
    with gzip.open(filename, "rt") as f:
        data = json.load(f)
    assert data["inputs_sha256"] == digest, filename
    assert (data["mode"], data["case"], data["rep"], data["kind"]) == (
        arm,
        case,
        rep,
        cfg.kind,
    ), filename
    assert (data["ms"], data["cap"], data["hold"]) == (
        cfg.delay,
        cfg.model_cap,
        cfg.hold,
    )
    assert cfg.model_cap or data["http_429"] == 0
    res = data["result"]
    assert res["retired_pending"] == 0 and len(res["waves"]) == len(waves)
    ids = set()
    out = []
    for w, metrics, (name, n, step, pause) in zip(res["waves"], summary(data), waves):
        assert (w["name"], w["n"], len(w["rows"])) == (name, n, n)
        offset = len(ids)
        errors = Counter()
        for i, row in enumerate(w["rows"]):
            ident = row["id"]
            assert offset + i == ident and ident not in ids
            ids.add(ident)
            assert row["start"] == w["start"] + i * step
            assert row["issued"] <= row["end"] <= w["drained"]
            if row["status"] == "ok":
                assert row["detail"] == expected(ident, cfg.kind)
                assert row["issued"] <= row["entered"] <= row["submitted"] <= row["end"]
                assert len(row["http"]) == 3
                assert all(
                    row["issued"] <= a <= b <= row["end"] and code == 200
                    for a, b, code in row["http"]
                )
            else:
                errors[(row["status"], len(row["http"]))] += 1
        assert metrics["ok"] + sum(errors.values()) == n and metrics["wrong"] == 0
        assert metrics["managed"] <= 64 and metrics["http_peak"] <= 64
        if w["load"]["tool"] and cfg.kind == "dsh":
            assert metrics["tool_running"] <= 8
        for key in ("pool", "gateway"):
            state = w["load"][key]
            if state:
                assert state["max_active"] <= 64 and state["max_queue"] <= 4096
                assert state["queued_bytes"] <= 32 << 20
        if cfg.kind == "dsh":
            assert metrics["tree_kib"] > metrics["peak_kib"]
        if name in ("recovery", "probe"):
            assert metrics["n"] in (1, 32)
        outcomes = {
            f"fail_after_{j}": sum(v for (status, k), v in errors.items() if k == j)
            for j in range(4)
        }
        metrics.update(outcomes)
        metrics.update(
            host_mib=metrics["peak_kib"] / 1024,
            total_mib=metrics["tree_kib"] / 1024,
            both_cpu_ms=metrics["cpu_ms"] + metrics["worker_ms"],
            tickets=sum(r["turn"] is not None for r in w["rows"]),
            baseline_managed=w["baseline"]["managed"],
            tool_queued=(w["load"]["tool"] or {}).get("max_queue"),
            tool_admitted=(w["load"]["tool"] or {}).get("admitted"),
            sample_gap_ms=max(
                (b[0] - a[0] for a, b in zip(data["samples"], data["samples"][1:])),
                default=0,
            )
            / 1000,
        )
        if "spawn_errors" in res and len(waves) == 1:
            limit, other = res["spawn_errors"]
            metrics.update(spawn_task_limit=limit, spawn_other=other)
            assert limit + other <= metrics["failed"]
        if arm == "notice":
            assert metrics["count_polls"] == n
        if step:
            rate = 1e6 / step
            # A delayed answer counts in the interval of its original request.
            for label, jobs in (
                ("start", w["rows"][: n // 4]),
                ("end", w["rows"][-(n // 4) :]),
            ):
                times = [
                    (r["end"] - r["start"]) / 1000 for r in jobs if r["status"] == "ok"
                ]
                metrics[f"{label}_p95"] = q(times, 0.95)
                metrics[f"{label}_ok"] = len(times)
            stop = w["start"] + n * step
            passed = sum(r["status"] == "ok" and r["end"] <= stop for r in w["rows"])
            after_warmup = sum(
                r["status"] == "ok" and w["start"] + 1_000_000 < r["end"] <= stop
                for r in w["rows"]
            )
            metrics.update(
                actual_rate=round(rate, 3),
                in_window_ok=passed,
                arrived_qps=round(passed * rate / n, 3),
                steady_qps=round(after_warmup / (n / rate - 1), 3)
                if n / rate > 1
                else None,
            )
        out.append(metrics)
    return out


def dump(path, records):
    cols = dict.fromkeys(k for row in records for k in row)
    with path.open("w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=cols)
        writer.writeheader()
        writer.writerows(records)


def verify(folder, all_rows):
    cfg = SimpleNamespace(**json.loads((folder / "config.json").read_text()))
    groups = defaultdict(list)
    with (folder / "samples.csv").open(newline="") as f:
        samples = {
            (r["case"], r["arm"], int(r["rep"]), r["wave"]): r
            for r in csv.DictReader(f)
        }
    for case, waves in specs(cfg):
        all_inputs = []
        offset = 0
        for name, n, step, pause in waves:
            inputs = [prompt(i, cfg.kind) for i in range(offset, offset + n)]
            all_inputs.append(
                {"name": name, "inputs": inputs, "step_us": step, "pause_ms": pause}
            )
            offset += n
        digest = hashlib.sha256(encoded(all_inputs).encode()).hexdigest()
        for arm in cfg.arms.split(","):
            for rep in range(1, cfg.reps + 1):
                for row in read_trial(folder, cfg, case, waves, rep, arm, digest):
                    key = (case, arm, rep, row["wave"])
                    original = samples.pop(key)
                    for k, value in original.items():
                        assert (str(row[k]) if row[k] is not None else "") == value, (
                            folder,
                            key,
                            k,
                        )
                    groups[case, arm, row["wave"]].append(row)
                    all_rows.append({"suite": folder.name, **row})
    assert not samples
    return cfg.sha256, groups


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("output", type=Path)
    parser.add_argument("suites", nargs="+", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without -O so verification assertions are active")
    all_rows, aggregate, hashes = [], [], set()
    for folder in args.suites:
        h, groups = verify(folder, all_rows)
        hashes.add(h)
        for (case, arm, wave), rows in groups.items():
            record = {
                "suite": folder.name,
                "case": case,
                "arm": arm,
                "wave": wave,
                "kind": rows[0]["kind"],
                "reps": len(rows),
                "all_ok": all(r["ok"] == r["n"] for r in rows),
            }
            for metric in rows[0]:
                data = [r[metric] for r in rows if isinstance(r[metric], (int, float))]
                if data and metric != "rep":
                    record[metric] = round(statistics.median(data), 4)
                    if metric in (
                        "ok",
                        "p95",
                        "max_ms",
                        "total_mib",
                        "threads",
                        "qps",
                        "issued_max",
                        "http_peak",
                        "tool_reject",
                    ):
                        record[metric + "_min"], record[metric + "_max"] = (
                            min(data),
                            max(data),
                        )
            aggregate.append(record)
    assert len(hashes) == 1, "do not aggregate different host binaries"
    args.output.mkdir(exist_ok=True, parents=True)
    dump(args.output / "verified.csv", all_rows)
    dump(args.output / "medians.csv", aggregate)
    total = sum(r["n"] for r in all_rows)
    valid = sum(r["ok"] for r in all_rows)
    print(
        f"{len(all_rows)} waves, {total} requests, {valid} valid replies, {len(aggregate)} groups. SHA256 {hashes.pop()}"
    )


if __name__ == "__main__":
    main()
