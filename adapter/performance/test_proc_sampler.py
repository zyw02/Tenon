"""Tests for proc_sampler (run with python3.12 -m unittest discover in this dir)."""

from __future__ import annotations

import io
import json
import os
import select
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import proc_sampler  # noqa: E402
from proc_sampler import (  # noqa: E402
    DEFAULT_PHASES,
    ProcessTreeSampler,
    collect_process_tree,
    parse_smaps_rollup,
    parse_stat,
    summarize_samples,
)


def make_stat_line(
    pid: int,
    comm: str,
    state: str = "S",
    ppid: int = 1,
    utime: int = 10,
    stime: int = 5,
    starttime: int = 1000,
    rss_pages: int = 250,
) -> str:
    # Fields 5..21 and 25..52 filled with plausible dummy values.
    tail_fields = [
        0,  # 5 pgrp
        0,  # 6 session
        0,  # 7 tty_nr
        0,  # 8 tpgid
        0,  # 9 flags
        0,  # 10 minflt
        0,  # 11 cminflt
        0,  # 12 majflt
        0,  # 13 cmajflt
        utime,  # 14 utime
        stime,  # 15 stime
        0,  # 16 cutime
        0,  # 17 cstime
        20,  # 18 priority
        0,  # 19 nice
        1,  # 20 num_threads
        0,  # 21 itrealvalue
        starttime,  # 22 starttime
        4096000,  # 23 vsize
        rss_pages,  # 24 rss
    ]
    rest = " ".join(str(v) for v in tail_fields)
    return f"{pid} ({comm}) {state} {ppid} {rest} 0 0 0 0 0\n"


def make_smaps(rss: int = 1000, pss: int = 600) -> str:
    lines = [
        "55db4d9dd000-7ffe2e8ba000 ---p 00000000 00:00 0 [rollup]",
        f"Rss: {rss} kB",
        f"Pss: {pss} kB",
        "Shared_Clean: 100 kB",
        "Private_Clean: 900 kB",
    ]
    return "\n".join(lines) + "\n"


class ParseStatTests(unittest.TestCase):
    def test_parses_standard_fields(self) -> None:
        stat = parse_stat(make_stat_line(42, "python3", "R", ppid=7, utime=30, stime=12, starttime=999, rss_pages=100))
        self.assertEqual(stat["pid"], 42)
        self.assertEqual(stat["comm"], "python3")
        self.assertEqual(stat["state"], "R")
        self.assertEqual(stat["ppid"], 7)
        self.assertEqual(stat["utime"], 30)
        self.assertEqual(stat["stime"], 12)
        self.assertEqual(stat["starttime"], 999)
        self.assertEqual(stat["rss_pages"], 100)

    def test_comm_with_spaces_and_parentheses(self) -> None:
        stat = parse_stat(make_stat_line(77, "weird (worker) name )x", ppid=3))
        self.assertEqual(stat["pid"], 77)
        self.assertEqual(stat["comm"], "weird (worker) name )x")
        self.assertEqual(stat["ppid"], 3)

    def test_malformed_lines_raise_valueerror(self) -> None:
        for bad in ("", "not a stat", "123 no-parens S 1", "abc (x) S 1 0 0", "123 ()", "123 (x) S"):
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    parse_stat(bad)


class ParseSmapsTests(unittest.TestCase):
    def test_extracts_rss_and_pss_kib(self) -> None:
        self.assertEqual(parse_smaps_rollup(make_smaps(rss=2048, pss=512)), (2048, 512))

    def test_missing_pss_returns_none(self) -> None:
        rss, pss = parse_smaps_rollup("Rss: 100 kB\nShared_Clean: 10 kB\n")
        self.assertEqual((rss, pss), (100, None))


class FakeProcTests(unittest.TestCase):
    """Deterministic process-tree and race tests against a fake proc root."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.proc_root = Path(self._tmp.name)

    def write_proc(
        self,
        pid: int,
        ppid: int,
        *,
        state: str = "S",
        comm: str = "proc",
        starttime: int | None = None,
        rss_pages: int = 100,
        smaps: str | None = None,
    ) -> Path:
        pdir = self.proc_root / str(pid)
        pdir.mkdir(parents=True, exist_ok=True)
        (pdir / "stat").write_text(
            make_stat_line(
                pid,
                comm,
                state=state,
                ppid=ppid,
                starttime=starttime if starttime is not None else 1000 + pid,
                rss_pages=rss_pages,
            )
        )
        if smaps is not None:
            (pdir / "smaps_rollup").write_text(smaps)
        else:
            (pdir / "smaps_rollup").write_text(make_smaps())
        return pdir

    def test_tree_topology_skips_z_and_x_keeps_zombie_children(self) -> None:
        # 1 is unrelated parent; 100 is root; 101 child; 102 grandchild;
        # 104 zombie child (excluded) with live child 105 (included);
        # 106 dead X (excluded); 999 unrelated outside tree (excluded).
        self.write_proc(1, 0, smaps=make_smaps(rss=500, pss=200))
        self.write_proc(100, 1, smaps=make_smaps(rss=1000, pss=400))
        self.write_proc(101, 100, smaps=make_smaps(rss=2000, pss=800))
        self.write_proc(102, 101, smaps=make_smaps(rss=3000, pss=1200))
        self.write_proc(104, 100, state="Z", smaps=make_smaps(rss=999, pss=999))
        self.write_proc(105, 104, smaps=make_smaps(rss=4000, pss=1600))
        self.write_proc(106, 100, state="X", smaps=make_smaps(rss=888, pss=888))
        self.write_proc(999, 1, smaps=make_smaps(rss=7777, pss=7777))

        procs, observed = collect_process_tree(100, proc_root=self.proc_root)
        self.assertEqual(observed, 1100)
        self.assertEqual([p["pid"] for p in procs], [100, 101, 102, 105])
        self.assertEqual(sum(p["rss_kib"] for p in procs), 10000)
        self.assertEqual(sum(p["pss_kib"] for p in procs), 4000)
        for p in procs:
            self.assertNotIn(p["state"], ("Z", "X"))
            self.assertEqual(set(p) >= {
                "pid", "ppid", "comm", "rss_kib", "pss_kib", "cpu_ticks",
                "utime_ticks", "stime_ticks",
            }, True)

    def test_missing_root_returns_empty(self) -> None:
        self.write_proc(999, 1)
        procs, _ = collect_process_tree(12345, proc_root=self.proc_root)
        self.assertEqual(procs, [])

    def test_root_pid_reuse_guard_rejects_reused_root(self) -> None:
        self.write_proc(100, 1, starttime=5000)
        procs, observed = collect_process_tree(100, proc_root=self.proc_root, root_starttime=4000)
        self.assertEqual(procs, [])
        self.assertEqual(observed, 4000)

    def test_mid_sample_pid_reuse_and_exit_are_skipped(self) -> None:
        p100 = self.write_proc(100, 1, smaps=make_smaps(rss=1000, pss=400))
        p101 = self.write_proc(101, 100, smaps=make_smaps(rss=2000, pss=800))
        p102 = self.write_proc(102, 100, smaps=make_smaps(rss=3000, pss=1200))

        original_read_text = proc_sampler._read_text

        def racing_read_text(path: Path) -> str:
            path = Path(path)
            # 101 gets its PID reused right after we read its smaps_rollup.
            if path == p101 / "smaps_rollup":
                content = original_read_text(path)
                (p101 / "stat").write_text(make_stat_line(101, "new", ppid=100, starttime=77777))
                return content
            # 102 vanishes before smaps_rollup is read.
            if path == p102 / "smaps_rollup":
                (p102 / "stat").unlink()
                raise FileNotFoundError(str(path))
            return original_read_text(path)

        with mock.patch.object(proc_sampler, "_read_text", side_effect=racing_read_text):
            procs, _ = collect_process_tree(100, proc_root=self.proc_root)

        self.assertEqual([p["pid"] for p in procs], [100])
        self.assertEqual(procs[0]["rss_kib"], 1000)

    def test_smaps_permission_error_falls_back_to_stat_rss(self) -> None:
        self.write_proc(100, 1, rss_pages=50)
        original_read_text = proc_sampler._read_text

        def deny_smaps(path: Path) -> str:
            path = Path(path)
            if path.name == "smaps_rollup":
                raise PermissionError("denied")
            return original_read_text(path)

        with mock.patch.object(proc_sampler, "_read_text", side_effect=deny_smaps):
            procs, _ = collect_process_tree(100, proc_root=self.proc_root, page_size_kib=4)
            sampler = ProcessTreeSampler(100, proc_root=self.proc_root)
            sampler._sample_once()
            self.assertTrue(sampler.samples[0]["total_pss_partial"])
            self.assertIsNone(sampler.samples[0]["total_pss_kib"])
            self.assertIsNone(sampler.summary()["phases"]["startup"]["pss_kib"]["max"])

        self.assertEqual(len(procs), 1)
        self.assertEqual(procs[0]["rss_kib"], 200)
        self.assertIsNone(procs[0]["pss_kib"])

    def test_sampler_records_jsonl_samples_for_fake_tree(self) -> None:
        self.write_proc(100, 1, smaps=make_smaps(rss=1000, pss=400))
        self.write_proc(101, 100, smaps=make_smaps(rss=500, pss=200))

        out = io.StringIO()
        sampler = ProcessTreeSampler(100, interval=0.02, output=out, proc_root=self.proc_root)
        sampler.start()
        try:
            time.sleep(0.06)
            sampler.set_phase("idle")
            time.sleep(0.05)
        finally:
            summary = sampler.stop()

        self.assertIsNone(sampler.error)
        lines = [line for line in out.getvalue().splitlines() if line]
        self.assertEqual(len(lines), len(sampler.samples))
        self.assertGreaterEqual(len(lines), 2)
        parsed = [json.loads(line) for line in lines]
        self.assertTrue(any(s["phase"] == "idle" for s in parsed))
        first = parsed[0]
        self.assertEqual(first["total_rss_kib"], 1500)
        self.assertEqual(first["total_pss_kib"], 600)
        self.assertEqual(first["process_count"], 2)
        self.assertEqual(summary["samples"], sampler.samples)


class SummarizeTests(unittest.TestCase):
    def _sample(self, phase: str, mono: float, rss: int, pss: int, procs: list[tuple[int, int, int]]) -> dict:
        # procs entries are (pid, rss_kib, cpu_ticks)
        return {
            "wall_time": 1700000000.0 + mono,
            "monotonic": mono,
            "phase": phase,
            "process_count": len(procs),
            "total_rss_kib": rss,
            "total_pss_kib": pss,
            "processes": [
                {
                    "pid": pid,
                    "ppid": 1,
                    "comm": "sleep",
                    "rss_kib": prss,
                    "pss_kib": prss // 2,
                    "cpu_ticks": cpu,
                    "starttime_ticks": 100,
                }
                for pid, prss, cpu in procs
            ],
        }

    def test_cpu_deltas_use_monotonic_order_before_grouping(self) -> None:
        points = [("startup", 10), ("idle", 20), ("warmup", 70), ("measured", 90),
                  ("post", 100), ("measured", 105), ("post", 600)]
        samples = [self._sample(phase, t, 100, 50, [(10, 100, cpu)])
                   for t, (phase, cpu) in enumerate(points)]
        samples[-1]["processes"][0]["starttime_ticks"] += 1  # reused PID
        samples.reverse()
        summary = summarize_samples(samples, clk_tck=100)
        self.assertEqual(summary["samples"], samples)
        for phase, expected in [("startup", 0), ("idle", 10), ("warmup", 50),
                                ("measured", 25), ("post", 10)]:
            entry = summary["phases"][phase]["per_process"]["10"]
            self.assertEqual(entry["cpu_ticks_used"], expected, phase)

    def test_incomplete_pss_is_not_a_zero_or_partial_tree_total(self) -> None:
        base = self._sample("measured", 0, 100, 50, [(10, 100, 20)])
        denied = [
            dict(base, total_pss_kib=None),
            dict(base, total_pss_kib=0, pss_missing_count=1),
            dict(base, total_pss_kib=20, total_pss_partial=True),
        ]
        phase = summarize_samples(denied)["phases"]["measured"]
        self.assertIsNone(phase["pss_kib"]["max"])
        self.assertEqual(phase["rss_kib"]["max"], 100)
        self.assertEqual(phase["pss_incomplete_samples"], 3)
        phase = summarize_samples([*denied, base, dict(base, total_pss_kib=0)])["phases"]["measured"]
        self.assertEqual(phase["pss_kib"]["median"], 25)
        self.assertEqual(phase["pss_kib"]["min"], 0)

    def test_phase_stats_cpu_and_raw_preservation(self) -> None:
        samples = [
            self._sample("startup", 0.0, 100, 60, [(10, 100, 5)]),
            self._sample("startup", 0.1, 200, 120, [(10, 200, 8)]),
            self._sample("idle", 0.2, 150, 90, [(10, 150, 10)]),
            self._sample("measured", 0.3, 300, 180, [(10, 200, 15), (11, 100, 20)]),
            self._sample("measured", 0.4, 250, 150, [(10, 180, 17), (11, 70, 25)]),
            self._sample("custom", 0.5, 90, 40, []),
        ]
        original_count = len(samples)
        summary = summarize_samples(samples, clk_tck=100)

        self.assertEqual(summary["sample_count"], 6)
        self.assertEqual(len(samples), original_count)
        self.assertEqual(summary["samples"], samples)
        for name in DEFAULT_PHASES:
            self.assertIn(name, summary["phases"])
        self.assertEqual(summary["phases"]["post"]["sample_count"], 0)
        self.assertIsNone(summary["phases"]["post"]["rss_kib"]["mean"])
        self.assertIn("custom", summary["phases"])

        st = summary["phases"]["startup"]
        self.assertEqual(st["rss_kib"], {"min": 100, "median": 150.0, "mean": 150.0, "max": 200})
        self.assertEqual(st["pss_kib"], {"min": 60, "median": 90.0, "mean": 90.0, "max": 120})
        self.assertEqual(st["peak_process_count"], 1)
        self.assertEqual(st["per_process"]["10"]["max_rss_kib"], 200)
        self.assertEqual(st["per_process"]["10"]["max_pss_kib"], 100)
        # idle boundary not included: deltas inside startup are (8-5)=3 only.
        self.assertEqual(st["per_process"]["10"]["cpu_ticks_used"], 3)
        self.assertEqual(st["per_process"]["10"]["cpu_time_seconds"], 0.03)

        meas = summary["phases"]["measured"]
        self.assertEqual(meas["peak_process_count"], 2)
        self.assertEqual(meas["rss_kib"]["max"], 300)
        self.assertEqual(meas["rss_kib"]["min"], 250)
        # Includes the interval crossing idle -> measured; phase changes must not drop it.
        self.assertEqual(meas["per_process"]["10"]["cpu_ticks_used"], 7)
        self.assertEqual(meas["per_process"]["11"]["cpu_ticks_used"], 5)
        # Serialized to JSON cleanly (all keys are strings).
        json.dumps(summary)


class LiveTreeSamplerTests(unittest.TestCase):
    """Integration test with real child + grandchild sleep processes."""

    def _spawn_child_with_grandchild(self) -> tuple[subprocess.Popen[str], int]:
        # Root python spawns a middle child python, which spawns a grandchild sleep.
        child_code = (
            "import subprocess, sys, time\n"
            "mid_code = (\n"
            "    'import subprocess, sys, time\\n'\n"
            "    'g = subprocess.Popen([sys.executable, \"-c\", \"import time; time.sleep(120)\"])\\n'\n"
            "    'print(g.pid, flush=True)\\n'\n"
            "    'time.sleep(120)\\n'\n"
            ")\n"
            "mid = subprocess.Popen([sys.executable, '-c', mid_code], stdout=subprocess.PIPE, text=True)\n"
            "gpid = mid.stdout.readline().strip()\n"
            "print(gpid, flush=True)\n"
            "time.sleep(120)\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", child_code],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        grand_pid: int | None = None

        def cleanup() -> None:
            # Kill grandchild explicitly so it does not linger as a reparented orphan,
            # then kill the whole session/process group and reap the direct child.
            if grand_pid is not None:
                try:
                    os.kill(grand_pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
            for pipe in (proc.stdout, proc.stderr):
                if pipe is not None:
                    pipe.close()
            if grand_pid is not None:
                # Give init a moment to reap the orphaned grandchild if reparented.
                deadline = time.monotonic() + 3.0
                while time.monotonic() < deadline:
                    try:
                        os.kill(grand_pid, 0)
                    except ProcessLookupError:
                        break
                    time.sleep(0.05)

        self.addCleanup(cleanup)

        assert proc.stdout is not None
        ready, _, _ = select.select([proc.stdout], [], [], 10.0)
        self.assertTrue(ready, "child did not report grandchild pid in time")
        line = proc.stdout.readline().strip()
        self.assertTrue(line.isdigit(), f"unexpected grandchild pid line: {line!r}")
        grand_pid = int(line)
        return proc, grand_pid

    def test_samples_child_and_grandchild_across_phases(self) -> None:
        child, grandchild = self._spawn_child_with_grandchild()
        with tempfile.TemporaryDirectory() as tmpdir:
            jsonl_path = Path(tmpdir) / "samples.jsonl"
            sampler = ProcessTreeSampler(child.pid, interval=0.04, output=jsonl_path, phase="startup")
            sampler.start()
            try:
                time.sleep(0.15)
                sampler.set_phase("idle")
                time.sleep(0.12)
                sampler.set_phase("measured")
                time.sleep(0.2)
                sampler.set_phase("post")
                time.sleep(0.12)
            finally:
                summary = sampler.stop()
                # stop() must be idempotent.
                sampler.stop()

            self.assertIsNone(sampler.error)
            self.assertFalse(sampler._thread.is_alive())

            raw_text = jsonl_path.read_text(encoding="utf-8")
            lines = [line for line in raw_text.splitlines() if line]
            samples = [json.loads(line) for line in lines]
            self.assertEqual(len(lines), len(sampler.samples))
            self.assertEqual(len(lines), len(summary["samples"]))
            self.assertGreaterEqual(len(samples), 10)

            mono_values = [s["monotonic"] for s in samples]
            self.assertEqual(mono_values, sorted(mono_values))
            phases_seen = {s["phase"] for s in samples}
            self.assertEqual(phases_seen, set(DEFAULT_PHASES))

            # Find measured-phase samples containing root, child and grandchild.
            child_pids_seen = set()
            full_samples = []
            for s in samples:
                if s["phase"] != "measured":
                    continue
                pids = {p["pid"] for p in s["processes"]}
                self.assertTrue({child.pid} <= pids)
                for p in s["processes"]:
                    if p["ppid"] == child.pid:
                        child_pids_seen.add(p["pid"])
                if child.pid in pids and grandchild in pids and child_pids_seen:
                    full_samples.append(s)
            self.assertTrue(child_pids_seen, "expected direct child process in tree")
            self.assertTrue(full_samples, "expected samples with root, child and grandchild")

            sample = full_samples[-1]
            self.assertIsInstance(sample["wall_time"], float)
            self.assertIsInstance(sample["monotonic"], float)
            self.assertIsInstance(sample["phase"], str)
            self.assertIn("total_rss_kib", sample)
            self.assertIn("total_pss_kib", sample)
            self.assertEqual(sample["total_rss_kib"], sum(p["rss_kib"] for p in sample["processes"]))
            pss_sum = sum(p["pss_kib"] for p in sample["processes"] if p["pss_kib"] is not None)
            self.assertEqual(sample["total_pss_kib"], pss_sum)
            self.assertGreater(sample["total_rss_kib"], 0)
            self.assertEqual(sample["process_count"], len(sample["processes"]))

            for proc in sample["processes"]:
                for field in ("pid", "ppid", "comm", "rss_kib", "pss_kib", "cpu_ticks"):
                    self.assertIn(field, proc)
                self.assertNotIn(proc["state"], ("Z", "X"))
            self.assertNotIn("environ", sample)
            self.assertNotIn("cmdline", sample)

            for phase_name in DEFAULT_PHASES:
                ph = summary["phases"][phase_name]
                self.assertGreater(ph["sample_count"], 0)
                for metric in ("rss_kib", "pss_kib"):
                    vals = ph[metric]
                    self.assertLessEqual(vals["min"], vals["median"])
                    self.assertLessEqual(vals["median"], vals["max"])
                    self.assertLessEqual(vals["min"], vals["mean"])
                    self.assertLessEqual(vals["mean"], vals["max"])
                self.assertGreaterEqual(ph["peak_process_count"], 3)

            measured_pp = summary["phases"]["measured"]["per_process"]
            self.assertIn(str(child.pid), measured_pp)
            self.assertIn(str(grandchild), measured_pp)
            self.assertGreater(measured_pp[str(child.pid)]["max_rss_kib"], 0)
            self.assertIn("cpu_ticks_used", measured_pp[str(child.pid)])


if __name__ == "__main__":
    unittest.main()
