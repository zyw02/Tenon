"""Observe real CLI worker lifetimes over repeated bursts on a single host."""
import argparse
import asyncio
import csv
import json
import os
from pathlib import Path
import re
import tempfile

from run import Replay, answer, encode, prompt


def resident(pid):
    root = Path(f"/proc/{pid}")
    files = (root / "task").glob("*/comm")
    names = []
    for path in files:
        try:
            names.append(path.read_text().strip())
        except (FileNotFoundError, ProcessLookupError):
            pass
    size = int(re.search(r"^Rss:\s+(\d+)", (root / "smaps_rollup").read_text(), re.M)[1])
    return len(names), names.count("aios-blocking"), size


async def command(proc, operation, **fields):
    proc.stdin.write((encode({"operation": operation, **fields}) + "\n").encode())
    await proc.stdin.drain()
    result = json.loads(await asyncio.wait_for(proc.stdout.readline(), timeout=20))
    assert result["ok"], result
    return result["result"]


async def run(build, variant, root, writer):
    replay = Replay(25)
    server = await asyncio.start_server(replay.handler, "127.0.0.1", 0)
    async with server:
        endpoint = f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}/v1/chat/completions"
        cfg = {"version": 1, "agent": "qa", "state": str(root / "ledger"),
               "model": {"endpoint": endpoint, "name": "fixture"},
               "initial_profile": "native",
               "profiles": {"native": {"driver": "rust", "tools": ["native-text-metrics"]}}}
        if variant == "on":
            cfg["blocking_pool"] = {"workers": 64, "queue_capacity": 4096, "queue_bytes": 32 << 20}
        path = root / "config.json"
        path.write_text(encode(cfg))
        proc = await asyncio.create_subprocess_exec(
            build / variant / "aios-agent", path, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            env={k: v for k, v in os.environ.items() if k != "AIOS_MODEL_API_KEY"})
        try:
            first = await command(proc, "inspect")
            assert "blocking_pool" not in first
            if variant == "on":
                pool = (await command(proc, "inspect_scheduling"))["blocking_pool"]
                assert all(v == 0 for v in pool.values())
            if variant == "off":
                proc.stdin.write(b'{"operation":"inspect_scheduling"}\n')
                await proc.stdin.drain()
                status = json.loads(await asyncio.wait_for(proc.stdout.readline(), timeout=20))
                assert status == {"ok": False, "error": "unsupported"}, status
            baseline = resident(proc.pid)
            assert baseline[1] == 0
            for batch in range(3):
                samples = []
                async def monitor():
                    while True:
                        samples.append(resident(proc.pid))
                        await asyncio.sleep(.01)

                active = asyncio.create_task(monitor())
                pending = {}
                try:
                    for i in range(32 * batch, 32 * (batch + 1)):
                        ticket = await command(proc, "submit", session=f"user-{i}", key=f"req-{i}", input=prompt(i))
                        assert ticket["session"] == f"user-{i}"
                        pending[i] = ticket
                    while pending:
                        for i in list(pending):
                            status = await command(proc, "follow", ticket=pending[i])
                            if status["state"] == "pending":
                                continue
                            assert status == {"state": "completed", "detail": answer(i)}, status
                            del pending[i]
                        if pending:
                            await asyncio.sleep(.02)
                finally:
                    active.cancel()
                    await asyncio.gather(active, return_exceptions=True)
                await asyncio.sleep(1.4)
                idle = resident(proc.pid)
                peaks = list(map(max, zip(*samples)))
                assert await command(proc, "inspect") == first
                if variant == "on":
                    pool = (await command(proc, "inspect_scheduling"))["blocking_pool"]
                    assert pool["admitted"] == (batch + 1) * 32
                    assert 0 < pool["peak_running"] <= 32
                    for k in ("running", "queued", "queued_bytes", "rejected", "expired", "cancelled"):
                        assert pool[k] == 0
                assert idle[1] == 0 and (peaks[1] > 0) == (variant == "on")
                assert len(replay.trace) == 96 * (batch + 1) and not replay.errors
                writer.writerow([variant, batch + 1, *baseline, *peaks, *idle])
            proc.stdin.close()
            assert await asyncio.wait_for(proc.wait(), timeout=10) == 0
        finally:
            if proc.returncode is None:
                proc.kill()
                await proc.wait()


async def main():
    p = argparse.ArgumentParser()
    p.add_argument("build", type=Path)
    p.add_argument("out", type=Path)
    options = p.parse_args()
    if not __debug__:
        p.error("run without -O")
    with options.out.open("x") as f:
        writer = csv.writer(f)
        writer.writerow(["build", "batch", *(f"{period}_{key}" for period in ("initial", "peak", "idle")
                                           for key in ("threads", "pool_workers", "rss_kib"))])
        for mode in ("pre", "off", "on"):
            with tempfile.TemporaryDirectory() as tmp:
                await asyncio.wait_for(run(options.build, mode, Path(tmp), writer), timeout=100)


if __name__ == "__main__":
    asyncio.run(main())
