"""Load distinct Rust-generated modules during live calls. Linux test only."""
import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import tempfile
import time

from compare import ask, host, snapshot
from learn import compile_candidate, observations, pack

# The same word is evaluated inside the pinned kernel callback in main.rs.
PROBE = [(99, 100), (90, 50), (60, 20), (25, 10)]


def expected(row, rule, limit):
    valid = [i for i, (_, delay) in enumerate(row) if delay <= limit]
    if not valid:
        return 4
    if rule == "speed":
        return min(valid, key=lambda i: row[i][1])
    return max(valid, key=lambda i: row[i][0])


def steady(p):
    # A short-lived test thread exercises the old invocation during each swap.
    # Linux can still list a just-joined thread briefly.
    for _ in range(100):
        pss, threads, children = snapshot(p)
        if (threads, children) == (1, 0):
            break
        time.sleep(0.005)
    assert (threads, children) == (1, 0)
    return dict(pss_kib=pss, threads=threads, children=children,
                fds=len(list((Path("/proc") / str(p.pid) / "fd").iterdir())))


def measure(bins, root):
    first = root / "v1.wasm"
    shutil.copyfile(bins / "v1.wasm", first)
    seen = {sha256(first.read_bytes()).hexdigest()}
    samples = []
    with host(bins / "wasm", root) as p:
        pid = p.pid
        ask(p, "load live v1")
        ask(p, "load offline v1")
        baseline = steady(p)
        last = 0
        for limit in range(32, 96):
            for rule in ("quality", "speed"):
                n = len(seen)
                tmp, digest, _ = compile_candidate(root, rule, limit)
                assert digest not in seen
                seen.add(digest)
                os.replace(tmp, root / "v2.wasm")
                ask(p, f"load staging v2@{digest}")
                for row in [PROBE, *observations(100 + n, 12)]:
                    actual = int(ask(p, f"get staging {pack(row)}"))
                    assert actual == expected(row, rule, limit)
                new = expected(PROBE, rule, limit)
                assert new != last
                assert ask(p, f"promote {n} {digest}") == f"{last} {last} {new} 4"
                ask(p, "close staging")
                assert ask(p, "status live") == f"{n+1} 2"
                assert ask(p, "status offline") == "1 2"
                assert ask(p, f"get offline {pack(PROBE)}") == "0"
                assert ask(p, f"get live {pack(PROBE)}") == str(new)
                current = steady(p)
                assert current["fds"] == baseline["fds"]
                if n & (n - 1) == 0:
                    samples.append(dict(version=n, **current))
                last = new
        assert ask(p, "swap v1") == f"{last} {last} 0 3"
        for area in ("live", "offline"):
            ask(p, f"close {area}")
        assert ask(p, "status live").split()[1] == "0"
        assert p.poll() is None and pid == p.pid
        end = steady(p)
        assert end["fds"] == baseline["fds"]
    return dict(versions=len(seen)-1, generated_after_start=True, checks_per_version=13,
                pinned_calls=True, neighbor_unchanged=True, rollback=True, same_process=True,
                baseline=baseline, running=samples, after_close=end)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bin", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="rolling-") as work:
        print(json.dumps(measure(args.bin.resolve(strict=True), Path(work)), indent=2))
