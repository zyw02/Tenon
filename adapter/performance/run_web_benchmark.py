#!/usr/bin/env python3
"""Run native-only and Rust-split DSH Web workloads with resource evidence.

Python is the external orchestrator for both topologies. Native runs exec the
official DSH Node CLI directly; only split runs exec the Rust integration-test
runner. No credential is accepted as a command-line argument or written to
metadata. Build the split test binary before invoking this script so Cargo
compilation is never included in startup or latency measurements.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from analyze_results import analyze_run
from proc_sampler import ProcessTreeSampler
from web_workloads import COMPONENTS, prepare

DUMMY_KEY = "unified-adapter-m0-not-a-credential"
FETCH_MARKER = "AIOS_BENCH_FETCH_BODY_OK_7F3A9C"


def atomic_json(path: Path, value: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(path.suffix + ".tmp")
    temporary.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    os.replace(temporary, path)


def wait_json(path: Path, process: subprocess.Popen[Any], timeout: float) -> dict[str, Any]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except FileNotFoundError:
            pass
        except json.JSONDecodeError:
            # Writers use rename, but a reader may still catch a replacement race.
            pass
        if path.name != "result.json" and (path.parent / "result.json").exists():
            raise RuntimeError(f"benchmark ended before {path.name}")
        if process.poll() is not None:
            raise RuntimeError(f"process exited with code {process.returncode} before {path.name}")
        time.sleep(0.05)
    raise TimeoutError(f"timed out waiting for {path}")


def wait_ready(
    control: Path, process: subprocess.Popen[Any], architecture: str, timeout: float
) -> dict[str, Any]:
    ready = wait_json(control / "ready.json", process, timeout)
    if ready.get("profile") != "web" or not ready.get("webApp") or not ready.get("webServer"):
        raise RuntimeError(f"not an official ready Web host: {ready}")
    if architecture == "split":
        assembled = wait_json(control / "assembled.json", process, timeout)
        if (assembled.get("pid") != process.pid or not ready.get("pid")
                or assembled.get("providerPid") != ready["pid"]):
            raise RuntimeError("split assembly does not match the launched runner and ready Web host")
    elif ready.get("pid") != process.pid:
        raise RuntimeError("native ready PID is not the directly launched Node process")
    return ready


def start_workload(
    control: Path,
    process: subprocess.Popen[Any],
    sampler: ProcessTreeSampler,
    warmup: int,
    idle_seconds: float,
    timeout: float,
) -> None:
    sampler.set_phase("idle")
    time.sleep(idle_seconds)
    sampler.set_phase("warmup" if warmup else "measured")
    (control / "start").touch()
    if warmup:
        wait_json(control / "measured.json", process, timeout)
        sampler.set_phase("measured")
        (control / "measure").touch()


def process_record(pid: int) -> dict[str, Any] | None:
    try:
        text = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8", errors="replace")
        fields = text[text.rfind(")") + 2 :].split()
        state = fields[0]
        if state in ("Z", "X"):
            return None
        return {"state": state, "pgrp": int(fields[2]), "starttime": int(fields[19])}
    except (OSError, IndexError, ValueError):
        return None


def alive_tracked(identities: dict[int, int | None]) -> list[int]:
    alive = []
    for pid, starttime in identities.items():
        record = process_record(pid)
        if record is not None and (starttime is None or record["starttime"] == starttime):
            alive.append(pid)
    return sorted(alive)


def process_group_members(pgid: int) -> list[int]:
    members = []
    for entry in os.scandir("/proc"):
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        record = process_record(pid)
        if record is not None and record["pgrp"] == pgid:
            members.append(pid)
    return sorted(members)


def remaining_processes(
    process: subprocess.Popen[Any], identities: dict[int, int | None]
) -> list[int]:
    return sorted(set(alive_tracked(identities)) | set(process_group_members(process.pid)))


def observed_identities(
    sampler: ProcessTreeSampler | None, root_pid: int
) -> dict[int, int | None]:
    identities: dict[int, int | None] = {root_pid: None}
    if sampler is not None:
        for sample in sampler.samples:
            for process in sample.get("processes", []):
                identities[int(process["pid"])] = process.get("starttime_ticks")
    return identities


def terminate_group(
    process: subprocess.Popen[Any],
    identities: dict[int, int | None],
    *,
    grace_seconds: float = 15,
) -> dict[str, Any]:
    # Signal the whole private group even if the leader already exited: its
    # children may still be alive and may have ignored SIGTERM.
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        process.wait(timeout=grace_seconds)
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    if process.poll() is None:
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pass
    # A descendant that changed process groups is killed only after verifying
    # the starttime captured by the sampler, preventing PID-reuse kills.
    for pid in alive_tracked(identities):
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    time.sleep(0.2)
    remaining = remaining_processes(process, identities)
    return {
        "returncode": process.returncode,
        "remainingPids": remaining,
        "clean": not remaining,
    }


def open_private(path: Path) -> Any:
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    return os.fdopen(descriptor, "w", encoding="utf-8")


class FetchHandler(BaseHTTPRequestHandler):
    requests: list[dict[str, Any]] = []

    def do_GET(self) -> None:  # noqa: N802 - stdlib HTTP handler API
        body = f"native local HTTP fixture\n{FETCH_MARKER}\n".encode()
        type(self).requests.append({"time": time.time(), "path": self.path})
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, _format: str, *_args: Any) -> None:
        return


def read_credential(mode: str) -> str:
    if mode != "real":
        return DUMMY_KEY
    credential_file = os.environ.get("AIOS_DEEPSEEK_CREDENTIAL_FILE")
    if credential_file:
        path = Path(credential_file)
        info = path.stat()
        if not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600:
            raise PermissionError("credential file must be a regular file with mode 0600")
        if info.st_uid != os.getuid():
            raise PermissionError("credential file must be owned by the current user")
        value = path.read_text(encoding="utf-8").strip()
    else:
        value = os.environ.get("DEEPSEEK_API_KEY", "").strip()
    if not value:
        raise RuntimeError(
            "real mode requires DEEPSEEK_API_KEY or AIOS_DEEPSEEK_CREDENTIAL_FILE (0600)"
        )
    return value


def split_binary() -> Path:
    override = os.environ.get("AIOS_BENCH_SPLIT_BINARY")
    if override:
        path = Path(override)
        if path.is_file() and os.access(path, os.X_OK):
            return path
        raise FileNotFoundError(f"split runner is not executable: {path}")
    target = Path(os.environ.get("CARGO_TARGET_DIR", "/tmp/unified-adapter-target"))
    candidates = [
        path
        for path in (target / "debug/deps").glob("web_performance-*")
        if path.is_file() and os.access(path, os.X_OK)
    ]
    if len(candidates) != 1:
        raise RuntimeError(
            f"expected exactly one web-performance test binary, found {len(candidates)}; "
            "build with cargo test --test web-performance --no-run or set AIOS_BENCH_SPLIT_BINARY"
        )
    return candidates[0]


def environment_metadata(repo: Path, dsh_root: Path, node: Path) -> dict[str, Any]:
    package = json.loads((dsh_root / "node_modules/@deepseek-ai/dsh/package.json").read_text())
    meminfo = Path("/proc/meminfo").read_text().splitlines()[0]
    cpu = "unknown"
    for line in Path("/proc/cpuinfo").read_text().splitlines():
        if line.startswith("model name"):
            cpu = line.split(":", 1)[1].strip()
            break
    return {
        "gitHead": subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip(),
        "gitStatus": subprocess.check_output(["git", "-C", str(repo), "status", "--short"], text=True).splitlines(),
        "dshVersion": package["version"],
        "nodeVersion": subprocess.check_output([str(node), "--version"], text=True).strip(),
        "pythonVersion": platform.python_version(),
        "platform": platform.platform(),
        "cpu": cpu,
        "meminfo": meminfo,
        "rustToolchain": os.environ.get("RUSTUP_TOOLCHAIN"),
    }


def run_one(
    *,
    repo: Path,
    dsh_root: Path,
    adapter_root: Path,
    node: Path,
    component: str,
    mode: str,
    architecture: str,
    output: Path,
    fetch_url: str,
    warmup: int,
    iterations: int,
    idle_seconds: float,
    timeout: float,
    credential: str,
) -> dict[str, Any]:
    run_dir = output / mode / component / architecture
    run_dir.mkdir(parents=True, exist_ok=False)
    metadata = prepare(
        component,
        mode,
        architecture,
        run_dir,
        dsh_root,
        adapter_root,
        fetch_url,
        warmup_count=warmup,
        iteration_count=iterations,
    )
    control = Path(metadata["control_dir"])
    work = Path(metadata["work_dir"])
    home = Path(metadata["home_dir"])
    overlay = Path(metadata["overlay_path"])
    env = os.environ.copy()
    interop_root = (
        Path(tempfile.mkdtemp(prefix="unified-adapter-wp-")) if architecture == "split" else None
    )
    env.update(
        {
            "DSH_HOME": str(home),
            "AIOS_DSH_ROOT": str(dsh_root),
            "DEEPSEEK_API_KEY": credential,
            "DSH_TELEMETRY_MODE": "DISABLED",
            "AIOS_DSH_MOCK_REQUESTS_FILE": str(control / "model-requests.jsonl"),
            "AIOS_DSH_MOCK_READ_PATH": str(work / "marker.txt"),
            "AIOS_DSH_MOCK_FINAL_TEXT": "AIOS_BENCH_DONE",
            "AIOS_BENCH_COMPONENT": component,
            "AIOS_BENCH_OVERLAY": str(overlay),
            "AIOS_BENCH_HOME": str(home),
            "AIOS_BENCH_WORK": str(work),
            "AIOS_BENCH_CONTROL_DIR": str(control),
            **(
                {"AIOS_BENCH_INTEROP_ROOT": str(interop_root)}
                if interop_root is not None
                else {}
            ),
        }
    )
    if architecture == "native":
        command = [
            str(node),
            str(dsh_root / "node_modules/@deepseek-ai/dsh/lib/bin.js"),
            "--profile",
            "web",
            "--patch",
            str(overlay),
            "--no-open",
            "--port",
            "0",
        ]
    else:
        command = [
            str(split_binary()),
            "benchmark_split_runner",
            "--ignored",
            "--exact",
            "--nocapture",
        ]
    metadata["command"] = command
    metadata["orchestratorPid"] = os.getpid()
    atomic_json(run_dir / "metadata.json", metadata)

    stdout = open_private(run_dir / "stdout.log")
    stderr = open_private(run_dir / "stderr.log")
    process: subprocess.Popen[Any] | None = None
    sampler: ProcessTreeSampler | None = None
    launch_started = time.monotonic()
    outcome: dict[str, Any] = {
        "component": component,
        "mode": mode,
        "architecture": architecture,
        "runDir": str(run_dir),
        "orchestrationOk": False,
    }
    pending_raise: BaseException | None = None
    try:
        process = subprocess.Popen(
            command,
            cwd=work,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=stdout,
            stderr=stderr,
            start_new_session=True,
        )
        sampler = ProcessTreeSampler(process.pid, output=control / "resources.jsonl")
        sampler.start()
        outcome["ready"] = wait_ready(control, process, architecture, min(timeout, 180))
        outcome["startupMs"] = (time.monotonic() - launch_started) * 1000
        start_workload(control, process, sampler, warmup, idle_seconds, timeout)
        result = wait_json(control / "result.json", process, timeout)
        sampler.set_phase("post")
        time.sleep(1)
        identities = observed_identities(sampler, process.pid)
        if architecture == "split":
            process.wait(timeout=120)
            host_result = json.loads((control / "host-result.json").read_text(encoding="utf-8"))
            remaining = remaining_processes(process, identities)
            split_clean = (
                process.returncode == 0
                and host_result.get("processesClean") is True
                and host_result.get("socketsClean") is True
                and not remaining
            )
            if split_clean:
                cleanup = {
                    "returncode": process.returncode,
                    "remainingPids": [],
                    "clean": True,
                    "hostResult": host_result,
                }
            else:
                cleanup = terminate_group(process, identities)
                cleanup["clean"] = False
                cleanup["hostResult"] = host_result
                cleanup["remainingBeforeForcedCleanup"] = remaining
        else:
            cleanup = terminate_group(process, identities)
        outcome["cleanup"] = cleanup
        outcome["driverResult"] = result
        resource_summary = sampler.stop()
        resource_summary.pop("samples", None)
        outcome["resources"] = resource_summary
        atomic_json(control / "resource-summary.json", resource_summary)
        outcome["processNames"] = sorted(
            {
                p["comm"]
                for sample in sampler.samples
                for p in sample.get("processes", [])
            }
        )
        outcome["observedPids"] = sorted(observed_identities(sampler, process.pid))
        outcome["orchestrationOk"] = cleanup["clean"]
    except BaseException as error:
        outcome["error"] = f"{type(error).__name__}: {error}"
        outcome["interrupted"] = not isinstance(error, Exception)
        if not isinstance(error, Exception):
            pending_raise = error
        if process is not None:
            outcome["cleanup"] = terminate_group(
                process, observed_identities(sampler, process.pid)
            )
        if sampler is not None:
            try:
                resource_summary = sampler.stop()
                resource_summary.pop("samples", None)
                outcome["resources"] = resource_summary
                atomic_json(control / "resource-summary.json", resource_summary)
            except Exception as sampler_error:
                outcome["samplerError"] = str(sampler_error)
    finally:
        stdout.close()
        stderr.close()
        if interop_root is not None and outcome.get("cleanup", {}).get("clean") is True:
            shutil.rmtree(interop_root, ignore_errors=True)

    try:
        outcome["analysis"] = analyze_run(metadata, control)
        valid_measured = (
            outcome["analysis"]["aggregates"]["measured"]["valid"]["count"]
        )
        outcome["functionalOk"] = (
            outcome["analysis"].get("valid") is True and valid_measured == iterations
        )
    except Exception as error:
        outcome["analysisError"] = f"{type(error).__name__}: {error}"
        outcome["orchestrationOk"] = False
        outcome["functionalOk"] = False
    outcome["suitePass"] = outcome["orchestrationOk"] and outcome["functionalOk"]
    atomic_json(run_dir / "run-result.json", outcome)
    if pending_raise is not None:
        raise pending_raise
    return outcome


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--components", nargs="+", default=["all"])
    parser.add_argument("--modes", nargs="+", choices=("real", "mock"), default=["mock"])
    parser.add_argument("--architectures", nargs="+", choices=("native", "split"), default=["native", "split"])
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--iterations", type=int, default=10)
    parser.add_argument("--idle-seconds", type=float, default=3)
    parser.add_argument("--timeout", type=float, default=1800)
    return parser.parse_args()


def _main_impl() -> int:
    args = parse_args()
    if args.warmup < 0 or args.iterations < 1:
        raise ValueError("warmup must be >= 0 and iterations >= 1")
    components = COMPONENTS if args.components == ["all"] else args.components
    unknown = set(components) - set(COMPONENTS)
    if unknown:
        raise ValueError(f"unknown components: {sorted(unknown)}")
    repo = Path(__file__).resolve().parents[2]
    adapter_root = repo / "adapter"
    dsh_root = Path(os.environ.get("AIOS_DSH_ROOT", repo.parent / "dsh-releases/0.3.0-rc.4"))
    node = Path(os.environ.get("AIOS_NODE", "/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node"))
    if not node.is_file():
        raise FileNotFoundError(node)
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    environment = environment_metadata(repo, dsh_root, node)
    environment["runId"] = uuid.uuid4().hex
    environment["requested"] = {
        "components": components,
        "modes": args.modes,
        "architectures": args.architectures,
        "warmup": args.warmup,
        "iterations": args.iterations,
        "idleSeconds": args.idle_seconds,
    }
    atomic_json(output / "environment.json", environment)

    server = ThreadingHTTPServer(("127.0.0.1", 0), FetchHandler)
    FetchHandler.requests = []
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    fetch_url = f"http://127.0.0.1:{server.server_port}/ok"
    records = []
    try:
        for mode in args.modes:
            credential = read_credential(mode)
            for component_index, component in enumerate(components):
                # Alternate topology order per component to reduce systematic
                # thermal/time trends without ever running them concurrently.
                architectures = list(args.architectures)
                if component_index % 2 == 1:
                    architectures.reverse()
                for architecture in architectures:
                    print(f"RUN {mode} {component} {architecture}", flush=True)
                    record = run_one(
                        repo=repo,
                        dsh_root=dsh_root,
                        adapter_root=adapter_root,
                        node=node,
                        component=component,
                        mode=mode,
                        architecture=architecture,
                        output=output,
                        fetch_url=fetch_url,
                        warmup=args.warmup,
                        iterations=args.iterations,
                        idle_seconds=args.idle_seconds,
                        timeout=args.timeout,
                        credential=credential,
                    )
                    records.append(record)
                    atomic_json(output / "suite.json", {"environment": environment, "runs": records})
                    analysis = record.get("analysis", {})
                    measured = analysis.get("aggregates", {}).get("measured", {}).get("valid", {})
                    print(
                        f"DONE {mode} {component} {architecture}: "
                        f"orchestration={record.get('orchestrationOk')} "
                        f"functional={record.get('functionalOk')} "
                        f"valid={measured.get('count')} error={record.get('error')}",
                        flush=True,
                    )
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
    atomic_json(output / "suite.json", {"environment": environment, "runs": records})
    failed = [r for r in records if not r.get("suitePass")]
    print(f"Suite complete: {len(records)} runs, {len(failed)} orchestration/functional failures")
    return 1 if failed else 0


def main() -> int:
    previous_handler = signal.getsignal(signal.SIGTERM)

    def terminate(signum: int, _frame: Any) -> None:
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, terminate)
    try:
        return _main_impl()
    finally:
        signal.signal(signal.SIGTERM, previous_handler)


if __name__ == "__main__":
    raise SystemExit(main())
