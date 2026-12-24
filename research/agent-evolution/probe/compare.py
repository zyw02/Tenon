"""GNU/Linux microbenchmark and switch checks for four Rust plugin packages."""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import platform
import random
import select
import statistics
import subprocess
import time

MASK = (1 << 64) - 1
KINDS = ("linked", "wasm", "native", "worker")


def policy(word, limit):
    pairs = [((word >> shift) & 255, (word >> (shift + 8)) & 255) for shift in range(0, 64, 16)]
    return max((i for i in range(4) if pairs[i][1] <= limit),
               key=lambda i: pairs[i][0], default=4)


def checksum(n):
    state, h = 0x9e3779b97f4a7c15, 0
    for _ in range(n):
        state = (state * 6364136223846793005 + 1) & MASK
        h = (((h << 7) | (h >> 57)) & MASK) ^ policy(state, 64)
    return h


def receive(p):
    if not select.select([p.stdout], [], [], 10)[0]:
        raise TimeoutError("test host did not respond")
    line = p.stdout.readline()
    assert line, f"host exited early: {p.poll()}"
    return line.strip()


def ask(p, msg, error=False):
    p.stdin.write(msg + "\n")
    p.stdin.flush()
    prefix, data = receive(p).split(" ", 1)
    assert prefix == ("err" if error else "ok"), (msg, prefix, data)
    return data


@contextmanager
def host(binary, folder):
    with subprocess.Popen([str(binary.resolve())], cwd=folder, text=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as p:
        try:
            assert receive(p) == "ready"
            yield p
        finally:
            if p.poll() is None:
                p.stdin.close()
                try:
                    p.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait()
    assert p.returncode == 0


def snapshot(p):
    """Sum PSS across the test host and direct workers. No model or network."""
    root = Path("/proc") / str(p.pid)
    ids = {p.pid}
    for f in (root / "task").glob("*/children"):
        try:
            ids.update(map(int, f.read_text().split()))
        except FileNotFoundError:
            pass
    pss, threads = 0, 0
    for pid in ids:
        proc = Path("/proc") / str(pid)
        threads += len(list((proc / "task").iterdir()))
        pss += next(int(line.split()[1]) for line in (proc / "smaps_rollup").read_text().splitlines()
                    if line.startswith("Pss:"))
    return pss, threads, len(ids) - 1


def failed_candidates(p):
    before = ask(p, "status live")
    errors = {}
    for module, marker in (("spin", "fuel"), ("capability", "forbidden import"),
                           ("oversized", "limited"), ("bad_output", "invalid candidate index")):
        failure = ask(p, f"load live {module}", error=True)
        assert marker in failure, failure
        assert ask(p, "status live") == before
        assert ask(p, f"get live {0x0a19143c325a6463}") == "0"
        errors[module] = failure
    return errors


def check_switch(folder, mode):
    with host(folder / mode, folder) as p:
        ask(p, "load live v1")
        failures = failed_candidates(p) if mode == "wasm" else {}
        ask(p, "load independent v1")
        ask(p, "load candidate v2")
        # Production and the other tenant still use v1. Swap only one.
        assert ask(p, "swap v2") == "0 0 1 4"
        assert ask(p, "status live") == "2 3"
        assert ask(p, "status independent") == "1 3"
        for word in (0, MASK, 0x0a19143c325a6463, 0x04001040_30557498):
            for scope, limit in (("live", 64), ("independent", 255), ("candidate", 64)):
                assert int(ask(p, f"get {scope} {word}")) == policy(word, limit)
        assert ask(p, "swap v1") == "1 1 0 4"
        for scope in ("independent", "candidate", "live"):
            ask(p, f"close {scope}")
        assert ask(p, "status live").split()[1] == "0"
        assert snapshot(p)[2] == 0
    return failures


def test_private_state(folder):
    # The loader performs one startup check per instance. The first visible
    # counter value should therefore be 1, and only that instance advances.
    with host(folder / "wasm", folder) as p:
        for name in ("left", "right"):
            ask(p, f"load {name} state")
        values = [ask(p, f"get {name} 0") for name in ("left", "left", "right")]
        ask(p, "close left")
        ask(p, "load left state")
        values.extend(ask(p, f"get {name} 0") for name in ("left", "right"))
        assert values == ["1", "2", "1", "1", "2"], values
        for name in ("left", "right"):
            ask(p, f"close {name}")
        return values


def sample(folder, mode, n, expected):
    with host(folder / mode, folder) as p:
        before, base_threads, _ = snapshot(p)
        load = int(ask(p, "load live v2"))
        ask(p, "bench 1000")
        ns, check = map(int, ask(p, f"bench {n}").split())
        assert check == expected, (mode, check, expected)
        one, one_threads, one_children = snapshot(p)
        for i in range(7):
            ask(p, f"load tenant{i} v2")
        assert ask(p, "status live").split()[1] == "8"
        eight, threads, children = snapshot(p)
        assert (one_children, children) == ((1, 8) if mode == "worker" else (0, 0))
        assert threads == base_threads + (8 if mode in ("native", "worker") else 0)
        for i in range(7):
            ask(p, f"close tenant{i}")
        stop = int(ask(p, "close live"))
        assert ask(p, "status live").split()[1] == "0"
        for _ in range(100):
            end, threads_end, children_end = snapshot(p)
            if threads_end == base_threads and not children_end:
                break
            time.sleep(0.005)
        assert threads_end == base_threads and not children_end
    return dict(pss_empty_kib=before, pss_one_kib=one, pss_eight_kib=eight,
                pss_after_kib=end, threads_one=one_threads, threads_eight=threads,
                children_eight=children, first_load_us=load / 1000, final_close_us=stop / 1000,
                call_ns=ns / n)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bin", type=Path)
    parser.add_argument("--rounds", type=int, default=9)
    parser.add_argument("--calls", type=int, default=20000)
    args = parser.parse_args()
    assert args.rounds > 0 and args.calls > 0
    folder = args.bin.resolve(strict=True)
    expected = checksum(args.calls)
    trials = {mode: [] for mode in KINDS}
    failures = {}
    for name in KINDS:
        failures.update(check_switch(folder, name))
    counters = test_private_state(folder)
    for r in range(args.rounds):
        modes = list(KINDS)
        random.Random(42 + r).shuffle(modes)
        for mode in modes:
            trials[mode].append(sample(folder, mode, args.calls, expected))
    medians = {key: {field: round(statistics.median(row[field] for row in values), 2)
                     for field in values[0]} for key, values in trials.items()}
    sizes = {name: (folder / name).stat().st_size for name in (*KINDS, "v2.so", "v2.wasm", "v2-worker")}
    print(json.dumps(dict(system=platform.platform(), compiler=subprocess.check_output(
        ["rustc", "-V"], text=True).strip(), calls_per_trial=args.calls, rounds=args.rounds,
        checksum=expected, sizes_bytes=sizes, rejected=failures, private_counters=counters,
        medians=medians, raw=trials),
        indent=2))


if __name__ == "__main__":
    main()
