"""Run or recheck the SDK PTC scenarios on Linux. Uses only the Python stdlib."""

import argparse
import csv
import gzip
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import resource
from statistics import median
import subprocess
import time

from fixtures import amount

DEFAULT = dict(
    sessions=1000,
    parts=10,
    price=False,
    parallel=10,
    turns=128,
    programs=32,
    files=32,
    queue=4096,
    model_ms=25,
    storage_ms=0,
    probes=0,
    arrive_ms=100,
    separate_flow=False,
)


def matrix(suite):
    if suite == "arrival":
        return {k: v for k, v in matrix("full").items() if k.startswith("late-")}
    cases = {}
    sizes = (1, 1000, 2000) if suite == "full" else (1, 1000)
    for n in sizes:
        for w in [1, 10]:
            cases[f"stock-{n}-{w}"] = dict(sessions=n, parallel=w)
        if n <= 1000:
            cases[f"mixed-{n}-10"] = dict(sessions=n, price=True)
    if suite == "full":
        for n in (1, 1000):
            for w in (1, 10):
                cases[f"delay-{n}-{w}"] = dict(sessions=n, parallel=w, storage_ms=3)
        for grouped in (False, True):
            cases["late-grouped" if grouped else "late-shared"] = dict(
                probes=20, separate_flow=grouped
            )
        cases["overload-5000"] = dict(sessions=5000)
    if suite == "io":
        cases = {k: v for k, v in cases.items() if "-1000-" in k}
    return {k: {**DEFAULT, **v} for k, v in cases.items()}


def expected(order):
    ticket = order["ticket"]
    amounts = [amount(ticket, i) for i in range(order["parts"])]
    total = sum(amounts)
    unit = amount(ticket, "price") + 1 if order["price"] else None
    value = total * unit if order["price"] and order["parts"] else None
    return dict(
        ticket=ticket, amounts=amounts, total=total, unit_price=unit, value=value
    )


def require(condition, message):
    if not condition:
        raise ValueError(message)


def reference(directory):
    if directory is None:
        return {}
    data = {}
    for key, case in matrix("quick").items():
        n, mode, w = case["sessions"], key.split("-")[0], case["parallel"]
        doc = json.loads((directory / f"dsh-{n}-{mode}-{w}.json").read_bytes())
        require(
            (
                doc["sessions"],
                doc["mode"],
                doc["maxParallelSubCalls"],
                doc["parts"],
                doc["modelMs"],
            )
            == (n, mode, w, 10, 25),
            key,
        )
        require(set(doc["packages"].values()) == {"0.3.0-rc.4"}, "wrong DSH version")
        require(
            doc["counts"]
            == dict(
                model=n * 2, run_code=n, read=n * 10, price=n if case["price"] else 0
            ),
            "DSH counts",
        )
        rows = doc["records"]
        require(len(rows) == n and doc["lastSubmit"] <= doc["firstResult"], "DSH burst")
        require(
            0 < doc["peakPerRun"] <= w and 0 < doc["peakPrograms"] <= doc["window"],
            "DSH concurrency",
        )
        for i, row in enumerate(rows):
            order = dict(ticket=i, parts=10, price=case["price"])
            require(row["answer"] == expected(order), f"DSH {key} order {i}")
        data[key] = rows
    return data


def pct(items, p):
    if not items:
        return None
    return sorted(items)[math.ceil(len(items) * p / 100) - 1] / 1000


def inspect(name, case, rep, run, oracle):
    doc = run["report"]
    require(case == doc["case"], "unexpected workload")
    n = case["sessions"]
    total = n + case["probes"]
    rows = doc["samples"]
    require(
        total == len(rows) == doc["opened"] == doc["histories_checked"], "lost session"
    )
    require((doc["workers"], doc["blocking_cap"]) == (2, 4), "executor changed")
    ok, late, failed, first = [], [], [], None
    last_submit, reads, prices, overlap = 0, 0, 0, 0
    for i, s in enumerate(rows):
        probe = i >= n
        order = dict(
            ticket=i, parts=0 if probe else case["parts"], price=probe or case["price"]
        )
        require(
            s["probe"] == probe and s["session_id"] == i and s["input"] == order,
            f"wrong session {i}",
        )
        require(
            s["offered_us"] == (case["arrive_ms"] * 1000 if probe else 0),
            "clock origin",
        )
        require(
            s["offered_us"] <= s["first_poll_us"] <= s["submitted_us"] <= s["end_us"],
            f"bad clock {i}",
        )
        if not probe:
            last_submit = max(last_submit, s["submitted_us"])
        if "Err" in s["result"]:
            require(
                name.startswith("overload")
                and s["queue_full"]
                and s["result"]["Err"] == "queue_full"
                and s["entered_us"] is None,
                f"unexpected failure in {name} at {i}: {s['result']}",
            )
            failed.append(s)
            continue
        result = s["result"]["Ok"]
        require(
            not s["queue_full"]
            and s["first_poll_us"] <= s["entered_us"] <= s["end_us"],
            "bad execution clock",
        )
        count = order["parts"] + int(order["price"])
        require(
            result["steps"] == 2 and result["attempts"] == count,
            f"bad model/tool count {i}",
        )
        require(
            result["peak"] == min(count, case["parallel"]), "incorrect program window"
        )
        require(result["answer"] == expected(order), f"wrong answer {i}")
        if name in oracle:
            require(
                oracle[name][i]["answer"] == result["answer"],
                f"DSH mismatch {name}/{i}",
            )
        reads += order["parts"]
        prices += int(order["price"])
        if probe:
            late.append(s)
        else:
            ok.append(s)
            first = s["end_us"] if first is None else min(first, s["end_us"])
    require(ok and last_submit <= first, f"{name} not a simultaneous burst")
    require(len(late) == case["probes"], "missing probe")
    if late:
        overlap = sum(x["end_us"] > max(p["first_poll_us"] for p in late) for x in ok)
        require(
            overlap and min(p["first_poll_us"] for p in late) > last_submit,
            "probe did not arrive in an ongoing burst",
        )
    expected_reject = max(0, n - case["turns"] - case["queue"])
    require(len(failed) == expected_reject, "unexpected accepted count")
    if failed:
        require(
            doc["recovery"]["answer"] == expected(failed[0]["input"]), "recovery failed"
        )
    else:
        require(doc["recovery"] is None, "unexpected retries")
    require(doc["retired"] >= 1, "no release record")
    completed = total - len(failed)
    require(
        doc["tools_execute"] == dict(run_code=completed, read=reads, price=prices),
        "missing or duplicate tools/execute hook",
    )
    counts = {
        "agentLoop": completed,
        "agents": total + completed,
        "llm": completed * 2,
        "tools": completed,
        "ptcRuntime": completed,
        "read": reads,
        "price": prices,
    }
    load = doc["load"]
    for service, expected_count in counts.items():
        item = load[service]
        limit = {"read": case["files"], "ptcRuntime": case["programs"]}.get(
            service, case["turns"]
        )
        require(
            item["replicas"] == 1
            and item["peak_running"] <= limit
            and item["peak_queued"] <= case["queue"]
            and item["peak_queue_bytes"] <= 32 << 20,
            f"unbounded {service}",
        )
        require(
            item["admitted"] == expected_count
            and item["rejected"] == (len(failed) if service == "agentLoop" else 0),
            f"{service} counts {item}",
        )
        require(
            not any(
                item[k]
                for k in ["expired", "cancelled", "running", "queued", "queued_bytes"]
            ),
            f"{service} did not drain",
        )
    body = doc["read_body"]
    require(
        body["entered"] == reads
        and body["active"] == 0
        and 0 < body["peak"] <= load["read"]["peak_running"],
        "unaccounted reads",
    )
    elapsed = [i["end_us"] for i in ok]
    probes = [i["end_us"] - i["offered_us"] for i in late]
    last = max(ok, key=lambda i: i["end_us"])
    after = doc["after_batch"]
    require(after["hwm_kib"] and after["threads"], "Linux /proc required")
    ingress = [s["entered_us"] - s["first_poll_us"] for s in ok]
    program = [s["result"]["Ok"]["tools_us"] for s in ok]
    models = [s["result"]["Ok"]["model_us"] for s in ok]
    return dict(
        case=name,
        rep=rep,
        submitted=total,
        ok=completed,
        queue_full=len(failed),
        last_submit_ms=last_submit / 1000,
        first_ms=first / 1000,
        p50_ms=pct(elapsed, 50),
        p95_ms=pct(elapsed, 95),
        p99_ms=pct(elapsed, 99),
        last_ms=max(elapsed) / 1000,
        turns_per_s=round(len(ok) * 1e6 / max(elapsed), 2),
        ingress_p95_ms=pct(ingress, 95),
        tools_p95_ms=pct(program, 95),
        model_p95_ms=pct(models, 95),
        last_id=last["session_id"],
        last_ingress_ms=(last["entered_us"] - last["first_poll_us"]) / 1000,
        last_tools_ms=last["result"]["Ok"]["tools_us"] / 1000,
        last_models_ms=last["result"]["Ok"]["model_us"] / 1000,
        probe_p95_ms=pct(probes, 95),
        probe_max_ms=pct(probes, 100),
        remaining=overlap,
        reads=reads,
        prices=prices,
        file_peak=body["peak"],
        file_waiting=load["read"]["peak_queued"],
        turn_peak=load["agentLoop"]["peak_running"],
        turn_waiting=load["agentLoop"]["peak_queued"],
        program_peak=load["ptcRuntime"]["peak_running"],
        program_waiting=load["ptcRuntime"]["peak_queued"],
        pre_rss_mib=round(doc["before_batch"]["rss_kib"] / 1024, 3),
        hwm_mib=round(after["hwm_kib"] / 1024, 3),
        threads_at_end=after["threads"],
        process_cpu_ms=run["cpu_ms"],
        process_wall_ms=run["wall_ms"],
        dsh_checked=n if name in oracle else 0,
        recovery=int(bool(failed)),
    )


def execute(binary, data, case):
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    result = subprocess.run(
        [binary, data, json.dumps(case)],
        stdout=subprocess.PIPE,
        timeout=200,
        check=True,
    )
    wall = time.monotonic() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime
    return dict(
        cpu_ms=round(cpu * 1000, 3),
        wall_ms=round(wall * 1000, 3),
        report=json.loads(result.stdout),
    )


def report(directory, oracle, verify=False):
    info = json.loads((directory / "matrix.json").read_bytes())
    require(info["cases"] == matrix(info["suite"]), "unknown matrix")
    stats = []
    for name, case in info["cases"].items():
        group = []
        for i in range(info["reps"]):
            with gzip.open(directory / f"{name}-r{i + 1}.json.gz", "rt") as raw:
                row = inspect(name, case, i + 1, json.load(raw), oracle)
            stats.append(row)
            group.append(row)

        def med(key):
            return round(median(r[key] for r in group), 2)

        print(
            f"{name:18} {group[0]['ok']:4}/{group[0]['submitted']:4}",
            f"p95 {med('p95_ms'):7} last {med('last_ms'):7} ms",
            f"CPU {med('process_cpu_ms'):7} ms  RSS {med('hwm_mib'):6} MiB",
            f"probe p95 {med('probe_p95_ms')} ms" if group[0]["probe_p95_ms"] else "",
        )
    path = directory / "results.csv"
    if verify:
        with path.open(newline="") as f:
            original = list(csv.DictReader(f))
        expected_rows = [
            {k: "" if v is None else str(v) for k, v in r.items()} for r in stats
        ]
        require(
            original == expected_rows,
            "CSV differs from raw records or missing --oracle",
        )
    else:
        with path.open("x", newline="") as f:
            writer = csv.DictWriter(f, fieldnames=list(stats[0]))
            writer.writeheader()
            writer.writerows(stats)
    print(
        "Verified",
        len(stats),
        "runs,",
        sum(row["ok"] for row in stats),
        "completed turns,",
        sum(row["dsh_checked"] for row in stats),
        "answer comparisons to DSH (including repeats)",
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--bin", type=Path)
    parser.add_argument("--data", type=Path)
    parser.add_argument("--oracle", type=Path)
    parser.add_argument("--reps", type=int, default=1)
    parser.add_argument(
        "--suite", choices=("quick", "full", "io", "arrival"), default="quick"
    )
    parser.add_argument("--verify", action="store_true")
    args = parser.parse_args()
    oracle = reference(args.oracle)
    out = args.output
    if args.verify:
        report(out, oracle, True)
        return
    require(
        args.bin and args.data and 1 <= args.reps <= 30,
        "provide --bin, --data and 1..30 repeats",
    )
    cases = matrix(args.suite)
    need = max(c["sessions"] + c["probes"] for c in cases.values())
    require(
        (args.data / f"stock-{need - 1}-9.txt").exists(),
        f"prepare fixtures for {need} sessions",
    )
    out.mkdir(parents=True, exist_ok=False)
    info = dict(
        suite=args.suite,
        reps=args.reps,
        cases=cases,
        platform=platform.system(),
        arch=platform.machine(),
        cpu_count=len(os.sched_getaffinity(0)),
        binary_sha256=hashlib.sha256(args.bin.read_bytes()).hexdigest(),
    )
    (out / "matrix.json").write_text(json.dumps(info, indent=2) + "\n")
    for i in range(args.reps):
        for key in list(cases)[:: (-1 if i % 2 else 1)]:
            sample = execute(args.bin.resolve(), args.data.resolve(), cases[key])
            row = inspect(key, cases[key], i + 1, sample, oracle)
            with gzip.open(out / f"{key}-r{i + 1}.json.gz", "wt", compresslevel=2) as f:
                json.dump(sample, f, separators=(",", ":"))
            print(
                f"{i + 1}/{args.reps} {key} {row['ok']}/{row['submitted']} last {row['last_ms']} ms",
                flush=True,
            )
    report(out, oracle)


if __name__ == "__main__":
    main()
