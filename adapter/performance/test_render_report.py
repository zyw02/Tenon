"""Unit tests for the offline render_report.py renderer (stdlib unittest)."""

from __future__ import annotations

import csv
import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

import render_report

SECRET_QUERY = "superSecretQueryToken_9f8e7d6c"
SECRET_KEY = "sk-" + "a1b2c3d4" * 4  # 32 hex/alnum chars after sk-
SECRET_PASS = "Passw0rd!AssignmentSecret987"
STDOUT_CANARY = "RAW_STDOUT_CANARY_MUST_NEVER_BE_COPIED"
STDERR_CANARY = "RAW_STDERR_CANARY_MUST_NEVER_BE_COPIED"

EMITTED_STATIC = (
    "comparison.json",
    "comparison.csv",
    "summary.md",
    "memory.svg",
    "latency.svg",
)


def make_job(
    job_id: str,
    phase: str = "measured",
    valid: bool = True,
    run_ms: float = 100.0,
    tool_ms: float = 10.0,
    llm_ms: float = 40.0,
    final_text: str = "FINAL_OK",
    tool_text: str = "TOOL_OK",
    errors: list[str] | None = None,
) -> dict:
    return {
        "id": job_id,
        "phase": phase,
        "valid": valid,
        "ok": valid,
        "driverOk": True,
        "totalRunMs": run_ms,
        "totalToolMs": tool_ms,
        "totalLlmMs": llm_ms,
        "finalAssistantText": final_text,
        "toolResults": [
            {
                "callId": f"{job_id}-call",
                "turnIndex": 0,
                "isError": not valid,
                "text": tool_text,
                "error": None,
            }
        ],
        "errors": list(errors or []),
    }


class RenderReportTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="render-report-test-")
        self.root = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_missing_tree_pss_stays_absent_while_rss_is_available(self) -> None:
        memory = render_report._extract_memory({"resources": {"phases": {
            "idle": {"pss_kib": {"median": None}},
            "measured": {"pss_kib": {"max": None}, "rss_kib": {"max": 4096}},
        }}})
        self.assertIsNone(memory["idle_median_pss_mib"])
        self.assertIsNone(memory["peak_measured_pss_mib"])
        self.assertEqual(memory["peak_measured_rss_mib"], 4)

    def write_suite(
        self,
        name: str,
        mode: str,
        run_specs: list[dict],
        run_id: str,
        git_head: str,
    ) -> tuple[Path, dict[str, bytes]]:
        suite_dir = self.root / name
        suite_dir.mkdir(parents=True, exist_ok=True)
        env = {
            "runId": run_id,
            "gitHead": git_head,
            "dshVersion": "0.3.0-test",
            "nodeVersion": "v24.0.0",
            "pythonVersion": "3.12.7",
            "platform": "Linux-test",
            "cpu": "Test CPU",
            "meminfo": "MemTotal: 1000000 kB",
            "rustToolchain": "1.98.1",
            "requested": {"components": sorted({s["component"] for s in run_specs}), "modes": [mode]},
        }
        (suite_dir / "environment.json").write_text(json.dumps(env, indent=2), encoding="utf-8")

        embedded_runs = []
        raw_bytes: dict[str, bytes] = {}
        for spec in run_specs:
            comp = spec["component"]
            arch = spec["architecture"]
            run_dir = suite_dir / mode / comp / arch
            if spec.get("subdir"):
                run_dir = run_dir / str(spec["subdir"])
            run_dir.mkdir(parents=True, exist_ok=True)
            metadata = {
                "component": comp,
                "mode": mode,
                "architecture": arch,
                "model": spec.get("model", "scripted-benchmark" if mode == "mock" else "deepseek-flash"),
                "preset": "standard",
            }
            (run_dir / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")

            counts = {
                "total": len(spec["jobs"]),
                "measured": sum(1 for j in spec["jobs"] if j["phase"] == "measured"),
                "valid": sum(1 for j in spec["jobs"] if j["valid"]),
                "invalid": sum(1 for j in spec["jobs"] if not j["valid"]),
                "driverErrors": sum(1 for j in spec["jobs"] if j.get("driverFailed")),
            }
            orchestration_ok = spec.get("orchestrationOk", True)
            run_result = {
                "component": comp,
                "mode": mode,
                "architecture": arch,
                "runDir": str(run_dir),
                "orchestrationOk": orchestration_ok,
                "startupMs": spec.get("startupMs", 1234.5),
                "ready": {"profile": "web"},
                "cleanup": {"clean": orchestration_ok, "remainingPids": [] if orchestration_ok else [424242]},
                "resources": {
                    "sample_count": 20,
                    "phases": {
                        "idle": {
                            "sample_count": 8,
                            "pss_kib": {"median": spec.get("idlePssKiB", 102400)},
                            "rss_kib": {"median": spec.get("idleRssKiB", 204800)},
                            "peak_process_count": spec.get("idlePeakProcs", 2),
                        },
                        "measured": {
                            "sample_count": 10,
                            "pss_kib": {"max": spec.get("peakPssKiB", 204800)},
                            "rss_kib": {"max": spec.get("peakRssKiB", 307200)},
                            "peak_process_count": spec.get("measuredPeakProcs", 4),
                        },
                    },
                },
                "processNames": spec.get("processNames", ["node", "web_performance"]),
                "observedPids": list(range(1000, 1000 + spec.get("observedPidsCount", 5))),
                "driverResult": {"ok": orchestration_ok},
                "analysis": {
                    "valid": counts["invalid"] == 0 and orchestration_ok,
                    "errors": spec.get("analysisErrors", []),
                    "counts": counts,
                    "providerCalls": spec.get("providerCalls"),
                    "jobs": spec["jobs"],
                    "aggregates": {
                        "measured": {
                            "valid": {"count": sum(1 for j in spec["jobs"] if j["phase"] == "measured" and j["valid"])},
                        }
                    },
                },
            }
            if not orchestration_ok:
                run_result["error"] = spec.get("error", f"RuntimeError: launch failed password={SECRET_PASS}")

            run_result_path = run_dir / "run-result.json"
            run_result_path.write_text(json.dumps(run_result, indent=2), encoding="utf-8")
            metadata_path = run_dir / "metadata.json"

            stdout_bytes = spec.get("stdout", f"{STDOUT_CANARY} ?token={SECRET_QUERY}\n").encode()
            stderr_bytes = spec.get("stderr", f"{STDERR_CANARY} DEEPSEEK_API_KEY={SECRET_KEY}\n").encode()
            (run_dir / "stdout.log").write_bytes(stdout_bytes)
            (run_dir / "stderr.log").write_bytes(stderr_bytes)
            raw_bytes[str(run_dir) + "/stdout.log"] = stdout_bytes
            raw_bytes[str(run_dir) + "/stderr.log"] = stderr_bytes
            raw_bytes[str(run_result_path)] = run_result_path.read_bytes()
            raw_bytes[str(metadata_path)] = metadata_path.read_bytes()

            # Deliberately embed a stale copy so tests prove disk run-result.json is read.
            stale = dict(run_result)
            stale["startupMs"] = -999999.0
            embedded_runs.append(stale)

        suite_doc = {"environment": env, "runs": embedded_runs}
        (suite_dir / "suite.json").write_text(json.dumps(suite_doc, indent=2), encoding="utf-8")
        raw_bytes[str(suite_dir / "suite.json")] = (suite_dir / "suite.json").read_bytes()
        return suite_dir, raw_bytes

    def build_default_fixtures(self) -> tuple[Path, Path, dict[str, bytes]]:
        all_raw: dict[str, bytes] = {}
        mock_specs = [
            {
                "component": "tool-fs",
                "architecture": "native",
                "startupMs": 1000.0,
                "idlePssKiB": 102400,  # 100 MiB
                "peakPssKiB": 204800,  # 200 MiB
                "peakRssKiB": 307200,  # 300 MiB
                "jobs": [
                    make_job("m-n-1", run_ms=100.0, tool_ms=10.0, llm_ms=40.0, final_text="MOCK_NATIVE_OK"),
                    make_job("m-n-2", run_ms=200.0, tool_ms=30.0, llm_ms=60.0),
                    make_job(
                        "m-n-bad",
                        valid=False,
                        run_ms=99999.0,
                        errors=[f"model call failed https://api.test/v1?token={SECRET_QUERY}&x=1 key={SECRET_KEY}"],
                    ),
                ],
            },
            {
                "component": "tool-fs",
                "architecture": "native",
                "subdir": "second-attempt",
                "startupMs": 2000.0,
                "idlePssKiB": 204800,  # 200 MiB -> median with 100 MiB is 150 MiB
                "peakPssKiB": 256000,  # 250 MiB -> peak max 250 MiB
                "peakRssKiB": 409600,  # 400 MiB -> peak max 400 MiB
                "orchestrationOk": False,
                "jobs": [
                    make_job("m-n-3", run_ms=400.0, tool_ms=50.0, llm_ms=80.0),
                    make_job("m-n-bad2", valid=False, run_ms=88888.0, errors=["bad preset"]),
                ],
            },
            {
                "component": "tool-fs",
                "architecture": "split",
                "startupMs": 1500.0,
                "idlePssKiB": 153600,
                "peakPssKiB": 256000,
                "peakRssKiB": 358400,
                "providerCalls": {"dsh.fs.readText": 3, "dsh.fs.stat": 2},
                "jobs": [
                    make_job(
                        "m-s-1",
                        run_ms=300.0,
                        tool_ms=20.0,
                        llm_ms=50.0,
                        final_text="MOCK_SPLIT_FALLBACK_FINAL_777",
                        tool_text=f"SPLIT_TOOL_EVIDENCE token={SECRET_QUERY}",
                    ),
                    make_job("m-s-2", run_ms=500.0, tool_ms=40.0, llm_ms=70.0),
                ],
            },
            {
                "component": "tool-ask-user",
                "architecture": "native",
                "jobs": [make_job("ask-m-1", final_text="ASK_MOCK_FINAL")],
            },
        ]
        mock_dir, raw = self.write_suite("mock-suite", "mock", mock_specs, "mock-run-id-111", "1111222233334444")
        all_raw.update(raw)

        real_specs = [
            {
                "component": "tool-fs",
                "architecture": "native",
                "startupMs": 2200.0,
                "idlePssKiB": 120000,
                "jobs": [
                    make_job(
                        "r-n-1",
                        run_ms=123.0,
                        tool_ms=12.0,
                        llm_ms=45.0,
                        final_text=f"REAL_FINAL_ACTUAL_MARKER <script>alert('x')</script> &amp; callback=https://x.test/?token={SECRET_QUERY}",
                        tool_text=f"REAL_TOOL_RESULT_BODY DEEPSEEK_API_KEY={SECRET_KEY}",
                    )
                ],
            },
            {
                "component": "tool-fs",
                "architecture": "split",
                "startupMs": 2500.0,
                "providerCalls": {"dsh.fs.readText": 99},
                "jobs": [
                    make_job(
                        "r-s-bad",
                        valid=False,
                        run_ms=777.0,
                        final_text="INVALID_REAL_FINAL_MUST_NOT_BE_USED_AS_EVIDENCE",
                        errors=["tool result missing marker"],
                    )
                ],
            },
        ]
        real_dir, raw2 = self.write_suite("real-suite", "real", real_specs, "real-run-id-222", "aaaa1111bbbb2222")
        all_raw.update(raw2)
        return mock_dir, real_dir, all_raw

    def assert_no_secrets_anywhere(self, out_dir: Path) -> list[Path]:
        files = sorted(p for p in out_dir.iterdir() if p.is_file())
        self.assertTrue(files)
        for path in files:
            text = path.read_text(encoding="utf-8")
            for secret in (SECRET_QUERY, SECRET_KEY, SECRET_PASS, STDOUT_CANARY, STDERR_CANARY):
                self.assertNotIn(secret, text, f"secret/canary {secret!r} leaked in {path.name}")
        return files

    def test_redact_text_patterns(self) -> None:
        sample = (
            f"GET https://example.test/cb?token={SECRET_QUERY}&ok=1 "
            f"?access_token={SECRET_QUERY} Authorization: Bearer abcdefghijklmnop1234 "
            f"DEEPSEEK_API_KEY={SECRET_KEY} \"api_key\": \"{SECRET_PASS}\" key={SECRET_KEY}"
        )
        redacted = render_report.redact_text(sample)
        self.assertNotIn(SECRET_QUERY, redacted)
        self.assertNotIn(SECRET_KEY, redacted)
        self.assertNotIn(SECRET_PASS, redacted)
        self.assertNotIn("abcdefghijklmnop1234", redacted)
        self.assertIn("[REDACTED]", redacted)
        self.assertIn("ok=1", redacted)
        self.assertEqual(render_report.redact_text(redacted), redacted, "redaction must be idempotent")

    def test_legacy_component_prefix_normalization_is_explicit_and_idempotent(self) -> None:
        raw = "/tmp/" + "aio" + "s-web-bench-real/run/tool.log"
        normalized = "/tmp/unified-adapter-web-bench-real/run/tool.log"
        self.assertEqual(render_report.redact_text(raw), normalized)
        self.assertEqual(render_report.redact_text(normalized), normalized)

    def test_full_render_redaction_invalid_hashes_and_csv(self) -> None:
        mock_dir, real_dir, raw = self.build_default_fixtures()
        out_dir = self.root / "out"
        payload = render_report.render_report(mock_dir, out_dir, real_dir)

        expected_files = set(EMITTED_STATIC) | {
            "evidence-tool-fs.svg",
            "evidence-tool-ask-user.svg",
        }
        self.assertEqual({p.name for p in out_dir.iterdir()}, expected_files)
        self.assert_no_secrets_anywhere(out_dir)

        # comparison.json written on disk parses strictly with no NaN/Infinity.
        loaded = json.loads((out_dir / "comparison.json").read_text(encoding="utf-8"))
        self.assertEqual(loaded, payload)
        json.dumps(loaded, allow_nan=False)

        # Disk per-run run-result.json was read (stale embedded startupMs=-999999 not used).
        native_rows = [
            r for r in loaded["rows"]
            if r["mode"] == "mock" and r["component"] == "tool-fs" and r["architecture"] == "native"
        ]
        self.assertEqual(len(native_rows), 1)
        row = native_rows[0]
        self.assertEqual(row["run_count"], 2)
        self.assertEqual(row["orchestration_failed_count"], 1)
        self.assertEqual(row["valid_measured_count"], 3)
        self.assertEqual(row["invalid_measured_count"], 2)
        self.assertEqual(row["invalid_job_count"], 2)
        self.assertAlmostEqual(row["median_total_run_ms"], 200.0)  # median(100, 200, 400), 99999/88888 excluded
        self.assertAlmostEqual(row["median_idle_pss_mib"], 150.0)
        self.assertAlmostEqual(row["peak_measured_pss_mib"], 250.0)
        self.assertAlmostEqual(row["peak_measured_rss_mib"], 400.0)

        # CSV values match JSON row values and blanks (not zero) represent insufficient metrics.
        with (out_dir / "comparison.csv").open(newline="", encoding="utf-8") as handle:
            csv_rows = list(csv.DictReader(handle))
        csv_native = next(
            r for r in csv_rows
            if r["mode"] == "mock" and r["component"] == "tool-fs" and r["architecture"] == "native"
        )
        self.assertEqual(int(csv_native["valid_measured_count"]), 3)
        self.assertEqual(int(csv_native["invalid_measured_count"]), 2)
        self.assertEqual(int(csv_native["orchestration_failed_count"]), 1)
        self.assertAlmostEqual(float(csv_native["median_total_run_ms"]), 200.0)
        self.assertAlmostEqual(float(csv_native["median_idle_pss_mib"]), 150.0)
        self.assertAlmostEqual(float(csv_native["peak_measured_pss_mib"]), 250.0)
        self.assertAlmostEqual(float(csv_native["peak_measured_rss_mib"]), 400.0)

        real_split_csv = next(
            r for r in csv_rows
            if r["mode"] == "real" and r["component"] == "tool-fs" and r["architecture"] == "split"
        )
        self.assertEqual(real_split_csv["status"], "insufficient")
        self.assertEqual(real_split_csv["median_total_run_ms"], "")
        self.assertEqual(real_split_csv["median_idle_pss_mib"], "")
        self.assertEqual(int(real_split_csv["invalid_measured_count"]), 1)

        # SHA-256 hashes of suite.json and per-run stdout/stderr are exact; log bodies absent.
        mock_hash = hashlib.sha256(raw[str(mock_dir / "suite.json")]).hexdigest()
        self.assertEqual(loaded["sources"]["mock"]["suite_sha256"], mock_hash)
        summary_text = (out_dir / "summary.md").read_text(encoding="utf-8")
        self.assertIn(mock_hash, summary_text)
        self.assertIn(str(mock_dir), summary_text)
        found_stdout_hash = False
        for run in loaded["runs"]:
            for key, rel in (("stdout_sha256", "stdout.log"), ("stderr_sha256", "stderr.log")):
                digest = run["files"][key]
                self.assertIsNotNone(digest)
                self.assertIn(digest, summary_text)
            if run["mode"] == "mock" and run["architecture"] == "native":
                expected_out = hashlib.sha256(raw[f"{run['runDir']}/stdout.log"]).hexdigest()
                self.assertEqual(run["files"]["stdout_sha256"], expected_out)
                found_stdout_hash = True
        self.assertTrue(found_stdout_hash)

        # Caveats all present.
        for phrase in (
            "PSS additive vs RSS shared",
            "Polling misses short-lived processes",
            "Real n is small",
            "Model network noise",
            "No browser UI claim for ask-user",
        ):
            self.assertIn(phrase, summary_text)
        self.assertIn("NATIVE DIRECT NODE", summary_text)
        self.assertIn("SPLIT A+B+RUST", summary_text)

        # SVGs are well-formed XML and escape hostile text.
        for svg_path in out_dir.glob("*.svg"):
            raw_svg = svg_path.read_text(encoding="utf-8")
            self.assertNotIn("<script>", raw_svg)
            self.assertNotIn("href=", raw_svg)
            self.assertIn("<style>", raw_svg)
            root = ET.fromstring(raw_svg)
            self.assertTrue(root.tag.endswith("svg"))

    def test_evidence_svg_uses_real_then_mock_fallback_and_actual_fields(self) -> None:
        mock_dir, real_dir, _ = self.build_default_fixtures()
        out_dir = self.root / "out-evidence"
        render_report.main(["--mock-suite", str(mock_dir), "--real-suite", str(real_dir), "--output", str(out_dir)])

        svg = (out_dir / "evidence-tool-fs.svg").read_text(encoding="utf-8")
        ET.fromstring(svg)
        # Native card uses real measured valid job with XML escaping.
        self.assertIn("REAL_FINAL_ACTUAL_MARKER", svg)
        self.assertIn("&lt;script&gt;", svg)
        self.assertIn("REAL_TOOL_RESULT_BODY", svg)
        # Split real job is invalid, so card falls back to mock valid measured job, explicitly labeled.
        self.assertIn("MOCK_SPLIT_FALLBACK_FINAL_777", svg)
        self.assertIn("fallback: no valid real measured job", svg)
        self.assertNotIn("INVALID_REAL_FINAL_MUST_NOT_BE_USED_AS_EVIDENCE", svg)
        # Split card displays actual providerCalls counters (not native's null) and startup/memory/process counts.
        self.assertIn("dsh.fs.readText: 3", svg)
        self.assertIn("startup: 1500.00 ms", svg)
        self.assertIn("NATIVE DIRECT NODE", svg)
        self.assertIn("SPLIT A+B+RUST", svg)
        self.assertIn("real-run-id-222", svg)
        self.assertIn("git short: aaaa1111", svg)
        self.assertIn("component: tool-fs", svg)
        self.assertIn("architecture: split", svg)

        # Non-ask-user-free caveat check on a second component card.
        ask_svg = (out_dir / "evidence-tool-ask-user.svg").read_text(encoding="utf-8")
        self.assertIn("ASK_MOCK_FINAL", ask_svg)
        self.assertIn("NATIVE DIRECT NODE", ask_svg)
        self.assertIn("SPLIT A+B+RUST", ask_svg)

    def test_missing_real_labels_insufficient_without_fake_bars(self) -> None:
        mock_dir, _real_dir, _ = self.build_default_fixtures()
        out_dir = self.root / "out-no-real"
        payload = render_report.render_report(mock_dir, out_dir)

        self.assertEqual(payload["totals"]["real_status"], "insufficient")
        self.assertIsNone(payload["sources"]["real"])
        for name in ("memory.svg", "latency.svg"):
            text = (out_dir / name).read_text(encoding="utf-8")
            self.assertIn("INSUFFICIENT", text)
            root = ET.fromstring(text)
            real_bar_groups = [
                el for el in root.iter()
                if el.attrib.get("class") == "metric-bar" and el.attrib.get("data-mode") == "real"
            ]
            self.assertEqual(real_bar_groups, [], f"{name} drew real bars with no real data")
            real_insufficient = [
                el for el in root.iter()
                if el.attrib.get("class") == "metric-insufficient" and el.attrib.get("data-mode") == "real"
            ]
            self.assertTrue(real_insufficient, f"{name} missing explicit real insufficient markers")

        # Mock-only mode produces no fake real comparison rows in CSV.
        with (out_dir / "comparison.csv").open(newline="", encoding="utf-8") as handle:
            modes = {row["mode"] for row in csv.DictReader(handle)}
        self.assertEqual(modes, {"mock"})

        # Evidence cards fall back to mock and state no real suite supplied.
        ev = (out_dir / "evidence-tool-fs.svg").read_text(encoding="utf-8")
        self.assertIn("MOCK_SPLIT_FALLBACK_FINAL_777", ev)
        self.assertIn("no real suite supplied", ev)
        summary = (out_dir / "summary.md").read_text(encoding="utf-8")
        self.assertIn("real suite not provided", summary)

    def test_real_suite_with_zero_valid_runs_is_insufficient(self) -> None:
        mock_dir, _real_dir, _ = self.build_default_fixtures()
        bad_real_specs = [
            {
                "component": "tool-fs",
                "architecture": arch,
                "orchestrationOk": False,
                "jobs": [make_job(f"bad-{arch}", valid=False, run_ms=500.0, errors=["stream failed"])],
            }
            for arch in ("native", "split")
        ]
        bad_real_dir, _ = self.write_suite("bad-real", "real", bad_real_specs, "br-1", "deadbeef123456")
        out_dir = self.root / "out-bad-real"
        payload = render_report.render_report(mock_dir, out_dir, bad_real_dir)
        self.assertEqual(payload["totals"]["real_status"], "insufficient")
        real_rows = [r for r in payload["rows"] if r["mode"] == "real"]
        self.assertTrue(real_rows)
        self.assertTrue(all(r["status"] == "insufficient" for r in real_rows))
        self.assertTrue(all(r["median_total_run_ms"] is None for r in real_rows))
        for name in ("memory.svg", "latency.svg"):
            self.assertIn("INSUFFICIENT", (out_dir / name).read_text(encoding="utf-8"))

        # CLI subprocess entrypoint works and exits 0.
        cli_out = self.root / "cli-out"
        proc = subprocess.run(
            [
                sys.executable,
                str(Path(render_report.__file__).resolve()),
                "--mock-suite",
                str(mock_dir),
                "--real-suite",
                str(bad_real_dir),
                "--output",
                str(cli_out),
            ],
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue((cli_out / "comparison.json").is_file())
        self.assert_no_secrets_anywhere(cli_out)


if __name__ == "__main__":
    unittest.main()
