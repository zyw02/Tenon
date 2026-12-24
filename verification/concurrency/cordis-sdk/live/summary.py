"""Validate live comparison output and print per-arm, per-round medians."""
from __future__ import annotations

import argparse
from collections import defaultdict
import json
from math import isfinite
from pathlib import Path
from statistics import median

FULL = ("direct", "0.2.0", "kernel", "wire-index", "local", "indexed")
PAIRED = ("prior-kernel", "kernel", "prior-wire-index", "wire-index", "prior-indexed", "indexed")
CONTROL = ("direct-index", "wire-index", "indexed")


def require(ok: bool, detail: str) -> None:
    if not ok:
        raise ValueError(detail)


def read_results(source: Path):
    sessions = defaultdict(dict)
    events = defaultdict(dict)
    services = defaultdict(dict)
    native = defaultdict(dict)
    order = defaultdict(list)
    rounds = set()
    rows = [json.loads(line) for line in source.read_text().splitlines()]
    require(bool(rows), "empty measurement file")
    current = max(row["version"] for row in rows)
    require(current in ("0.3.0", "0.4.0"), "unexpected SDK version")
    paired = current == "0.4.0" and any(
        row["arm"].startswith("prior-") for row in rows if row["test"] == "sessions"
    )
    for i, row in enumerate(rows, 1):
        loc = f"{source}:{i}"
        r = row["round"]
        require(type(r) is int and r > 0, loc)
        require(isfinite(row["wholeProcessCPUms"]) and row["wholeProcessCPUms"] > 0, loc)
        rounds.add(r)
        if row["test"] == "native":
            group = native[row["threads"], row["version"]]
            require(row["lookups"] == row["providerCalls"] == 300000, loc)
            require(abs(row["elapsedMs"] * row["lookupsPerSecond"] / 1000 - 300000) < 1e-5, loc)
        elif row["test"] == "events":
            n, t = row["listeners"], row["threads"]
            group = events[n, t, row["version"]]
            count = 300000 if paired else max(4000, 300000 // n) // t * t
            require(count == row["delivered"] and row["firstNs"] > 0, loc)
            require(abs(row["elapsedMs"] * row["eventsPerSecond"] / 1000 - count) < 1e-5, loc)
        else:
            if row["test"] == "service":
                n, arm = row["callers"], row["mode"]
                group = services[row["version"]]
                require(n == row["completed"] == 1000 and arm == "wire-index" and row["reads"] == 4000, loc)
            else:
                require(row["test"] == "sessions", loc)
                n, arm = row["sessions"], row["arm"]
                group = sessions[n, arm]
                order[r, n].append(arm)
                prior = arm.startswith("prior-")
                expected = "0.2.0" if arm == "0.2.0" else ("0.3.0" if prior else current)
                require(row["version"] == expected, loc)
                arm = arm.removeprefix("prior-")
                require(row["mode"] == ("kernel" if arm == "0.2.0" else arm), loc)
                require(row["completed"] == row["toolCalls"] == n and row["steps"] == 2 * n, loc)
            require(0 < row["p50"] <= row["p95"] <= row["p99"] <= row["last"] < float("inf"), loc)
            require(isfinite(row["nodeCPUms"]) and row["nodeCPUms"] > 0, loc)
            require(type(row["nodePeakKiB"]) is int and row["nodePeakKiB"] > 0, loc)
            delegated = arm in ("local", "indexed")
            direct = arm in ("direct", "direct-index")
            calls = 0 if direct or delegated else 4 * n
            require(row["requests"] == row["callbacks"] == calls, loc)
            require(row["controlFrames"] == (2 if delegated else 4 * calls), loc)
            c = row["counters"]
            if direct:
                require(c is None and row["bridgePeakKiB"] is None, loc)
            else:
                require(type(row["bridgePeakKiB"]) is int and row["bridgePeakKiB"] > 0, loc)
                require(c["admitted"] == 4 * n and 0 < c["peak"] <= 8, loc)
                require(0 <= c["peakQueued"] <= 1024, loc)
                finished = ("running", "queued", "queuedBytes", "expired", "cancelled", "rejected")
                require(all(c[key] == 0 for key in finished), loc)
        require(r not in group, f"duplicate row {loc}")
        group[r] = row
    require(rounds and rounds == set(range(1, len(rounds) + 1)), "missing round")
    arms = PAIRED if paired else FULL if events else CONTROL
    require(set(sessions) == {(n, a) for a in arms for n in (1, 1000)}, "missing session arm")
    sequence = [(row["round"], row["sessions"]) for row in rows if row["test"] == "sessions"]
    require(sequence == [(r, n) for r in sorted(rounds) for n in (1, 1000) for _ in arms],
            "unexpected measurement sequence")
    versions = ("0.3.0", "0.4.0") if paired else ("0.2.0", "0.3.0")
    counts = (1, 1000) if paired else (1, 100, 1000)
    expected = {(n, t, v) for n in counts for t in (1, 4) for v in versions}
    require(set(events) == (set() if arms == CONTROL else expected), "missing event comparison")
    require(set(services) == (set(versions) if paired else set()), "missing service comparison")
    require(set(native) == ({(n, v) for n in (1, 4) for v in versions} if paired else set()),
            "missing native comparison")
    for group in (*sessions.values(), *events.values(), *services.values(), *native.values()):
        require(set(group) == rounds, "incomplete results")
    for r in rounds:
        require(order[r, 1] == order[r, 1000][::-1], f"unexpected order in round {r}")
    if len(rounds) % 6 == 0:
        for pos in range(len(arms)):
            col = [order[r, 1000][pos] for r in sorted(rounds)]
            require(all(col.count(a) == len(rounds) // len(arms) for a in arms), "unbalanced order")
    return arms, sessions, events, services, native


def mid(group, metric: str) -> float:
    return median(row[metric] for row in group.values())


def report(source: Path) -> None:
    arms, sessions, events, services, native = read_results(source)
    print(source.name, "rounds", len(sessions[1, arms[0]]))
    print("arm  single_ms  p50_ms  p95_ms  p99_ms  last_ms  node_MiB  bridge_MiB  cpu_ms")
    for arm in arms:
        g = sessions[1000, arm]
        bridge = "-" if arm.startswith("direct") else f"{mid(g, 'bridgePeakKiB') / 1024:.2f}"
        print(arm, f"{mid(sessions[1, arm], 'last'):.2f}",
              *(f"{mid(g, k):.2f}" for k in ("p50", "p95", "p99", "last")),
              f"{mid(g, 'nodePeakKiB') / 1024:.2f}", bridge, f"{mid(g, 'wholeProcessCPUms'):.2f}")
    if events:
        print("listeners  threads  version  events_per_second  first_us")
        for (n, t, v), g in sorted(events.items()):
            print(n, t, v, f"{mid(g,'eventsPerSecond'):.1f}", f"{mid(g,'firstNs') / 1000:.2f}")
    if services:
        print("version  reads  P95_ms  last_ms  node_MiB  bridge_MiB  cpu_ms")
        for v, g in sorted(services.items()):
            print(v, 4000, *(round(mid(g,k),2) for k in ("p95","last")),
                  *(round(mid(g,k)/1024,2) for k in ("nodePeakKiB","bridgePeakKiB")),
                  round(mid(g,"wholeProcessCPUms"),2))
        print("threads  version  native_lookups_per_second")
        for (t, v), g in sorted(native.items()):
            print(t, v, round(mid(g,'lookupsPerSecond'),1))
    if arms == PAIRED or arms == CONTROL:
        print("reference  arm  p95_delta_ms  last_delta_ms  lower_p95_rounds  peak_in_flight  peak_waiting")
        for arm in arms:
            if arm.startswith(("prior-", "direct")):
                continue
            reference = "prior-" + arm if arms == PAIRED else "direct-index"
            base = sessions[1000, reference]
            now = sessions[1000, arm]
            print(reference, arm, *(round(mid(now, k) - mid(base, k), 2) for k in ("p95", "last")),
                  f"{sum(now[r]['p95'] < base[r]['p95'] for r in now)}/{len(now)}",
                  *(max(row["counters"][k] for row in now.values()) for k in ("peak", "peakQueued")))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", nargs="+", type=Path)
    for path in parser.parse_args().files:
        report(path)
