"""Check CPU use after readiness for the same two empty hosts as the memory table."""
from pathlib import Path
import argparse
import ctypes
import hashlib
import json
import math
import os
import select
import subprocess
import time

HERE = Path(__file__).resolve().parent
CASES = {"aios": ("dynamic", "bare"), "cordis": ("node", "cordis.mjs")}
SECONDS = 10
TRIALS = 3


def manifest():
    batches = sorted((HERE / "results").glob("batch-*/summary.json"))
    assert batches
    saved = {}
    for file in batches:
        meta = json.loads(file.read_text())["meta"]
        files = {key: meta["files"][key] for name in CASES for key in meta["groups"][name]}
        if saved:
            assert files == saved
        saved = files
    return saved


def verify(folder):
    for rel, expected in manifest().items():
        path = folder / rel
        assert path.stat().st_size == expected["bytes"], rel
        with path.open("rb") as data:
            assert hashlib.file_digest(data, "sha256").hexdigest() == expected["sha256"], rel


def process_clock(pid):
    clock = ctypes.c_int()
    rc = ctypes.CDLL(None).clock_getcpuclockid(pid, ctypes.byref(clock))
    if rc:
        raise OSError(rc, os.strerror(rc))
    return clock.value


def observe(folder, name):
    exe, arg = CASES[name]
    env = {"LANG": "C.UTF-8", "PATH": "/usr/bin:/bin"}
    if name == "aios":
        env["LD_LIBRARY_PATH"] = str(folder)
    p = subprocess.Popen([folder / exe, arg], cwd=folder, env=env, stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE)
    try:
        assert select.select([p.stdout], [], [], 5)[0]
        assert p.stdout.readline() == b"ready\n"
        clock = process_clock(p.pid)
        # No plugin requests. Leave the normal event loop and background work intact.
        time.sleep(0.5)
        start = time.perf_counter_ns()
        cpu = time.clock_gettime_ns(clock)
        time.sleep(SECONDS)
        used = time.clock_gettime_ns(clock) - cpu
        elapsed = time.perf_counter_ns() - start
        assert p.poll() is None
        assert not any(f.read_text().strip() for f in Path(f"/proc/{p.pid}/task").glob("*/children"))
        p.stdin.write(b"end\n")
        p.stdin.close()
        assert p.wait(timeout=5) == 0 and p.stdout.read() == b""
        return dict(name=name, cpu_ns=used, elapsed_ns=elapsed)
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
        p.stdin.close()
        p.stdout.close()


def report(data):
    assert data["files"] == manifest() and len(data["rows"]) == TRIALS * len(CASES)
    for name in CASES:
        rows = [row for row in data["rows"] if row["name"] == name]
        assert len(rows) == TRIALS
        assert all(r["elapsed_ns"] >= SECONDS*10**9 and r["cpu_ns"] >= 0 for r in rows)
        usage = 100 * sum(r["cpu_ns"] for r in rows) / sum(r["elapsed_ns"] for r in rows)
        assert math.isfinite(usage)
        print(name, f"{usage:.6f}% of one logical CPU, {len(rows)} x {SECONDS}s")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("keep Python assertions enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("--run", type=Path, help="matching selection build directory, with both executables")
    parser.add_argument("--file", type=Path, default=HERE / "results" / "idle-cpu.json")
    args = parser.parse_args()
    if args.run:
        if args.file.exists():
            raise FileExistsError(args.file)
        folder = args.run.resolve(strict=True)
        verify(folder)
        entries = []
        for trial in range(TRIALS):
            for case in list(CASES)[::(-1 if trial % 2 else 1)]:
                entries.append(observe(folder, case))
                print(f"{case} idle window {trial+1} complete", flush=True)
        verify(folder)
        raw = dict(files=manifest(), rows=entries)
        report(raw)
        with args.file.open("x") as stream:
            json.dump(raw, stream, indent=2, sort_keys=True)
            stream.write("\n")
    else:
        report(json.loads(args.file.read_text()))
