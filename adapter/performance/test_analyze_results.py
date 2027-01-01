"""Offline unit tests for analyze_results (stdlib unittest, Python 3.12)."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))

import web_workloads  # noqa: E402
from analyze_results import METRIC_NAMES, analyze_run  # noqa: E402
from web_workloads import prepare  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[2]
ADAPTER_ROOT = REPO_ROOT / "adapter"
DEFAULT_DSH_ROOT = REPO_ROOT.parent / "dsh-releases" / "0.3.0-rc.4"
FETCH_URL = "http://127.0.0.1:18080/ok"


def _summary(
    tool_names: list[str],
    result_texts: list[str],
    assistant_text: str,
    *,
    is_errors: list[bool] | None = None,
    turn_ms: float = 100.0,
    llm_ms: float = 60.0,
    tool_ms: float = 30.0,
) -> dict[str, Any]:
    flags = is_errors if is_errors is not None else [False] * len(tool_names)
    results = []
    spans = []
    for index, name in enumerate(tool_names):
        is_error = flags[index] if index < len(flags) else False
        text = result_texts[index] if index < len(result_texts) else ""
        results.append(
            {
                "callId": f"call-{index}",
                "isError": is_error,
                "text": text,
                "error": {"message": "tool failed"} if is_error else None,
            }
        )
        spans.append(
            {
                "callId": f"call-{index}",
                "name": name,
                "arguments": "{}",
                "startTime": 1000 + index * 100,
                "endTime": 1030 + index * 100,
                "durationMs": 30,
                "ok": not is_error,
                "resultText": text,
            }
        )
    return {
        "turnMs": turn_ms,
        "llmMs": llm_ms,
        "toolMs": tool_ms,
        "toolSpans": spans,
        "toolNames": list(tool_names),
        "toolResults": results,
        "assistantText": assistant_text,
    }


def _default_tool_text(metadata: dict[str, Any], turn_index: int) -> str:
    component = metadata["component"]
    mode = metadata["mode"]
    if component in ("tool-fs", "tool-registry-native"):
        return f"file contents: {metadata['marker_text']}"
    if component in ("skill-filesystem", "tool-skill"):
        return "SKILL.md body ALPHA_SKILL_BODY_MARKER_5C9A"
    if component == "web-fetch-http":
        return "HTTP 200 body AIOS_BENCH_FETCH_BODY_OK_7F3A9C"
    if component == "tool-todo":
        return "Updated todo list: 1 pending, 1 in progress, 0 completed."
    if component == "tool-present":
        return f"Presented {metadata['deliverable_file']}"
    if component == "tool-ask-user":
        return json.dumps({"answers": [{"selected": ["Option A"]}]})
    if component == "persistent-bash":
        if mode == "mock":
            return "BENCH_PERSISTENT_BASH_OK\n"
        markers = metadata["expected_final_markers"]
        return str(markers[turn_index]) + "\n"
    if component == "tool-schedule":
        if mode == "mock":
            return json.dumps({"items": [], "shown": 0, "total": 0, "limit": 50, "offset": 0})
        return json.dumps({"id": "task-1"})
    return "ok"


def _make_turn(metadata: dict[str, Any], turn_index: int) -> dict[str, Any]:
    expected_tools = metadata["expected_tools_per_turn"][turn_index]
    marker = metadata["expected_final_markers"][turn_index]
    names = list(expected_tools)
    texts = [_default_tool_text(metadata, turn_index) for _ in names]
    if (
        metadata["component"] == "tool-schedule"
        and metadata["mode"] == "real"
        and turn_index == 0
    ):
        texts = ["created id=task-1", "viewed task-1", json.dumps({"deleted": True})]
    # Raw events contain secrets-ish decoys and prompt text mentioning markers;
    # analyze_results must never copy raw events or trust prompt text.
    events = [
        {"type": "turn/start", "time": 1000, "data": {"turn": turn_index + 1}},
        *(
            [
                {
                    "type": "deliverables/presented",
                    "time": 1001,
                    "data": {
                        "callId": "call-0",
                        "files": [
                            {
                                "path": metadata["deliverable_file"],
                                "description": "Quarterly delivery report",
                            }
                        ],
                    },
                }
            ]
            if metadata["component"] == "tool-present"
            else []
        ),
        *(
            [
                {
                    "type": "todo/write",
                    "time": 1001,
                    "data": {
                        "todos": [
                            {
                                "content": "Benchmark first task" if metadata["mode"] == "mock" else "Benchmark first todo item",
                                "status": "in_progress",
                            },
                            {
                                "content": "Benchmark second task" if metadata["mode"] == "mock" else "Benchmark second todo item",
                                "status": "pending",
                            },
                        ]
                    },
                }
            ]
            if metadata["component"] == "tool-todo"
            else []
        ),
        {
            "type": "user/message",
            "time": 1001,
            "data": {"text": "After step 3 returns deleted=true"},
        },
        {
            "type": "tool/result",
            "time": 1030,
            "data": {
                "message": {
                    "isError": False,
                    "content": [{"type": "text", "text": texts[0] if texts else ""}],
                }
            },
        },
    ]
    return {
        "messageId": f"m-{turn_index}",
        "runMs": 250.0,
        "preset": metadata["preset"],
        "startedAt": 1000,
        "finishedAt": 1250,
        "events": events,
        "summary": _summary(names, texts, str(marker)),
    }


def _make_job(metadata: dict[str, Any], phase: str, index: int) -> dict[str, Any]:
    return {
        "id": f"job-{phase}-{index}",
        "phase": phase,
        "ok": True,
        "error": None,
        "createMs": 10.0,
        "disposeMs": 5.0,
        "startedAt": 900,
        "finishedAt": 2000,
        "turns": [
            _make_turn(metadata, turn_index)
            for turn_index in range(len(metadata["expected_tools_per_turn"]))
        ],
    }


@unittest.skipUnless(
    (DEFAULT_DSH_ROOT / "node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml").is_file(),
    "pinned DSH release required for web_workloads.prepare",
)
class AnalyzeResultsTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def prepare(
        self,
        component: str = "tool-fs",
        mode: str = "real",
        *,
        warmup: int = 1,
        measured: int = 1,
        run_name: str = "run",
    ) -> dict[str, Any]:
        return prepare(
            component,
            mode,
            "native",
            self.root / run_name,
            DEFAULT_DSH_ROOT,
            ADAPTER_ROOT,
            FETCH_URL,
            warmup_count=warmup,
            iteration_count=measured,
        )

    def write_control(
        self,
        metadata: dict[str, Any],
        jobs: list[dict[str, Any]],
        *,
        result_doc: dict[str, Any] | None = None,
        host_doc: dict[str, Any] | None = None,
    ) -> Path:
        control = Path(metadata["control_dir"])
        control.mkdir(parents=True, exist_ok=True)
        (control / "results.jsonl").write_text(
            "".join(json.dumps(job) + "\n" for job in jobs), encoding="utf-8"
        )
        if result_doc is None:
            result_doc = {
                "done": True,
                "ok": all(job.get("ok") is True for job in jobs)
                and len(jobs)
                == metadata["warmup_count"] + metadata["iteration_count"],
                "counts": {
                    "total": len(jobs),
                    "ok": sum(1 for job in jobs if job.get("ok") is True),
                },
            }
        (control / "result.json").write_text(json.dumps(result_doc), encoding="utf-8")
        if host_doc is not None:
            (control / "host-result.json").write_text(
                json.dumps(host_doc), encoding="utf-8"
            )
        return control

    def test_valid_run_default_and_explicit_control_dir_and_host_info(self) -> None:
        metadata = self.prepare("tool-fs", "real", warmup=1, measured=2)
        jobs = [
            _make_job(metadata, "warmup", 0),
            _make_job(metadata, "measured", 0),
            _make_job(metadata, "measured", 1),
        ]
        control = self.write_control(
            metadata,
            jobs,
            host_doc={
                "providerCalls": 7,
                "cleanupError": None,
                "processesClean": True,
                "socketsClean": True,
            },
        )
        before = (control / "results.jsonl").read_bytes()
        analyzed = analyze_run(metadata)
        self.assertEqual((control / "results.jsonl").read_bytes(), before)
        self.assertTrue(analyzed["valid"], analyzed["errors"])
        self.assertEqual(analyzed["counts"]["valid"], 3)
        self.assertEqual(analyzed["counts"]["invalid"], 0)
        self.assertEqual(analyzed["counts"]["driverErrors"], 0)
        self.assertEqual(analyzed["providerCalls"], 7)
        self.assertEqual(
            analyzed["hostCleanup"],
            {"cleanupError": None, "processesClean": True, "socketsClean": True},
        )
        self.assertEqual(analyzed["aggregates"]["warmup"]["all"]["count"], 1)
        self.assertEqual(analyzed["aggregates"]["measured"]["valid"]["count"], 2)

        job = analyzed["jobs"][0]
        self.assertTrue(job["valid"])
        self.assertTrue(job["driverOk"])
        self.assertEqual(job["createMs"], 10.0)
        self.assertEqual(job["disposeMs"], 5.0)
        self.assertEqual(job["totalRunMs"], 250.0)
        self.assertEqual(job["totalTurnMs"], 100.0)
        self.assertEqual(job["totalLlmMs"], 60.0)
        self.assertEqual(job["totalToolMs"], 30.0)
        self.assertEqual(job["finalAssistantText"], metadata["expected_final_markers"][0])
        self.assertIn(metadata["marker_text"], job["toolResults"][0]["text"])
        self.assertEqual(len(job["toolSpans"]), 1)
        self.assertEqual(len(job["turns"]), 1)
        for out_turn in job["turns"]:
            self.assertNotIn("events", out_turn)
        self.assertNotIn("events", json.dumps(analyzed))
        # JSON-safe (strict, no NaN/Infinity).
        json.dumps(analyzed, allow_nan=False)

        analyzed_explicit = analyze_run(metadata, control_dir=control)
        self.assertEqual(analyzed_explicit, analyzed)

    def test_optional_host_result_absent(self) -> None:
        metadata = self.prepare("tool-fs", "mock", warmup=0, measured=1)
        self.write_control(metadata, [_make_job(metadata, "measured", 0)])
        analyzed = analyze_run(metadata)
        self.assertIsNone(analyzed["hostResult"])
        self.assertIsNone(analyzed["hostCleanup"])
        self.assertIsNone(analyzed["providerCalls"])
        self.assertTrue(analyzed["valid"], analyzed["jobs"][0]["errors"])

    def test_component_evidence_rules(self) -> None:
        cases = [
            ("tool-registry-native", "real", "AIOS_BENCH_MARKER_TOOL_REGISTRY_NATIVE_7F3A9C"),
            ("skill-filesystem", "real", "ALPHA_SKILL_BODY_MARKER_5C9A"),
            ("tool-skill", "mock", "ALPHA_SKILL_BODY_MARKER_5C9A"),
            ("web-fetch-http", "real", "AIOS_BENCH_FETCH_BODY_OK_7F3A9C"),
            ("tool-todo", "real", "Benchmark first"),
            ("tool-present", "real", "deliverable.txt"),
            ("tool-ask-user", "real", "Option A"),
            ("persistent-bash", "mock", "BENCH_PERSISTENT_BASH_OK"),
        ]
        for offset, (component, mode, marker) in enumerate(cases):
            with self.subTest(component=component, mode=mode):
                metadata = self.prepare(
                    component,
                    mode,
                    warmup=0,
                    measured=1,
                    run_name=f"evidence-{offset}",
                )
                job = _make_job(metadata, "measured", 0)
                # Keep model final answer intact while stripping tool result evidence.
                for result in job["turns"][0]["summary"]["toolResults"]:
                    result["text"] = "no marker here"
                self.write_control(metadata, [job])
                analyzed = analyze_run(metadata)
                out_job = analyzed["jobs"][0]
                self.assertFalse(out_job["valid"])
                self.assertTrue(
                    any("tool-result evidence" in err for err in out_job["errors"]),
                    out_job["errors"],
                )
                # Even with assistant text intact (and prompt mentioning markers),
                # evidence must come from tool results.
                self.assertIn(marker.split()[0][:6], json.dumps(job))

    def test_wrong_tool_and_preset_mismatch(self) -> None:
        metadata = self.prepare("tool-fs", "real", warmup=0, measured=1)
        job = _make_job(metadata, "measured", 0)
        job["turns"][0]["summary"]["toolNames"] = ["bash"]
        job["turns"][0]["preset"] = "minimal"
        self.write_control(metadata, [job])
        out_job = analyze_run(metadata)["jobs"][0]
        self.assertFalse(out_job["valid"])
        self.assertTrue(any("tool names mismatch" in e for e in out_job["errors"]))
        self.assertTrue(any("preset mismatch" in e for e in out_job["errors"]))

    def test_model_final_mismatch_preserved_and_aggregated_only_in_all(self) -> None:
        metadata = self.prepare("tool-fs", "real", warmup=1, measured=2)
        good_warm = _make_job(metadata, "warmup", 0)
        bad = _make_job(metadata, "measured", 0)
        bad["turns"][0]["summary"]["assistantText"] = "Let me explain instead of following instructions"
        bad["turns"][0]["runMs"] = 999.0
        good = _make_job(metadata, "measured", 1)
        self.write_control(metadata, [good_warm, bad, good])

        analyzed = analyze_run(metadata)
        self.assertFalse(analyzed["valid"])
        self.assertEqual(analyzed["counts"]["valid"], 2)
        self.assertEqual(analyzed["counts"]["invalid"], 1)
        self.assertEqual(analyzed["counts"]["driverErrors"], 0)
        self.assertEqual([j["id"] for j in analyzed["jobs"]], [j["id"] for j in (good_warm, bad, good)])
        invalid_out = analyzed["jobs"][1]
        self.assertFalse(invalid_out["valid"])
        self.assertEqual(
            invalid_out["finalAssistantText"],
            "Let me explain instead of following instructions",
        )
        self.assertTrue(any("final assistant text must be exactly" in e for e in invalid_out["errors"]))

        measured_all = analyzed["aggregates"]["measured"]["all"]
        measured_valid = analyzed["aggregates"]["measured"]["valid"]
        self.assertEqual(measured_all["count"], 2)
        self.assertEqual(measured_valid["count"], 1)
        self.assertAlmostEqual(measured_all["stats"]["totalRunMs"]["max"], 999.0)
        self.assertAlmostEqual(measured_valid["stats"]["totalRunMs"]["max"], 250.0)

    def test_tool_error_and_result_count_mismatch(self) -> None:
        metadata = self.prepare("tool-fs", "real", warmup=0, measured=1)
        error_job = _make_job(metadata, "measured", 0)
        error_job["turns"][0]["summary"]["toolResults"][0].update(
            {"isError": True, "error": {"message": "permission denied"}, "text": "EACCES"}
        )
        short_job = _make_job(metadata, "measured", 1)
        short_job["turns"][0]["summary"]["toolResults"] = []
        self.write_control(metadata, [error_job, short_job])

        analyzed = analyze_run(metadata)
        self.assertEqual(analyzed["counts"]["invalid"], 2)
        self.assertEqual(analyzed["counts"]["driverErrors"], 0)
        self.assertTrue(any("tool result 0 failed" in e for e in analyzed["jobs"][0]["errors"]))
        self.assertTrue(any("tool result count mismatch" in e for e in analyzed["jobs"][1]["errors"]))

    def test_real_schedule_deletion_textual_and_nested_json_evidence(self) -> None:
        metadata = self.prepare("tool-schedule", "real", warmup=0, measured=1)

        # 1. Plain JSON text result.
        textual = _make_job(metadata, "measured", 0)
        self.write_control(metadata, [textual])
        self.assertTrue(analyze_run(metadata)["valid"])

        # 2. Nested event JSON evidence where tool result text is plain prose.
        nested = _make_job(metadata, "measured", 0)
        last_result = nested["turns"][0]["summary"]["toolResults"][-1]
        last_result["text"] = "schedule updated"
        for event in nested["turns"][0]["events"]:
            if event["type"] == "tool/result":
                event["data"]["message"]["content"] = [{"type": "text", "text": "schedule updated"}]
                event["data"]["result"] = {"outcome": {"deleted": True}}
        self.write_control(metadata, [nested])
        nested_analysis = analyze_run(metadata)
        self.assertTrue(nested_analysis["valid"], nested_analysis["jobs"][0]["errors"])

        # 3. Missing deletion proof (deleted=false only) -> invalid even though
        # all three tool names and final marker match and prompt says deleted=true.
        not_deleted = _make_job(metadata, "measured", 0)
        not_deleted["turns"][0]["summary"]["toolResults"][-1]["text"] = json.dumps(
            {"deleted": False}
        )
        self.write_control(metadata, [not_deleted])
        bad_job = analyze_run(metadata)["jobs"][0]
        self.assertFalse(bad_job["valid"])
        self.assertTrue(any("deleted=true" in e for e in bad_job["errors"]))

    def test_real_bash_two_turns_and_tool_result_markers(self) -> None:
        metadata = self.prepare("persistent-bash", "real", warmup=0, measured=1)
        self.assertEqual(metadata["expected_tools_per_turn"], [["bash"], ["bash"]])
        job = _make_job(metadata, "measured", 0)
        self.write_control(metadata, [job])
        valid_analysis = analyze_run(metadata)
        self.assertTrue(valid_analysis["valid"], valid_analysis["jobs"][0]["errors"])
        self.assertEqual(
            valid_analysis["jobs"][0]["finalAssistantText"],
            metadata["expected_final_markers"][1],
        )

        # Model echoes marker in assistant text, but turn 1 tool result lacks it.
        missing_first_tool_evidence = _make_job(metadata, "measured", 0)
        missing_first_tool_evidence["turns"][0]["summary"]["toolResults"][0][
            "text"
        ] = "command completed without printing marker"
        self.write_control(metadata, [missing_first_tool_evidence])
        bad_job = analyze_run(metadata)["jobs"][0]
        self.assertFalse(bad_job["valid"])
        self.assertTrue(
            any("real bash turn 1 tool result missing" in e for e in bad_job["errors"]),
            bad_job["errors"],
        )

        # Second turn tool result missing second output marker.
        missing_second = _make_job(metadata, "measured", 0)
        missing_second["turns"][1]["summary"]["toolResults"][0]["text"] = "wrong state"
        self.write_control(metadata, [missing_second])
        self.assertFalse(analyze_run(metadata)["jobs"][0]["valid"])

    def test_driver_errors_counted_and_invalid_attempts_preserved(self) -> None:
        metadata = self.prepare("tool-fs", "real", warmup=1, measured=2)
        good = _make_job(metadata, "warmup", 0)
        crashed = _make_job(metadata, "measured", 0)
        crashed["ok"] = False
        crashed["error"] = {"message": "model stream failed"}
        crashed["turns"][0]["error"] = {"message": "model stream failed"}
        wrong_preset = _make_job(metadata, "measured", 1)
        for turn in wrong_preset["turns"]:
            turn["preset"] = "minimal"
        jobs = [good, crashed, wrong_preset]
        self.write_control(metadata, jobs)
        original_bytes = (Path(metadata["control_dir"]) / "results.jsonl").read_bytes()

        analyzed = analyze_run(metadata)
        self.assertEqual(
            (Path(metadata["control_dir"]) / "results.jsonl").read_bytes(), original_bytes
        )
        self.assertEqual(analyzed["counts"]["valid"], 1)
        self.assertEqual(analyzed["counts"]["invalid"], 2)
        self.assertEqual(analyzed["counts"]["driverErrors"], 1)
        self.assertEqual(len(analyzed["jobs"]), 3)
        self.assertFalse(analyzed["jobs"][1]["driverOk"])
        self.assertTrue(analyzed["jobs"][1]["driverFailed"])
        self.assertEqual(analyzed["aggregates"]["measured"]["all"]["count"], 2)
        self.assertEqual(analyzed["aggregates"]["measured"]["valid"]["count"], 0)
        empty_stats = analyzed["aggregates"]["measured"]["valid"]["stats"]
        for metric in METRIC_NAMES:
            self.assertEqual(
                empty_stats[metric],
                {"min": None, "median": None, "mean": None, "max": None, "p95": None},
            )

    def test_aggregation_linear_interpolation_warmup_measured_and_all_valid(self) -> None:
        metadata = self.prepare("tool-fs", "real", warmup=2, measured=5)
        warmup_jobs = []
        for i, value in enumerate((100.0, 200.0)):
            job = _make_job(metadata, "warmup", i)
            job["createMs"] = value
            job["disposeMs"] = value * 2
            job["turns"][0]["runMs"] = value * 3
            job["turns"][0]["summary"]["turnMs"] = value * 4
            job["turns"][0]["summary"]["llmMs"] = value * 5
            job["turns"][0]["summary"]["toolMs"] = value * 6
            warmup_jobs.append(job)

        measured_jobs = []
        for i, value in enumerate((10.0, 20.0, 30.0, 40.0)):
            job = _make_job(metadata, "measured", i)
            job["createMs"] = value
            job["disposeMs"] = value
            job["turns"][0]["runMs"] = value
            job["turns"][0]["summary"]["turnMs"] = value
            job["turns"][0]["summary"]["llmMs"] = value
            job["turns"][0]["summary"]["toolMs"] = value
            measured_jobs.append(job)

        invalid_measured = _make_job(metadata, "measured", 4)
        invalid_measured["createMs"] = 1000.0
        invalid_measured["disposeMs"] = 1000.0
        invalid_measured["turns"][0]["runMs"] = 1000.0
        invalid_measured["turns"][0]["summary"]["turnMs"] = 1000.0
        invalid_measured["turns"][0]["summary"]["llmMs"] = 1000.0
        invalid_measured["turns"][0]["summary"]["toolMs"] = 1000.0
        invalid_measured["turns"][0]["summary"]["assistantText"] = "non-compliant"
        measured_jobs.append(invalid_measured)

        self.write_control(metadata, warmup_jobs + measured_jobs)
        analyzed = analyze_run(metadata)

        warm_valid = analyzed["aggregates"]["warmup"]["valid"]
        self.assertEqual(warm_valid["count"], 2)
        self.assertEqual(warm_valid["stats"]["totalTurnMs"]["min"], 400.0)
        self.assertEqual(warm_valid["stats"]["totalTurnMs"]["median"], 600.0)
        self.assertEqual(warm_valid["stats"]["totalTurnMs"]["mean"], 600.0)
        self.assertEqual(warm_valid["stats"]["totalTurnMs"]["max"], 800.0)
        self.assertAlmostEqual(warm_valid["stats"]["totalTurnMs"]["p95"], 780.0)
        self.assertAlmostEqual(warm_valid["stats"]["createMs"]["p95"], 195.0)

        meas_valid = analyzed["aggregates"]["measured"]["valid"]
        meas_all = analyzed["aggregates"]["measured"]["all"]
        self.assertEqual(meas_valid["count"], 4)
        self.assertEqual(meas_all["count"], 5)
        for metric in METRIC_NAMES:
            stats = meas_valid["stats"][metric]
            self.assertEqual(stats["min"], 10.0)
            self.assertEqual(stats["median"], 25.0)
            self.assertAlmostEqual(stats["mean"], 25.0)
            self.assertEqual(stats["max"], 40.0)
            # Linear interpolation: pos = 0.95 * 3 = 2.85 -> 30 + 0.85*(40-30) = 38.5.
            self.assertAlmostEqual(stats["p95"], 38.5)
        self.assertEqual(meas_all["stats"]["createMs"]["max"], 1000.0)
        self.assertAlmostEqual(meas_all["stats"]["createMs"]["p95"], 808.0)

    def test_partial_results_and_explicit_file_errors(self) -> None:
        metadata = self.prepare("tool-fs", "real", warmup=1, measured=2)
        partial = [_make_job(metadata, "warmup", 0)]
        result_doc = {"done": True, "ok": False, "error": {"message": "aborted"}}
        self.write_control(metadata, partial, result_doc=result_doc)
        analyzed = analyze_run(metadata)
        self.assertFalse(analyzed["valid"])
        self.assertTrue(any("measured job count mismatch" in e for e in analyzed["errors"]))
        self.assertTrue(any("result.json reports ok=False" in e for e in analyzed["errors"]))
        self.assertEqual(len(analyzed["jobs"]), 1)

        empty_control = self.root / "empty-control"
        empty_control.mkdir()
        with self.assertRaises(FileNotFoundError):
            analyze_run(metadata, control_dir=empty_control)

        (empty_control / "results.jsonl").write_text("{not json}\n", encoding="utf-8")
        with self.assertRaises(ValueError):
            analyze_run(metadata, control_dir=empty_control)

        (empty_control / "results.jsonl").write_text("{}\n", encoding="utf-8")
        with self.assertRaises(FileNotFoundError):
            analyze_run(metadata, control_dir=empty_control)

        (empty_control / "result.json").write_text('{"ok": true}', encoding="utf-8")
        (empty_control / "host-result.json").write_text("{broken", encoding="utf-8")
        with self.assertRaises(ValueError):
            analyze_run(metadata, control_dir=empty_control)

        with self.assertRaises(ValueError):
            analyze_run({"component": "tool-fs"}, control_dir=empty_control)


if __name__ == "__main__":
    unittest.main()
