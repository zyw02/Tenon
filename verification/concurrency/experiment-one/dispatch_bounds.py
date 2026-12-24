"""Upper bounds on *reordering only*. Keep each observed interval length fixed.

The worker has four slots. In the skew layout every target is a single FIFO.
This is an offline diagnostic: no estimates or business identifiers enter Rust.
"""
import argparse
import csv
import itertools
import json
from pathlib import Path
import statistics
import sys

from paired_dispatch import validate

WIDTH = 4
METRICS = ("headroom_pct", "keep_other_p95_pct", "keep_each_lane_p95_pct",
           "keep_each_other_call_pct")


def work_by_deadline(durations, count, deadline):
    """Minimum occupied service across FIFO prefixes totalling exactly count.

    Ignoring the shared-host constraint can only make this minimum smaller.
    Count at least count has the same minimum: truncate a suffix to obtain
    exactly count without increasing service or violating local deadlines.
    """
    omit = sum(map(len, durations)) - count
    if omit < 0 or count < 0:
        return None
    infinity = sum(map(sum, durations)) + 1
    best = [0] + [infinity] * omit
    for lane in durations:
        prefix = [0, *itertools.accumulate(lane)]
        choices = [(dropped, prefix[len(lane) - dropped])
                   for dropped in range(min(omit, len(lane)) + 1)
                   if prefix[len(lane) - dropped] <= deadline]
        best = [min((best[r - k] + cost for k, cost in choices if k <= r),
                    default=infinity) for r in range(omit + 1)]
    return best[omit] if best[omit] < infinity else None


def capacity_cut(lower, hot, deliveries):
    # At cutoff p, at least the mandatory non-hot work must already be done.
    # At most (T-p) units of the serial hot workload can run after p.
    cumulative = 0
    for deadline, required in sorted(deliveries):
        cumulative += required
        lower = max(lower, hot + cumulative - (WIDTH - 1) * deadline)
    return lower


def bounds(row):
    validate(row)
    if row["layout"] not in ("single", "skew"):
        raise ValueError("capacity cuts here require a cohort all available at time zero")
    one = row["layout"] == "single"
    lanes = [[] for _ in range(1 if one else 16)]
    for i, span in enumerate(row["intervals_ns"]):
        index = 0 if one or i >= 800 else i % 16
        lanes[index].append(span)
    duration = [[stop - start for start, stop in lane] for lane in lanes]
    last = max(stop for _, stop in row["intervals_ns"])
    total = sum(map(sum, duration))
    lower = max((total + WIDTH - 1) // WIDTH, max(map(max, duration)))
    if one:
        return [100 * (last - lower) / last, None, None, None]

    if any(prev[1] > curr[0] for lane in lanes for prev, curr in zip(lane, lane[1:])):
        raise ValueError("single-target FIFO required in the skew layout")
    lower = max(lower, max(map(sum, duration)))
    hot = sum(duration[0])
    # Option 1: the *combined* non-hot P95 must not increase.
    ends = sorted(end for lane in lanes[1:] for _, end in lane)
    k = (95 * len(ends) + 99) // 100
    by = ends[k-1]
    required = work_by_deadline(duration[1:], k, by)
    if required is None:
        raise ValueError("recorded baseline cannot meet its own deadlines")
    combined = capacity_cut(lower, hot, [(by, required)])
    # Option 2: preserve each non-hot lane's P95 at its own cutoff.
    individual = []
    for lane, costs in zip(lanes[1:], duration[1:]):
        rank = (95 * len(lane) + 99) // 100
        individual.append((lane[rank-1][1], sum(costs[:rank])))
    per_lane = capacity_cut(lower, hot, individual)
    # Option 3: preserve the original completion time of *each* non-hot job.
    every = capacity_cut(lower, hot,
                         [(e, e - s) for lane in lanes[1:] for s, e in lane])
    if not lower <= min(combined, per_lane) <= max(combined, per_lane) <= every <= last:
        raise ValueError("invalid bound for a known feasible schedule")
    return [100 * (last - t) / last for t in [lower, combined, per_lane, every]]


def self_check():
    # Enumerate prefix lengths directly as an independent oracle.
    checked = 0
    for sizes in ((2, 2), (1, 3, 2), (0, 2, 1)):
        for weights in itertools.product((1, 3), repeat=sum(sizes)):
            it = iter(weights)
            lanes = [list(itertools.islice(it, n)) for n in sizes]
            for deadline in range(10):
                oracle = {}
                for lengths in itertools.product(*(range(n + 1) for n in sizes)):
                    sums = [sum(x[:t]) for x, t in zip(lanes, lengths)]
                    if max(sums) <= deadline:
                        total = sum(lengths)
                        oracle[total] = min(oracle.get(total, sum(sums)), sum(sums))
                for k in range(sum(sizes) + 1):
                    if work_by_deadline(lanes, k, deadline) != oracle.get(k):
                        raise AssertionError((lanes, k, deadline))
                    checked += 1
    print(f"Verified {checked} FIFO prefix problems by exhaustive enumeration.", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("record", type=Path)
    args = parser.parse_args()
    self_check()
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow(["layout", "policy", "pair", *METRICS])
    samples = {}
    with args.record.open() as stream:
        for line in stream:
            row = json.loads(line)
            values = bounds(row)
            key = (row["layout"], row["policy"])
            pair = row["pair"]
            bucket = samples.setdefault(key, {})
            if pair in bucket:
                raise ValueError("duplicate trial")
            bucket[pair] = values
            out.writerow([*key, pair, *values])
    for key, pairs in samples.items():
        for label, values in zip(METRICS, zip(*pairs.values())):
            if values[0] is not None:
                print(*key, label, f"median {statistics.median(values):.4f}%"
                      f" range {min(values):.4f}% to {max(values):.4f}%", file=sys.stderr)


if __name__ == "__main__":
    main()
