"""Compare complete batches only. Positive time reduction means faster."""
import argparse
from collections import defaultdict
import csv
from pathlib import Path
from statistics import median

# Use equally constrained caller-side controls. Keep the failed direct
# submissions in the primary run tables; their survivor times are not baselines.
PAIRS = {
    "confirm": [("window4", "notify4")],
    "cpu": [("window4", "pool4"), ("window4", "notify4"), ("pool4", "notify4"),
            ("notify4", "notify")],
    "http25": [("window", "pool"), ("window", "notify"), ("pool", "notify")],
    "http250": [("window", "pool"), ("window", "notify"), ("pool", "notify")],
    "jobs": [("before", "pool")],
    "fair": [("before", "pool"), ("before", "replicas")],
    "scale": [("serial", "elastic"), ("serial", "shared"), ("shared", "elastic")],
    "durable": [("before", "off"), ("off", "passive"), ("passive", "notify")],
    "durable1k": [("before", "off"), ("off", "passive"), ("passive", "notify")],
    "ledger-budget": [("off_window4", "notify4"), ("off_window", "notify"), ("notify", "notify4")],
    "control": [("before", "passive")],
    "passive": [("before", "passive")],
}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("raw", type=Path)
    p.add_argument("out", type=Path)
    a = p.parse_args()
    if not __debug__:
        p.error("use Python assertions")
    groups = defaultdict(dict)
    for file in sorted(a.raw.glob("*/*.csv")):
        if file.name not in {"sessions.csv", "scale.csv", "mechanisms.csv"}:
            continue
        with file.open() as f:
            for row in csv.DictReader(f):
                case = row.get("case", file.parent.name)
                key = (case, int(row["n"]), row["mode"])
                assert row["round"] not in groups[key]
                groups[key][row["round"]] = row
    assert groups, "no raw result files found"
    with a.out.open("w") as f:
        writer = csv.writer(f)
        writer.writerow(["case", "n", "control", "treatment", "metric", "all_rounds", "complete_pairs",
                         "before_median", "after_median", "reduction_pct", "min_pair_pct",
                         "median_pair_pct", "max_pair_pct", "lower_rounds"])
        for case, n in sorted({(case, n) for case, n, mode in groups}):
            for a_mode, b_mode in PAIRS.get(case, ()):
                x, y = groups[case, n, a_mode], groups[case, n, b_mode]
                assert x and x.keys() == y.keys(), (case, n, a_mode, b_mode)
                both = [(x[r], y[r]) for r in x
                        if all(int(record.get("ok", n)) == n for record in (x[r], y[r]))]
                if not both:
                    continue
                for metric in ["p50_ms", "p95_ms", "p99_ms", "last_ok_ms", "last_ms",
                               "minority_p95_ms", "cpu_ms", "rss_kib", "follow"]:
                    if not both[0][0].get(metric):
                        continue
                    values = [(float(old[metric]), float(new[metric])) for old, new in both]
                    before, after = map(median, zip(*values))
                    if min(old for old, _ in values) <= 0:
                        continue
                    improvements = [100 * (old - new) / old for old, new in values]
                    changes = [100 * (before - after) / before, min(improvements),
                               median(improvements), max(improvements)]
                    writer.writerow([case, n, a_mode, b_mode, metric, len(x), len(both), before,
                                     after, *[round(c, 3) for c in changes],
                                     sum(c > 0 for c in improvements)])


if __name__ == "__main__":
    main()
