"""Attribution only. Add error counters to a private copy of the old caller.
The kernel, tool, thread count, scheduler, quota and timing code are unchanged.
Never use this build for reported latency, throughput or footprint.
"""
import argparse
import asyncio
import csv
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

from run import agent, summary


def instrument(old, dest):
    shutil.copytree(old, dest)
    path = dest / "agent/src/entry.rs"
    original = '''    let _ = ctx.spawn_task("agent turn", move |task| {
        task.with_services(move |ctx| work.run(ctx))?;
        Ok(())
    });'''
    diagnostic = original.replace("let _ = ", "if let Err(error) = ")[:-1] + ''' {
        match error {
            aios_kernel::CallError::TaskLimit(64) => &TASK_LIMIT_64,
            aios_kernel::CallError::TaskStart(_) => &TASK_START,
            _ => &OTHER,
        }.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }'''
    body = path.read_text()
    if body.count(original) != 1:
        raise RuntimeError("not the measured baseline")
    counters = "\n".join(
        f"pub static {name}: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);"
        for name in ("TASK_LIMIT_64", "TASK_START", "OTHER"))
    path.write_text(body.replace(original, diagnostic) + "\n" + counters + "\n")
    main = dest / "verification/concurrency/src/main.rs"
    marker = 'json!({"n":n,"idle":idle'
    before = main.read_text()
    assert before.count(marker) == 1
    main.write_text(before.replace(marker, '''json!({"errors_in_caller":[
        aios_agent::TASK_LIMIT_64.load(Ordering::Relaxed),
        aios_agent::TASK_START.load(Ordering::Relaxed),
        aios_agent::OTHER.load(Ordering::Relaxed)],"n":n,"idle":idle'''))
    for src in (old / "src").rglob("*.rs"):
        assert src.read_bytes() == (dest / src.relative_to(old)).read_bytes()


async def main():
    p = argparse.ArgumentParser()
    p.add_argument("build", type=Path)
    p.add_argument("trace", type=Path)
    p.add_argument("output", type=Path)
    opt = p.parse_args()
    if not __debug__:
        p.error("run without -O")
    with tempfile.TemporaryDirectory() as tmp:
        dest = Path(tmp) / "old"
        instrument(opt.build / "old", dest)
        target = Path(os.getenv("CARGO_TARGET_DIR", Path(tmp) / "target")).resolve()
        subprocess.run(["cargo", "build", "--release", "--locked", "--target-dir", target,
                        "--manifest-path", dest / "verification/concurrency/Cargo.toml"], check=True)
        exe = target / "release/aios-scheduling-probe"
        digest = hashlib.sha256(exe.read_bytes()).hexdigest()
        with opt.output.open("x") as out:
            w = csv.writer(out)
            w.writerow(["case", "mode", "n", "round", "success", "failed", "task_limit_64",
                        "thread_start_error", "other_submission_error", "unattributed", "sha256"])
            for case, trace, modes in [("cpu", opt.trace, ["before","window"]), ("http", None, ["before"])]:
                for mode in modes:
                    for n in (1000, 2000):
                        for i in range(3):
                            result = await agent(exe, mode, n, 250, False, trace)
                            raw = summary(result)
                            counts = result["errors_in_caller"]
                            w.writerow([case, mode, n, i, raw["ok"], raw["error"], *counts,
                                        raw["error"] - sum(counts), digest])
                            out.flush()


if __name__ == "__main__":
    asyncio.run(main())
