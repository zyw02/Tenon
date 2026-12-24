"""Optional V8 sampling of a verified 0.4.0 build. Never mix with timed runs."""
from __future__ import annotations

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import subprocess
import tempfile

import compare


def instrument(source: str) -> str:
    # Only instrument a separate copy of the test harness in the unpacked
    # tree. The timestamp and the correctness checks in sessions.mjs stay intact.
    prefix, sep, body = source.partition("async function sessions() {")
    start = "  const cpu = process.cpuUsage()"
    stop = "  const elapsed = process.cpuUsage(cpu)"
    if not sep or body.count(start) != 1 or body.count(stop) != 1:
        raise ValueError("unknown harness layout")
    begin = """  const { Session } = await import('node:inspector/promises')
  const { writeFileSync } = await import('node:fs')
  const watcher = new Session()
  watcher.connect()
  await watcher.post('Profiler.enable')
  await watcher.post('Profiler.setSamplingInterval', { interval: 500 })
  await watcher.post('Profiler.start')
"""
    end = """
  const { profile } = await watcher.post('Profiler.stop')
  watcher.disconnect()
  writeFileSync(process.env.AIOS_HOST_SAMPLE, JSON.stringify(profile))
"""
    return prefix + sep + body.replace(start, begin + start).replace(stop, stop + end)


def module(frame: dict) -> str:
    url = frame["url"]
    if "/@deepseek-ai/cordis/" in url:
        return "cordis"
    if "/@deepseek-ai/dsh-" in url:
        return "dsh"
    if "/sdk/cordis/" in url and "/node_modules/" not in url:
        return "sdk"
    if url.endswith("/sample-session.mjs"):
        return "harness"
    if frame["functionName"] in ("(idle)", "(garbage collector)"):
        return frame["functionName"]
    return "other"


def breakdown(profile: dict) -> dict:
    # Count each sample exactly once at the leaf. No double-counting across
    # wrappers. This is a distribution of V8 samples, not CPU or wall time.
    frames = {x["id"]: x["callFrame"] for x in profile["nodes"]}
    samples = profile["samples"]
    counts = Counter(module(frames[i]) for i in samples)
    if len(samples) < 1000 or not counts["cordis"] or not counts["dsh"]:
        raise ValueError("incomplete sample")
    return dict(samples=len(samples), leaves=dict(sorted(counts.items())))


def measure(app: Path, bins: Path, deps: Path, output: Path, rounds: int):
    if (deps / "package-lock.json").read_bytes() != (
        compare.HERE / "../../experiment-one/dsh/package-lock.json"
    ).read_bytes() or not (deps / "node_modules").is_dir():
        raise ValueError("use the pinned DSH installation")
    source = (app / "sessions.mjs").read_text()
    if source != (compare.HERE / "sessions.mjs").read_text():
        raise ValueError("stale session driver")
    script = app / "sample-session.mjs"
    with script.open("x") as writer:
        writer.write(instrument(source))
    try:
        with tempfile.TemporaryDirectory() as td, output.open("x") as dest:
            profile = Path(td) / "profile.json"
            env = dict(os.environ, AIOS_DSH_ROOT=str(deps), NODE_PATH=str(deps / "node_modules"),
                       AIOS_HOST_SAMPLE=str(profile))
            for r in range(rounds):
                for mode in compare.order(r, True):
                    args = [mode] if mode == "direct-index" else [str(bins / "aios-cordis-live"), mode]
                    case = json.loads(subprocess.check_output(
                        ["node", str(script), "1000", *args], timeout=180, env=env,
                    ))
                    if (case["mode"], case["completed"], case["steps"], case["toolCalls"]) != (
                        mode, 1000, 2000, 1000
                    ) or case["controlFrames"] != {
                        "direct-index": 0, "wire-index": 16000, "indexed": 2
                    }[mode]:
                        raise ValueError("unexpected delivery counts")
                    record = breakdown(json.loads(profile.read_bytes()))
                    profile.unlink()
                    record.update(mode=mode, round=r+1, completed=case["completed"])
                    print(json.dumps(record, sort_keys=True), file=dest, flush=True)
    finally:
        script.unlink()
    subprocess.run(["sha256sum", "--quiet", "-c", "SHA256SUMS"], cwd=app.parents[3], check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--rounds", type=int, default=3, choices=range(1, 31))
    parser.add_argument("--dsh", type=Path, default=compare.HERE / "../../experiment-one/dsh")
    args = parser.parse_args()
    if args.output.exists():
        parser.error("choose a new output file")
    with tempfile.TemporaryDirectory(prefix="aios-host-samples-") as work:
        root, binaries = compare.build(args.archive.resolve(), "0.4.0", Path(work))
        measure(root, binaries, args.dsh.resolve(), args.output.resolve(), args.rounds)
