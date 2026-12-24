"""Compare actual release executables. Linux, GNU strip, standard library only."""
import argparse
import csv
import json
import os
from pathlib import Path
import re
import select
import subprocess
import tempfile
import time


def sample(executable, enabled, root):
    agent = executable.name == "aios-agent"
    if agent:
        state = root / "ledger"
        config = {"version": 1, "agent": "qa", "state": str(state),
                  "model": {"endpoint": "http://127.0.0.1:1/v1/chat/completions", "name": "fixture"},
                  "initial_profile": "native",
                  "profiles": {"native": {"driver": "rust", "tools": ["native-text-metrics"]}}}
        if enabled:
            config["blocking_pool"] = {"workers": 64, "queue_capacity": 4096, "queue_bytes": 32 << 20}
        path = root / "config.json"
        path.write_text(json.dumps(config))
        command = [executable, path]
    else:
        command = [executable, "--hold"]
    env = {k: v for k, v in os.environ.items() if k != "AIOS_MODEL_API_KEY"}
    start = time.monotonic_ns()
    with subprocess.Popen(command, stdout=subprocess.PIPE, stdin=subprocess.PIPE, env=env) as proc:
        try:
            if agent:
                proc.stdin.write(b'{"operation":"inspect"}\n')
                proc.stdin.flush()
            if not select.select([proc.stdout], [], [], 10)[0]:
                raise TimeoutError(executable)
            line = proc.stdout.readline()
            elapsed_us = (time.monotonic_ns() - start) // 1000
            if agent:
                reply = json.loads(line)
                assert reply["ok"] and reply["result"]["revision"] == 1
                assert set(reply["result"]["components"]) == {
                    "agent-context", "agent-durable-ledger", "agent-entry", "agent-http-model",
                    "agent-tool-executor", "agent-tool-policy", "native-text-metrics", "rust-loop"}
            else:
                assert line.strip() == b"ready at revision 1"
            path = Path(f"/proc/{proc.pid}")
            status = (path / "status").read_text()
            rollup = (path / "smaps_rollup").read_text()
            memory = dict((k, int(v)) for k, v in re.findall(r"^(Rss|Pss|Private_Dirty):\s+(\d+)", rollup, re.M))
            threads = int(re.search(r"^Threads:\s+(\d+)", status, re.M)[1])
            proc.stdin.close()
            if proc.wait(timeout=10):
                raise RuntimeError(executable)
            return {"startup_us": elapsed_us, "threads": threads,
                    "rss_kib": memory["Rss"], "pss_kib": memory["Pss"],
                    "private_dirty_kib": memory["Private_Dirty"]}
        finally:
            if proc.poll() is None:
                proc.kill()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("build", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--rounds", type=int, default=33)
    args = parser.parse_args()
    if not __debug__ or args.rounds < 1:
        parser.error("enable assertions and provide a positive round count")
    order = ["pre", "off", "on"]
    with args.out.open("x") as f, tempfile.TemporaryDirectory() as tmp:
        for binary in ["native_profiles", "aios-agent"]:
            sizes = {}
            for mode in order:
                exe = (args.build / mode / binary).resolve()
                stripped = Path(tmp) / "stripped"
                subprocess.run(["strip", "--strip-all", "-o", stripped, exe], check=True)
                sizes[mode] = (exe.stat().st_size, stripped.stat().st_size)
            for i in range(args.rounds):
                offset = i % len(order)
                for mode in order[offset:] + order[:offset]:
                    exe = (args.build / mode / binary).resolve()
                    with tempfile.TemporaryDirectory(dir=tmp) as run:
                        row = {"round": i, "binary": binary, "mode": mode,
                               "bytes": sizes[mode][0], "stripped_bytes": sizes[mode][1],
                               **sample(exe, mode == "on", Path(run))}
                    if not f.tell():
                        writer = csv.DictWriter(f, fieldnames=list(row))
                        writer.writeheader()
                    writer.writerow(row)


if __name__ == "__main__":
    main()
