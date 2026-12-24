"""Paired trace-stat runs. Same source, input, queue budget and host width."""
from pathlib import Path
import argparse
import hashlib
import itertools
import json
import statistics
import subprocess


def target_of(index, single):
    if single:
        return 0
    if index < 1000:
        return index % 16 if index < 800 else 0
    group, slot = divmod(index - 1000, 4)
    return group % 5 * 3 + slot if slot else 0


def validate(row):
    spans = row["intervals_ns"]
    refill = row["layout"] == "refill"
    if row["completed"] != len(spans) or len(spans) != (2000 if refill else 1000):
        raise ValueError("inconsistent completion count")
    triggers = row.get("refills", [])
    if len(triggers) != len(spans) - 1000:
        raise ValueError("incorrect number of refills")
    submitted = [0] * 1000
    finished = set()
    for i, (parent, ts) in enumerate(triggers, start=1000):
        if not 0 <= parent < i or parent in finished or not spans[parent][1] <= ts <= spans[i][0]:
            raise ValueError("each refill needs a distinct, completed request")
        if ts < submitted[-1]:
            raise ValueError("submission order mismatch")
        finished.add(parent)
        submitted.append(ts)
    single = row["layout"] == "single"
    events = []
    hot, others, occupied = [], [], 0
    previous = [0] * 16
    for i, (start, end) in enumerate(spans):
        if not submitted[i] <= start < end:
            raise ValueError("invalid service interval")
        target = target_of(i, single)
        if not single and start < previous[target]:
            raise ValueError("per-target FIFO violated")
        previous[target] = end
        events.extend(((start, 1, target), (end, -1, target)))
        if i < 1000:
            (others if target else hot).append(end)
        occupied += end - start
    live = [0] * 16
    for _, direction, target in sorted(events):
        live[target] += direction
        if not 0 <= live[target] <= (4 if single else 1) or sum(live) > 4:
            raise ValueError("local or shared service ceiling exceeded")
    if any(live):
        raise ValueError("unterminated service interval")
    def percentile(values, percent):
        return sorted(values)[(len(values) * percent + 99) // 100 - 1] / 1e6 if values else 0.
    last = max(end for _, end in spans)
    derived = dict(p50_ms=percentile(hot + others, 50), p95_ms=percentile(hot + others, 95),
                   other_p95_ms=percentile(others, 95), target0_p95_ms=percentile(hot, 95),
                   last_ms=last / 1e6, other_last_ms=percentile(others, 100),
                   avg_occupied=occupied / last, service_ms=occupied / 1e6,
                   free_ms=(4 * last - occupied) / 1e6)
    if refill or "initial_last_ms" in row:
        derived["initial_last_ms"] = max(hot + others) / 1e6
    if refill:
        # All queues have the same first cohort and the same sequence of
        # replacement requests. Replacement arrival times depend on progress.
        latency = [end - t for (_, end), t in zip(spans, submitted)]
        row["all_p95_ms"] = percentile(latency, 95)
        row["refill_p95_ms"] = percentile(latency[1000:], 95)
        row["other_all_p95_ms"] = percentile(
            [v for i, v in enumerate(latency) if target_of(i, single)], 95)
        row["hot_all_p95_ms"] = percentile(
            [v for i, v in enumerate(latency) if not target_of(i, single)], 95)
    if any(abs(row[key] - value) > 1e-8 for key, value in derived.items()):
        raise ValueError("reported metrics do not match intervals")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path, nargs="?")
    parser.add_argument("record", type=Path)
    parser.add_argument("--verify", action="store_true", help="recheck an existing record without running jobs")
    parser.add_argument("--pairs", type=int, default=6)
    parser.add_argument("--refill", action="store_true",
                        help="1,000 outstanding, then 1,000 replacements and drain")
    parser.add_argument("--candidate", choices=("new", "balanced", "all"), default="all")
    args = parser.parse_args()
    if args.pairs < 2 or args.pairs % 2:
        parser.error("use a positive even number of pairs for a balanced run order")
    if args.candidate == "all" and args.pairs % 6:
        parser.error("three policies need blocks of six permutations")
    policies = ["old", "new", "balanced"] if args.candidate == "all" else ["old", args.candidate]
    orders = list(itertools.permutations(policies))
    if not args.verify:
        if not args.binary:
            parser.error("expected benchmark binary or --verify")
        root = Path(__file__).resolve().parents[4] / "agentcore-instance-check"
        digest = hashlib.sha256((root / "trace/sample.json").read_bytes()).hexdigest()
        if digest != "0839cadbd46e7adb8c4b737712c186f135c39dd35b943a9e3f92c7d076cd3232":
            raise SystemExit("unexpected trace input")
        binary = args.binary.resolve(strict=True)
    rows = []
    layouts = ("refill",) if args.refill else ("single", "skew")
    with args.record.open("r" if args.verify else "x") as out:
        for pair in range(args.pairs):
            for layout in (layouts if pair % 2 == 0 else reversed(layouts)):
                order = orders[pair % len(orders)]
                for policy in order:
                    if args.verify:
                        item = json.loads(next(out))
                    else:
                        run = subprocess.run([binary, layout, policy], cwd=root, check=True,
                                             capture_output=True, text=True, timeout=60)
                        item = json.loads(run.stdout)
                        item["pair"] = pair
                        print(json.dumps(item), file=out, flush=True)
                    if (item["pair"], item["layout"], item["policy"]) != (pair, layout, policy):
                        raise SystemExit("incorrect trial identity or order")
                    validate(item)
                    rows.append(item)
        if args.verify and out.read().strip():
            raise SystemExit("unaccounted trials")
    print(f"Validated {len(rows)} trials, {sum(r['completed'] for r in rows)} intervals.")
    for layout in layouts:
        print(layout)
        for candidate in policies[1:]:
            print(candidate)
            fields = ("p50_ms", "p95_ms", "last_ms", "other_p95_ms", "target0_p95_ms",
                      "other_last_ms", "cpu_ms", "peak_kib", "avg_occupied", "service_ms", "free_ms")
            if args.refill:
                fields += ("initial_last_ms", "all_p95_ms", "refill_p95_ms",
                           "other_all_p95_ms", "hot_all_p95_ms")
            for field in fields:
                if field in ("other_p95_ms", "target0_p95_ms", "other_last_ms") and layout == "single":
                    continue
                old, new = ([row[field] for row in rows
                             if row["layout"] == layout and row["policy"] == policy]
                            for policy in ("old", candidate))
                delta = [100 * (1 - b / a) for a, b in zip(old, new)]
                print(f"{field}: {statistics.median(old):.2f} -> {statistics.median(new):.2f}, "
                      f"paired reduction {statistics.median(delta):.2f}% "
                      f"[{min(delta):.2f}%, {max(delta):.2f}%] "
                      f"{sum(x > 0 for x in delta)}/{len(delta)} lower")


if __name__ == "__main__":
    main()
