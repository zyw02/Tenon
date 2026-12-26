"""Optional Linux check for short-lived child processes missed by PID sampling."""
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[3]
DEFAULT = ROOT / "runtime"
HOME = Path(os.getenv("PLUGIN_SDK_HOME") or os.getenv("AIOS_LAB_HOME") or (DEFAULT if DEFAULT.is_dir() else ROOT / "target/kernel")).resolve()
COMMANDS = ("load unit-a", "load unit-a", "load unit-b", "render 42", "source",
            "load unit-b2", "render 42", "load rejected", "render 42",
            "remove directory", "load unit-b", "load unit-flow", "load unit-guard",
            "action 13", "action 15", "action 42", "load guard2", "action 42",
            "remove guard", "action 42", "remove flow", "remove reports", "source", "stop")


def check(ok, why):
    if not ok:
        raise RuntimeError(why)


def check_sample(state, pid):
    # The syscall trace establishes absence even on a filtered procfs.
    # Independently check the diagnostics contract for each sample.
    check(state["pid"] == pid, state)
    scanned = state["children_scan_ok"]
    check((scanned is True and state["children"] == []) or
          (scanned is False and state["children"] is None), state)


with tempfile.TemporaryDirectory() as folder:
    trace = Path(folder) / "process.trace"
    out = subprocess.run(
        ["strace", "-qq", "-f", "-e", "trace=process", "-E", f"LD_LIBRARY_PATH={HOME}",
         "-o", str(trace), "./kernel", "./plugins"],
        cwd=HOME, input="\n".join(COMMANDS) + "\n", text=True, check=True,
        stdout=subprocess.PIPE, timeout=30,
    )
    lines = trace.read_text().splitlines()
    calls = [line for line in lines if re.match(r"^\s*\d+\s+(execve(at)?|v?fork|clone3?)\(", line)]
    check(calls and 'execve("./kernel"' in calls[0], calls)
    for line in calls[1:]:
        check(re.match(r"^\s*\d+\s+clone3?\(", line) and "CLONE_THREAD" in line, line)
    check(len(calls) > 1, "expected worker thread creation")
    rows = [json.loads(line) for line in out.stdout.splitlines()]
    check(len(rows) == len(COMMANDS) + 1, rows)
    pid = rows[0]["pid"]
    check(int(calls[0].split()[0]) == pid, "wrong trace target")
    check_sample(rows[0], pid)
    for command, row in zip(COMMANDS, rows[1:]):
        if command == "load rejected":
            check("self-check failed" in row.get("error", ""), row)
        else:
            check("error" not in row, row)
        state = row.get("state", row)
        if "pid" in state:
            check_sample(state, pid)
    check([row["result"] for row in rows if "result" in row] == [
        "Report/item-42", "AIOS", "Report/asset-0042", "Report/asset-0042",
        "denied/v1", "v1/ready|blocked", "v1/ready|v1/Report/item-42",
        "v2/ready|v2/Report/item-42", "not-approved", "standalone"
    ], "unexpected application results")
    check(not rows[-1]["proc_inodes"] and not rows[-1]["mapped"], rows[-1])
    print(f"strace: host PID {pid}, one exec, no child processes, only CLONE_THREAD, all images retired")
