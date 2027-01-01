"""Failure-path tests for the external benchmark orchestrator."""

from __future__ import annotations

import json
import os
import signal
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

from proc_sampler import ProcessTreeSampler  # noqa: E402
from run_web_benchmark import (  # noqa: E402
    main,
    observed_identities,
    open_private,
    process_record,
    start_workload,
    terminate_group,
    wait_ready,
)


class OrchestratorTests(unittest.TestCase):
    def test_split_readiness_requires_the_launched_assembly(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            control = Path(directory)
            process = Mock(pid=12)
            process.poll.return_value = None
            ready = {"pid": 13, "profile": "web", "webApp": True, "webServer": True}
            (control / "ready.json").write_text(json.dumps(ready))
            with self.assertRaisesRegex(TimeoutError, "assembled.json"):
                wait_ready(control, process, "split", 0.02)
            for runner, provider in [(11, 13), (12, 14)]:
                (control / "assembled.json").write_text(json.dumps({"pid": runner, "providerPid": provider}))
                with self.assertRaisesRegex(RuntimeError, "split assembly"):
                    wait_ready(control, process, "split", 1)
            (control / "assembled.json").write_text(json.dumps({"pid": 12, "providerPid": 13}))
            self.assertEqual(wait_ready(control, process, "split", 1), ready)

    def test_zero_idle_phase_barriers_with_and_without_warmup(self) -> None:
        for warmup in (0, 1):
            with self.subTest(warmup=warmup), tempfile.TemporaryDirectory() as directory:
                control = Path(directory)
                phases = []
                sampler = Mock()
                sampler.set_phase.side_effect = lambda name: phases.append(
                    (name, (control / "start").exists(), (control / "measure").exists())
                )
                if warmup:
                    (control / "measured.json").write_text('{"measuredAt": 123}')
                start_workload(control, Mock(), sampler, warmup, 0, 1)
                expected = [("idle", False, False)]
                if warmup:
                    expected.append(("warmup", False, False))
                expected.append(("measured", bool(warmup), False))
                self.assertEqual(phases, expected)
                self.assertTrue((control / "start").exists())
                self.assertEqual((control / "measure").exists(), bool(warmup))

    def test_missing_measured_marker_does_not_release_jobs(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            control = Path(directory)
            process = Mock()
            process.poll.return_value = None
            with self.assertRaisesRegex(TimeoutError, "measured.json"):
                start_workload(control, process, Mock(), 1, 0, 0.02)
            self.assertFalse((control / "measure").exists())

    def test_private_logs_are_owner_only(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "stdout.log"
            with open_private(path) as handle:
                handle.write("token=<local-only>\n")
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)

    def test_forced_cleanup_covers_group_and_tracked_cross_group_child(self) -> None:
        child_script = (
            "import json,signal,subprocess,time; "
            "one=subprocess.Popen(['sleep','100']); "
            "two=subprocess.Popen(['setsid','sleep','100']); "
            "print(json.dumps([one.pid,two.pid]),flush=True); "
            "signal.signal(signal.SIGTERM,signal.SIG_IGN); time.sleep(100)"
        )
        process = subprocess.Popen(
            [sys.executable, "-c", child_script],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            start_new_session=True,
        )
        children: list[int] = []
        sampler = ProcessTreeSampler(process.pid, interval=0.05)
        try:
            assert process.stdout is not None
            children = json.loads(process.stdout.readline())
            sampler.start()
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                identities = observed_identities(sampler, process.pid)
                if all(pid in identities for pid in children):
                    break
                time.sleep(0.05)
            identities = observed_identities(sampler, process.pid)
            self.assertTrue(all(pid in identities for pid in children))
            result = terminate_group(process, identities, grace_seconds=0.2)
            self.assertTrue(result["clean"], result)
            self.assertEqual(result["remainingPids"], [])
        finally:
            sampler.stop()
            if process.stdout is not None:
                process.stdout.close()
            if process.poll() is None:
                process.kill()
                process.wait(timeout=5)
            for pid in children:
                try:
                    os.kill(pid, 9)
                except ProcessLookupError:
                    pass

    def test_sigint_and_sigterm_clean_detached_native_web(self) -> None:
        script = Path(__file__).resolve().with_name("run_web_benchmark.py")
        for sig in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=sig), tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "suite"
                process = subprocess.Popen(
                    [
                        sys.executable,
                        str(script),
                        "--components",
                        "tool-fs",
                        "--architectures",
                        "native",
                        "--iterations",
                        "1",
                        "--idle-seconds",
                        "100",
                        "--output",
                        str(output),
                    ],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    start_new_session=True,
                )
                native_pid = None
                try:
                    ready = output / "mock/tool-fs/native/control/ready.json"
                    deadline = time.monotonic() + 90
                    while time.monotonic() < deadline and not ready.exists():
                        if process.poll() is not None:
                            self.fail(f"orchestrator exited early with {process.returncode}")
                        time.sleep(0.05)
                    self.assertTrue(ready.exists(), "native Web did not become ready")
                    native_pid = json.loads(ready.read_text())["pid"]
                    self.assertIsNotNone(process_record(native_pid))
                    os.kill(process.pid, sig)
                    process.wait(timeout=30)
                    self.assertNotEqual(process.returncode, 0)
                    deadline = time.monotonic() + 10
                    while time.monotonic() < deadline and process_record(native_pid) is not None:
                        time.sleep(0.05)
                    self.assertIsNone(process_record(native_pid), "native Web survived orchestrator cancellation")
                    result_path = output / "mock/tool-fs/native/run-result.json"
                    result = json.loads(result_path.read_text())
                    self.assertTrue(result["cleanup"]["clean"], result)
                    self.assertTrue(result["interrupted"])
                    self.assertFalse(result["suitePass"])
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait(timeout=5)
                    if native_pid is not None and process_record(native_pid) is not None:
                        try:
                            os.killpg(native_pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass

    def test_main_exit_status_includes_functional_failure(self) -> None:
        base_record = {
            "orchestrationOk": True,
            "analysis": {"aggregates": {"measured": {"valid": {"count": 1}}}},
        }
        for suite_pass, expected in ((False, 1), (True, 0)):
            with self.subTest(suite_pass=suite_pass), tempfile.TemporaryDirectory() as directory:
                record = {
                    **base_record,
                    "functionalOk": suite_pass,
                    "suitePass": suite_pass,
                }
                argv = [
                    "run_web_benchmark.py",
                    "--components",
                    "tool-fs",
                    "--architectures",
                    "native",
                    "--output",
                    str(Path(directory) / "suite"),
                ]
                with (
                    patch("sys.argv", argv),
                    patch("run_web_benchmark.environment_metadata", return_value={}),
                    patch("run_web_benchmark.run_one", return_value=record),
                ):
                    self.assertEqual(main(), expected)


if __name__ == "__main__":
    unittest.main()
