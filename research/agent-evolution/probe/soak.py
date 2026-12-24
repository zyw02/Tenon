"""Repeat Wasmi instance release, checking kernel counters and OS resources."""
import argparse
import json
import os
from pathlib import Path
from compare import ask, host, snapshot


def measure(folder, rounds, width, mode):
    with host(folder / mode, folder) as p:
        proc = Path("/proc") / str(p.pid)
        def observe():
            pss, threads, children = snapshot(p)
            return {"pss_kib": pss, "threads": threads, "children": children,
                    "fds": len(list((proc / "fd").iterdir()))}
        empty = observe()
        scopes = [f"area{i}" for i in range(width)]
        data = []
        for cycle in range(1, rounds + 1):
            version = "v1" if cycle % 2 else "v2"
            for s in scopes:
                ask(p, f"load {s} {version}")
            assert int(ask(p, f"status {scopes[0]}").split()[1]) == width
            active = observe()
            for s in scopes:
                ask(p, f"close {s}")
            assert int(ask(p, f"status {scopes[0]}").split()[1]) == 0
            idle = observe()
            for key in ("threads", "children", "fds"):
                assert empty[key] == active[key] == idle[key], (cycle, key)
            if cycle & (cycle - 1) == 0 or cycle == rounds:
                data.append(dict(round=cycle, active=active, idle=idle))
        engine = os.getenv("PROBE_WASMI_SCOPE", "version") if mode == "wasm" else None
        return dict(host=mode, engine_scope=engine, rounds=rounds, width=width, empty=empty, samples=data)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bin", type=Path)
    parser.add_argument("--rounds", type=int, default=1024)
    parser.add_argument("--mode", choices=["wasm","linked"], default="wasm")
    args = parser.parse_args()
    assert args.rounds > 0
    print(json.dumps(measure(args.bin.resolve(strict=True), args.rounds, 8, args.mode), indent=2))
