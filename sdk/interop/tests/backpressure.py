"""Drive two independent SDK dylibs without ever rebuilding for CPU affinity.

Run after kernel prepare. The probe gets an affinity-limited child
process, the shell and developer environment retain their original settings.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

HERE = Path(__file__).resolve().parent
import lab
from scoped_memory import Session


def memory(pid):
    data = {}
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        key, _, value = line.partition(":")
        if key in ("VmRSS", "VmHWM", "Threads"):
            data[key] = int(value.split()[0])
    return data


def exercise(work, count, rounds, compare, fixed=(), adaptive=()):
    comparing = compare or bool(fixed or adaptive)
    controls = count is None and not comparing
    count = count or 37
    artifacts = {}
    for name in ("caller", "provider"):
        dist = work / name
        digest = lab.build(name, HERE / f"pressure_{name}.rs", dist)
        artifacts[name] = (dist, digest)
    program = lab.PROGRAM
    original = os.sched_getaffinity(0)
    # Honor cgroup CPU quota as well as the visible processor mask.
    rust = work / "cpus"
    subprocess.run(["rustc", "--edition=2024", "-", "-o", rust],
                   input="fn main(){println!(\"{}\",std::thread::available_parallelism().unwrap());}",
                   check=True, text=True)
    chips = sorted(original)
    sizes = sorted({1, (len(chips)+1)//2, len(chips)})
    cpu = {}
    for size in sizes:
        try:
            os.sched_setaffinity(0, set(chips[:size]))
            cpu[size] = int(subprocess.check_output([rust], text=True))
        finally:
            os.sched_setaffinity(0, original)
    cases = []
    for r in range(rounds):
        for k in sizes if r % 2 == 0 else reversed(sizes):
            # Rotate and reverse the arms to keep the automatic policy
            # from always running first. CPU affinity is per child only.
            limits = dict.fromkeys(([cpu[k]] if compare else []) + list(fixed))
            policies = [(None, False), *((n, False) for n in limits)]
            policies.extend((n, True) for n in dict.fromkeys(adaptive))
            if len(policies) > 2:
                shift = (r // 2) % len(policies)
                policies = policies[shift:] + policies[:shift]
            for limit, bounded in policies[::-1] if r % 2 else policies:
                cases.append((r, k, limit, bounded, 10, count, None))
    if controls:
        # Product override controls. These numbers are deliberately unrelated
        # to detected CPU count and are never used as defaults.
        cases.extend([(0, 1, 3, False, 10, count, None), (0, len(chips), 1, False, 10, count, None)])
        # Short waits must still start at the CPU window even when the
        # identical plugin can pipeline longer waits before its first reply.
        cases.extend((0, k, None, False, 1, count, None) for k in sizes)
        # One CPU. A renewed trial needs explicit permission, room and a
        # matching wait at the checkpoint. Short waits still start at one.
        cases.extend([(0, 1, None, False, 10, 257, None),
                      (0, 1, 257, True, 10, 259, None),
                      (0, 1, 257, True, 10, 257, 256),
                      (0, 1, 257, True, 1, count, None)])
    for index, (r, size, override, bounded, delay, count, short_at) in enumerate(cases):
        allowed = set(chips[:size])
        cpus = cpu[size]
        app = Session(work / str(index))
        rows = [dict(id=name, name=name, disabled=True) for name in artifacts]
        if delay != 10 or short_at is not None:
            rows[1]["config"] = dict(delay_ms=delay, short_at=short_at)
        if bounded:
            rows[1]["adaptiveAdmission"] = True
        if override is not None:
            budget = 0 if comparing else 1
            rows[1]["scheduling"] = dict(maxInFlight=override, queueCapacity=budget,
                queueBytes=budget, timeoutMs=30000, replicas={"min":1, "max":1}, scaling="fixed")
        lab.write_profile(app.images, rows, app.profile)
        for name, (dist, digest) in artifacts.items():
            lab.approve(dist, name, digest, False, app.images, app.profile)
        try:
            os.sched_setaffinity(0, allowed)
            with app as client:
                os.sched_setaffinity(0, original)
                assert os.sched_getaffinity(client.host.pid) == allowed
                client.send("load provider")
                client.send("load caller")
                idle = memory(client.host.pid)
                start = time.monotonic()
                try:
                    received = client.send(f"call fanout run {count}")["result"]
                except RuntimeError as exc:
                    # The sample CLI has a 5-second deadline on the parent.
                    # Count timed-out fixed controls explicitly. A partial
                    # result never counts as delivery of the parent reply.
                    if bounded or not comparing or override is None or "deadline has elapsed" not in str(exc):
                        raise
                    elapsed = (time.monotonic()-start)*1000
                    done, first, peak, running = client.send("call probe count null")["result"]
                    assert done <= count and peak <= override and running == 0, (done, peak, running)
                    after = memory(client.host.pid)
                    print("METRIC", json.dumps(dict(round=r, cpus=cpus, maxInFlight=override,
                        n=count, ok=0, parent_timeout=True, finished_at_provider=done, first=first,
                        peak=peak, running=running, batch_ms=round(elapsed, 3),
                        hwm_kib=after["VmHWM"], threads=after["Threads"])), flush=True)
                    client.send("remove caller")
                    client.send("remove provider")
                    continue
                elapsed = (time.monotonic()-start)*1000
                after = memory(client.host.pid)
                assert len(received) == 2*count and received[:count] == list(range(count))
                times = sorted(received[count:])
                assert 0 < times[0] <= times[-1] <= elapsed*1000
                quantiles = {f"p{k}_ms": times[(k*count + 99)//100 - 1]/1000
                             for k in (50, 95, 99, 100)}
                done, first, peak, running = client.send("call probe count null")["result"]
                expected = min(override or 256 * cpus, count)
                if bounded or override is None:
                    expected = min(expected, cpus if delay == 1 else (short_at or count))
                assert (done, running) == (count, 0), (done, running)
                assert 0 < first <= expected and first <= peak <= count, (first, expected, peak)
                if controls and override is None and cpus > 1:
                    # Both plugins omit scheduling. A serial worker behind the
                    # host's permits must not make a green test with peak == 1.
                    assert peak > 1, (cpus, first, peak)
                if override is not None:
                    assert peak <= override, (peak, override)
                    if controls and not bounded:
                        assert peak == expected, (peak, expected)
                print("METRIC", json.dumps(dict(round=r, cpus=cpus, maxInFlight=override,
                    adaptiveAdmission=bounded, n=count, ok=done, delay_ms=delay,
                    short_at=short_at, first=first, peak=peak, running=running,
                    batch_ms=round(elapsed, 3), idle_kib=idle["VmRSS"], rss_kib=after["VmRSS"],
                    hwm_kib=after["VmHWM"], threads=after["Threads"], **quantiles)), flush=True)
                client.send("remove caller")
                client.send("remove provider")
        finally:
            os.sched_setaffinity(0, original)
    assert lab.PROGRAM == program


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--requests", type=int)
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--compare", action="store_true",
                        help="alternate automatic admission and a fixed window equal to effective CPUs")
    parser.add_argument("--fixed", type=int, action="append", default=[], metavar="N",
                        help="also test a fixed product limit N using the same two plugins. Repeatable.")
    parser.add_argument("--adaptive", type=int, action="append", default=[], metavar="N",
                        help="also test a CPU-starting window with product ceiling N. Repeatable.")
    args = parser.parse_args()
    if any(n <= 0 or n > 2**32 - 1 for n in [*args.fixed, *args.adaptive]):
        parser.error("each product limit must be a positive u32")
    if (args.requests is not None and not 0 < args.requests <= 4096) or args.rounds < 1:
        parser.error("test fixture accepts 1–4096 requests and positive rounds")
    with tempfile.TemporaryDirectory(prefix="pressure-") as temp:
        exercise(Path(temp), args.requests, args.rounds, args.compare, args.fixed, args.adaptive)
