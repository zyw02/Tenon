"""Closed-loop SDK tests. Count completions per second and time every new turn."""

import argparse
import csv
import gzip
import hashlib
import json
from pathlib import Path
from statistics import median
import subprocess

from benchmark import expected, pct, require


def inspect(d, concurrent, seconds, parallel, model_ms, i):
    require(d["model_ms"] == model_ms, "model delay changed")
    start, stop = 2_000_000, (2 + seconds) * 1_000_000
    require(
        (d["sessions"], d["parallel"], d["warm_us"], d["stop_us"])
        == (concurrent, parallel, start, stop),
        "wrong workload",
    )
    require((d["workers"], d["blocking_cap"]) == (2, 4), "wrong executor")
    require(d["retired"] > 0 and 0 < d["file_peak"] <= 32, "cleanup/limit error")
    tasks = d["rows"]
    n = len(tasks)
    require(n == d["turns"] and d["executed"] == [n, n * 10, n], "incomplete dispatch")
    expected_load = dict(
        agentLoop=(128, n),
        agents=(128, n + concurrent),
        llm=(128, 2 * n),
        tools=(128, n),
        ptcRuntime=(32, n),
        read=(32, n * 10),
        price=(128, n),
    )
    for key, (slots, count) in expected_load.items():
        v = d["load"][key]
        require(
            v["admitted"] == count
            and 0 < v["peak_running"] <= slots
            and v["replicas"] == 1
            and v["peak_queued"] <= 4096
            and not any(
                v[k]
                for k in [
                    "rejected",
                    "expired",
                    "cancelled",
                    "running",
                    "queued",
                    "queued_bytes",
                ]
            ),
            f"unexpected {key} count",
        )
    seen = [0] * concurrent
    previous_end = [0] * concurrent
    per_second = [0] * seconds
    latency, ingress, inside = [], [], []
    active_users = set()
    for r in tasks:
        user, ticket = r["session"], r["ticket"]
        require(
            0 <= user < concurrent and ticket == (user + 37 * seen[user]) % 1000,
            "wrong session or turn",
        )
        seen[user] += 1
        answer = expected(dict(ticket=ticket, parts=10, price=True))
        require(
            all(r[k] == answer[k] for k in ("unit_price", "total", "value")),
            f"incorrect bill in session {user}",
        )
        offered, entered, end = r["start_us"], r["entered_us"], r["end_us"]
        require(
            previous_end[user] <= offered <= entered <= end and offered < stop,
            "overlap within one session",
        )
        previous_end[user] = end
        if start <= end < stop:
            per_second[(end - start) // 1_000_000] += 1
        if start <= offered < stop:
            latency.append(end - offered)
            ingress.append(entered - offered)
            inside.append(end - entered)
            active_users.add(user)
    require(min(seen) > 0 and latency and sum(per_second), "no useful progress")
    return dict(
        sessions=concurrent,
        parallel=parallel,
        model_ms=model_ms,
        rep=i,
        completed=sum(per_second),
        seconds=seconds,
        rate=sum(per_second) / seconds,
        warm_and_drain_included=n,
        active_users=len(active_users),
        p50_ms=pct(latency, 50),
        p95_ms=pct(latency, 95),
        p99_ms=pct(latency, 99),
        max_ms=pct(latency, 100),
        ingress_p95_ms=pct(ingress, 95),
        in_loop_p95_ms=pct(inside, 95),
        threads_at_end=d["after"]["threads"],
        hwm_mib=round(d["after"]["hwm_kib"] / 1024, 3),
        peak_reads=d["file_peak"],
        file_queue=d["load"]["read"]["peak_queued"],
        min_turns=min(seen),
        max_turns=max(seen),
        per_second=" ".join(map(str, per_second)),
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--bin", type=Path)
    parser.add_argument("--data", type=Path)
    parser.add_argument("--sessions", type=int, nargs="+", default=[1, 128, 1000, 2000])
    parser.add_argument("--widths", type=int, nargs="+", default=[10])
    parser.add_argument("--seconds", type=int, default=8)
    parser.add_argument("--reps", type=int, default=1)
    parser.add_argument("--model-ms", type=int, default=25)
    parser.add_argument("--verify", action="store_true")
    args = parser.parse_args()
    out = args.output
    if args.verify:
        cfg = json.loads((out / "matrix.json").read_bytes())
    else:
        require(
            args.data and args.bin and args.bin.is_file(), "expected --bin and --data"
        )
        require(
            1 <= args.reps <= 30
            and 1 <= args.seconds <= 120
            and all(1 <= n <= 2000 for n in args.sessions)
            and all(1 <= p <= 32 for p in args.widths),
            "unsupported parameters",
        )
        cfg = dict(
            reps=args.reps,
            seconds=args.seconds,
            sessions=args.sessions,
            widths=args.widths,
            model_ms=args.model_ms,
            binary_sha256=hashlib.sha256(args.bin.read_bytes()).hexdigest(),
        )
        out.mkdir(parents=True, exist_ok=False)
        (out / "matrix.json").write_text(json.dumps(cfg, indent=2) + "\n")
    stats = []
    seconds = cfg["seconds"]
    cases = [(c, w) for c in cfg["sessions"] for w in cfg["widths"]]
    for i in range(cfg["reps"]):
        for c, w in cases[:: -1 if i % 2 else 1]:
            fn = out / f"steady-{c}-{w}-{i + 1}.json.gz"
            if args.verify:
                with gzip.open(fn) as f:
                    d = json.load(f)
            else:
                result = subprocess.run(
                    [
                        args.bin.resolve(),
                        args.data.resolve(),
                        str(c),
                        str(seconds),
                        str(w),
                        str(cfg["model_ms"]),
                    ],
                    timeout=seconds + 80,
                    stdout=subprocess.PIPE,
                    check=True,
                )
                d = json.loads(result.stdout)
                with gzip.open(fn, "xb", compresslevel=2) as f:
                    f.write(result.stdout)
            row = inspect(d, c, seconds, w, cfg["model_ms"], i + 1)
            stats.append(row)
            print(
                f"{c:4} sessions  w={w:2}  {row['rate']:8.2f} turns/s   "
                f"P95 {row['p95_ms']:.2f} ms   peak {row['hwm_mib']:.1f} MiB",
                flush=True,
            )
    path = out / "results.csv"
    if args.verify:
        with path.open(newline="") as f:
            require(
                list(csv.DictReader(f))
                == [{k: str(v) for k, v in row.items()} for row in stats],
                "CSV mismatch",
            )
    else:
        with path.open("x", newline="") as f:
            writer = csv.DictWriter(f, fieldnames=list(stats[0]))
            writer.writeheader()
            writer.writerows(stats)
    for c, w in cases:
        group = [r for r in stats if (r["sessions"], r["parallel"]) == (c, w)]
        print(
            f"median {c}/{w}: {median(r['rate'] for r in group):.2f} turns/s "
            f"P95 {median(r['p95_ms'] for r in group):.2f} ms"
        )


if __name__ == "__main__":
    main()
