"""Split the existing mixed Agent trace without changing the timed workload.

Run async_ecosystem.py --verify first. All offsets among HTTP requests come
from the replay server's monotonic clock. No clock offsets across processes
are assumed. A phase percentile must not be subtracted from another one.
"""
import argparse
import csv
import gzip
import json
from pathlib import Path
from statistics import median
import sys

from compare import gains


def percentile95(samples):
    return sorted(samples)[(95 * len(samples) + 99) // 100 - 1]


def wait_bounds(samples, trace, epoch, capacity):
    """Bound the p95 of nonnegative wait from submit return to Loop entry.

    Each of these successful turns holds its own Loop permit through the
    third model reply. Before the kth Loop entry, at least k-capacity permits
    must have been returned. The corresponding final HTTP responses had to
    start earlier. The latest submit time bounds every individual submit.
    The host and local server use Linux monotonic durations. Only differences
    on a given clock are compared. Host timestamps truncate to microseconds.
    """
    n = len(samples)
    rank = (95 * n + 99) // 100
    assert 0 < capacity <= n
    relative_end = {s["id"]: trace[s["id"], 2][1] - epoch for s in samples}
    latest_submit = 1000 * (max(s["submitted"] for s in samples) + 1)
    lo = 0
    if rank > capacity:
        lo = max(0, sorted(relative_end.values())[rank - capacity - 1] - latest_submit)
    # No turn can finish before its own final model response is available.
    # Each completion bounds the offset of the earliest request from t=0.
    offset_max = min(1000 * (s["end"] + 1) - relative_end[s["id"]] for s in samples)
    assert offset_max >= 0
    hi = percentile95([
        max(0, offset_max + trace[s["id"], 0][0] - epoch - 1000 * s["submitted"])
        for s in samples
    ])
    assert lo <= hi
    return lo / 1e6, hi / 1e6


def measure(path):
    with gzip.open(path, "rt") as f:
        r = json.load(f)
    cfg = r["case"]
    n = r["n"]
    assert cfg["both_async"] and cfg["mode"] == "io64"
    assert len(r["trace"]) == 3 * n
    trace = {(i, j): (start, end) for i, j, start, end in r["trace"]}
    assert len(trace) == 3 * n
    epoch = min(trace[i, 0][0] for i in range(n))
    elapsed = []
    first = []
    spans = []
    model_ns = read_gap_ns = metrics_gap_ns = total_ns = 0
    for s in r["samples"]:
        i = s["id"]
        a, b, c = (trace[i, j] for j in range(3))
        assert s["status"] == "ok" and 0 < a[0] <= a[1] <= b[0] <= b[1] <= c[0] <= c[1]
        # The earliest model arrival is after the host's start signal. The
        # host stores whole microseconds, while the server records nanoseconds.
        assert c[1] - epoch <= (s["end"] + 1) * 1000
        first.append((a[0] - epoch) / 1e6)
        # Timestamps from one process. Gaps include all transport, hooks,
        # tool calls, scheduling and prompt preparation between exchanges.
        model_ns += sum(end - start for start, end in (a, b, c))
        read_gap_ns += b[0] - a[1]
        metrics_gap_ns += c[0] - b[1]
        total_ns += c[1] - a[0]
        spans.append((c[1] - a[0]) / 1e6)
        elapsed.append(s["end"] / 1000)
    assert len(elapsed) == n
    assert r["load"]["driver"]["calls"] == n and r["load"]["model"]["calls"] == 3 * n
    assert total_ns == model_ns + read_gap_ns + metrics_gap_ns
    peak = r["load"]["driver"]["peak"]
    assert r["end_us"] == max(s["end"] for s in r["samples"])
    # Every measured interval lies inside its own Loop permit lifetime.
    # Divide total permit-time by observed peak concurrency, not thread count.
    min_batch_ns = total_ns / peak
    assert min_batch_ns <= (r["end_us"] + 1) * 1000
    lo, hi = wait_bounds(r["samples"], trace, epoch, peak)
    return (cfg["driver"], n, cfg["delay"], cfg["threads_io"], cfg["durable"]), {
        "pair": cfg["repeat"], "variant": cfg["variant"],
        "last_submit_ms": max(s["submitted"] for s in r["samples"]) / 1000,
        "first_request_spread_p95_ms": percentile95(first),
        "first_to_final_http_p95_ms": percentile95(spans),
        "model_server_mean_ms": model_ns / (n * 1e6),
        "read_gap_mean_ms": read_gap_ns / (n * 1e6),
        "metrics_gap_mean_ms": metrics_gap_ns / (n * 1e6),
        "observed_span_mean_ms": total_ns / (n * 1e6),
        "min_batch_at_observed_peak_ms": min_batch_ns / 1e6,
        "pre_loop_p95_lower_ms": lo, "pre_loop_p95_upper_ms": hi,
        "p95_ms": percentile95(elapsed), "last_ms": max(elapsed),
        "active_peak": r["load"]["max_running"], "queue_peak": r["load"]["max_waiting"],
        "loop_peak": r["load"]["driver"]["peak"],
    }


def summarize(paths):
    groups = {}
    for path in paths:
        key, metrics = measure(path)
        pair = groups.setdefault(key, {}).setdefault(metrics["pair"], {})
        assert metrics["variant"] not in pair
        pair[metrics["variant"]] = metrics
    assert groups
    for (driver, n, delay, workers, durable), pairs in sorted(groups.items()):
        assert sorted(pairs) == list(range(len(pairs)))
        assert all(set(p) == {"before", "after"} for p in pairs.values())
        for v in ("before", "after"):
            sample = [p[v] for p in pairs.values()]
            row = dict(driver=driver, sessions=n, delay_ms=delay, workers=workers,
                       durable=durable, pairs=len(pairs), variant=v)
            for k in sample[0]:
                if k not in ("variant", "pair"):
                    row[k] = median(s[k] for s in sample)
            row["p95_reduction_pct"], row["low95"], row["high95"] = ("", "", "")
            if v == "after":
                gain, low, high = gains([(p["before"]["p95_ms"], p["after"]["p95_ms"])
                                          for p in pairs.values()])
                row.update(p95_reduction_pct=gain, low95=low, high95=high)
            yield row


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directories", type=Path, nargs="+")
    args = parser.parse_args()
    if not __debug__:
        parser.error("enable Python assertions")
    raw = [p for d in args.directories for p in sorted(d.glob("*.json.gz"))]
    rows = list(summarize(raw))
    out = csv.DictWriter(sys.stdout, fieldnames=list(rows[0]))
    out.writeheader()
    out.writerows(rows)
