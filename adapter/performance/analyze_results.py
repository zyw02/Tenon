"""Offline result analysis for the DSH Web component benchmarks.

Reads ``results.jsonl``, ``result.json`` and optional ``host-result.json`` from a
control directory (defaulting to ``metadata['control_dir']`` returned by
``web_workloads.prepare``). Never launches processes or contacts live APIs.

Validity (``job['valid']`` / ``job['ok']``) combines driver success (``driverOk``)
with functional checks; non-compliant model attempts are kept in ``jobs`` and in
``all`` aggregates, never retried or discarded. ``driverFailed`` flags and
``counts['driverErrors']`` only reflect driver-reported job or turn failures.

Percentiles use linear interpolation on sorted samples x[0]..x[n-1]:
    pos = p * (n - 1), lo = floor(pos), hi = ceil(pos)
    value = x[lo] + (x[hi] - x[lo]) * (pos - lo)
so p95 uses p=0.95. ``median`` is the middle value (or mean of the two middle
values). Empty groups report ``count: 0`` and ``None`` (JSON null) statistics.

Layout of returned dict:
    valid, errors, counts {valid, invalid, driverErrors, ...},
    result (result.json), hostResult, hostCleanup, providerCalls,
    aggregates: {phase: {'all': group, 'valid': group}} where each group is
        {'count': n, 'stats': {metric: {min, median, mean, max, p95}}},
    jobs: per-job metrics, whitelisted per-turn summaries/tool spans/tool result
        texts and finalAssistantText (raw session events are never copied).
"""

from __future__ import annotations

import json
import math
import re
import statistics
from collections.abc import Mapping
from pathlib import Path
from typing import Any

__all__ = ["METRIC_NAMES", "analyze_run"]

METRIC_NAMES = (
    "totalRunMs",
    "totalTurnMs",
    "totalLlmMs",
    "totalToolMs",
    "createMs",
    "disposeMs",
)

_SKILL_MARKER = "ALPHA_SKILL_BODY_MARKER_5C9A"
_FETCH_MARKER = "AIOS_BENCH_FETCH_BODY_OK_7F3A9C"
_MOCK_BASH_MARKER = "BENCH_PERSISTENT_BASH_OK"
_SCHEDULE_TOOLS = ("schedule_create", "schedule_view", "schedule_edit")
_DELETED_TEXT_RE = re.compile(r"""["']?deleted["']?\s*[:=]\s*true\b""", re.IGNORECASE)
_MISSING = object()


def _number(value: Any) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return 0.0
    number = float(value)
    return number if math.isfinite(number) else 0.0


def _percentile(sorted_values: list[float], p: float) -> float:
    """Linear-interpolated percentile (p in [0, 1]) for a non-empty sorted list."""
    if len(sorted_values) == 1:
        return sorted_values[0]
    pos = p * (len(sorted_values) - 1)
    lo = math.floor(pos)
    hi = math.ceil(pos)
    return sorted_values[lo] + (sorted_values[hi] - sorted_values[lo]) * (pos - lo)


def _stats(values: list[float]) -> dict[str, float | None]:
    if not values:
        return {key: None for key in ("min", "median", "mean", "max", "p95")}
    ordered = sorted(values)
    return {
        "min": ordered[0],
        "median": float(statistics.median(ordered)),
        "mean": statistics.fmean(ordered),
        "max": ordered[-1],
        "p95": _percentile(ordered, 0.95),
    }


def _aggregate(jobs: list[dict[str, Any]]) -> dict[str, Any]:
    return {
        "count": len(jobs),
        "stats": {
            name: _stats([_number(job[name]) for job in jobs])
            for name in METRIC_NAMES
        },
    }


def _clean_span(span: Any) -> dict[str, Any]:
    if not isinstance(span, dict):
        return {"callId": None, "name": None, "durationMs": None, "ok": None}
    return {
        "callId": span.get("callId"),
        "name": span.get("name"),
        "startTime": span.get("startTime"),
        "endTime": span.get("endTime"),
        "durationMs": span.get("durationMs"),
        "ok": span.get("ok"),
    }


def _clean_result(result: Any) -> dict[str, Any]:
    if not isinstance(result, dict):
        return {"callId": None, "isError": True, "text": "", "error": None}
    return {
        "callId": result.get("callId"),
        "isError": result.get("isError") is True,
        "text": result["text"] if isinstance(result.get("text"), str) else "",
        "error": result.get("error"),
    }


def _contains_deleted_json(value: Any, depth: int = 0) -> bool:
    """Find boolean/string ``deleted: true`` in nested JSON or JSON strings."""
    if depth > 20:
        return False
    if isinstance(value, dict):
        deleted = value.get("deleted", _MISSING)
        if deleted is True or (isinstance(deleted, str) and deleted.lower() == "true"):
            return True
        return any(_contains_deleted_json(item, depth + 1) for item in value.values())
    if isinstance(value, list):
        return any(_contains_deleted_json(item, depth + 1) for item in value)
    if isinstance(value, str) and "deleted" in value:
        stripped = value.strip()
        if stripped.startswith(("{", "[")):
            try:
                parsed = json.loads(stripped)
            except (json.JSONDecodeError, ValueError):
                return False
            return _contains_deleted_json(parsed, depth + 1)
    return False


def _deleted_evidence(
    tool_results: list[dict[str, Any]], raw_turns: list[Any]
) -> bool:
    """Check tool result text, result JSON and raw tool/result event payloads.

    Prompt/assistant text is deliberately excluded because prompts mention
    ``deleted=true`` as instructions.
    """
    for result in tool_results:
        text = result["text"]
        if _DELETED_TEXT_RE.search(text):
            return True
        if _contains_deleted_json(result) or _contains_deleted_json(text):
            return True
    for turn in raw_turns:
        if not isinstance(turn, dict):
            continue
        events = turn.get("events")
        if not isinstance(events, list):
            continue
        for event in events:
            if isinstance(event, dict) and event.get("type") == "tool/result":
                data = event.get("data")
                serialized = json.dumps(data, ensure_ascii=False)
                if _DELETED_TEXT_RE.search(serialized) or _contains_deleted_json(data):
                    return True
    return False


def _todo_write_evidence(raw_turns: list[Any], mode: Any) -> bool:
    """Require the native durable todo/write fold, not just a tool summary."""
    first_content = "Benchmark first task" if mode == "mock" else "Benchmark first todo item"
    second_content = "Benchmark second task" if mode == "mock" else "Benchmark second todo item"
    for turn in raw_turns:
        if not isinstance(turn, dict):
            continue
        for event in turn.get("events") or []:
            if not isinstance(event, dict) or event.get("type") != "todo/write":
                continue
            data = event.get("data")
            todos = data.get("todos") if isinstance(data, dict) else None
            if not isinstance(todos, list) or len(todos) != 2:
                continue
            first, second = todos
            if (
                isinstance(first, dict)
                and isinstance(second, dict)
                and first.get("content") == first_content
                and first.get("status") == "in_progress"
                and second.get("content") == second_content
                and second.get("status") == "pending"
            ):
                return True
    return False


def _presented_evidence(raw_turns: list[Any], deliverable: str) -> bool:
    if not deliverable:
        return False
    for turn in raw_turns:
        if not isinstance(turn, dict):
            continue
        summary = turn.get("summary")
        spans = summary.get("toolSpans") if isinstance(summary, dict) else None
        call_ids = {
            span.get("callId")
            for span in (spans or [])
            if isinstance(span, dict)
        }
        for event in turn.get("events") or []:
            if not isinstance(event, dict) or event.get("type") != "deliverables/presented":
                continue
            data = event.get("data")
            if not isinstance(data, dict):
                continue
            files = data.get("files")
            if (
                data.get("callId") in call_ids
                and isinstance(files, list)
                and len(files) == 1
                and isinstance(files[0], dict)
                and files[0].get("path") == deliverable
                and files[0].get("description") == "Quarterly delivery report"
            ):
                return True
    return False


def _schedule_list_evidence(tool_results: list[dict[str, Any]]) -> bool:
    for result in tool_results:
        try:
            value = json.loads(result["text"])
        except (json.JSONDecodeError, TypeError):
            continue
        if (
            isinstance(value, dict)
            and value.get("items") == []
            and value.get("shown") == 0
            and value.get("total") == 0
            and value.get("limit") == 50
            and value.get("offset") == 0
        ):
            return True
    return False


def _final_assistant_text(turn: dict[str, Any], summary: dict[str, Any]) -> str:
    direct = summary.get("finalAssistantText")
    if isinstance(direct, str):
        return direct
    # Reanalysis of early raw records predates the explicit finalAssistantText
    # field. Recover the last non-empty assistant message from native events.
    final = ""
    for event in turn.get("events") or []:
        if not isinstance(event, dict) or event.get("type") != "assistant/message":
            continue
        data = event.get("data")
        message = data.get("message") if isinstance(data, dict) else None
        content = message.get("content") if isinstance(message, dict) else None
        if not isinstance(content, list):
            continue
        text = "".join(
            block.get("text", "")
            for block in content
            if isinstance(block, dict) and block.get("type") == "text"
        )
        if text:
            final = text
    if final:
        return final
    fallback = summary.get("assistantText")
    return fallback if isinstance(fallback, str) else ""


def _tool_evidence_errors(
    metadata: Mapping[str, Any],
    summaries: list[dict[str, Any]],
    tool_results: list[dict[str, Any]],
    raw_turns: list[Any],
) -> list[str]:
    component = metadata.get("component")
    mode = metadata.get("mode")
    all_text = "\n".join(result["text"] for result in tool_results)
    per_turn_text = [
        "\n".join(result["text"] for result in summary["toolResults"])
        for summary in summaries
    ]
    errors: list[str] = []

    def require_in_results(needle: str, label: str) -> None:
        if not needle or needle not in all_text:
            errors.append(f"missing tool-result evidence for {label}: expected {needle!r}")

    if component in ("tool-fs", "tool-registry-native"):
        require_in_results(str(metadata.get("marker_text") or ""), component)
    elif component in ("skill-filesystem", "tool-skill"):
        require_in_results(_SKILL_MARKER, component)
    elif component == "web-fetch-http":
        require_in_results(_FETCH_MARKER, component)
    elif component == "tool-todo":
        require_in_results(
            "Updated todo list: 1 pending, 1 in progress, 0 completed.", component
        )
        if not _todo_write_evidence(raw_turns, mode):
            errors.append(
                "missing native todo/write event with the expected two items and statuses"
            )
    elif component == "tool-present":
        deliverable = str(metadata.get("deliverable_file") or "")
        require_in_results(f"Presented {deliverable}", component)
        if not _presented_evidence(raw_turns, deliverable):
            errors.append(
                "missing native deliverables/presented event with the exact deliverable path"
            )
    elif component == "tool-ask-user":
        require_in_results("Option A", component)
    elif component == "persistent-bash":
        if mode == "mock":
            require_in_results(_MOCK_BASH_MARKER, "mock persistent-bash")
        elif mode == "real":
            markers = metadata.get("expected_final_markers") or metadata.get("final_markers") or []
            for index in range(min(2, len(markers))):
                marker = str(markers[index])
                observed = per_turn_text[index] if index < len(per_turn_text) else ""
                if marker not in observed:
                    errors.append(
                        f"real bash turn {index + 1} tool result missing exact output {marker!r}"
                    )
    elif component == "tool-schedule" and mode == "mock":
        if not _schedule_list_evidence(tool_results):
            errors.append(
                "mock schedule_list result must be an empty page with limit=50 and offset=0"
            )
    elif component == "tool-schedule" and mode == "real":
        observed_names = [
            name for summary in summaries for name in summary["toolNames"]
        ]
        missing = [name for name in _SCHEDULE_TOOLS if name not in observed_names]
        if missing:
            errors.append(f"real schedule missing tool calls: {', '.join(missing)}")
        if not _deleted_evidence(tool_results, raw_turns):
            errors.append("real schedule tool results missing deleted=true evidence")
    return errors


def _validate_job(
    record: dict[str, Any], metadata: Mapping[str, Any]
) -> dict[str, Any]:
    errors: list[str] = []
    driver_ok = record.get("ok") is True
    driver_error = record.get("error")
    driver_failed = not driver_ok or driver_error is not None
    if not driver_ok:
        errors.append(f"driver job.ok is not true (error={driver_error!r})")

    raw_turns = record.get("turns")
    if not isinstance(raw_turns, list):
        raw_turns = []
        errors.append("driver turns field is not a list")
    raw_turns = [item if isinstance(item, dict) else {} for item in raw_turns]

    expected_tools = metadata.get("expected_tools_per_turn") or []
    expected_markers = (
        metadata.get("expected_final_markers")
        if metadata.get("expected_final_markers") is not None
        else metadata.get("final_markers")
    ) or []
    expected_turns = metadata.get("expected_turns_per_job")
    if not isinstance(expected_turns, int) or isinstance(expected_turns, bool):
        expected_turns = len(expected_tools)
    expected_preset = metadata.get("preset")

    if len(raw_turns) != expected_turns:
        errors.append(
            f"turn count mismatch: expected {expected_turns}, got {len(raw_turns)}"
        )
    if record.get("preset", expected_preset) != expected_preset:
        errors.append(
            f"job preset mismatch: expected {expected_preset!r}, got {record.get('preset')!r}"
        )

    out_turns: list[dict[str, Any]] = []
    flat_spans: list[dict[str, Any]] = []
    flat_results: list[dict[str, Any]] = []
    clean_summaries: list[dict[str, Any]] = []

    for index, turn in enumerate(raw_turns):
        label = f"turn {index + 1}"
        if turn.get("error") is not None:
            driver_failed = True
            errors.append(f"{label} driver error: {turn.get('error')!r}")
        if turn.get("preset") != expected_preset:
            errors.append(
                f"{label} preset mismatch: expected {expected_preset!r}, "
                f"got {turn.get('preset')!r}"
            )

        summary = turn.get("summary")
        if not isinstance(summary, dict):
            summary = {}
            errors.append(f"{label} missing summary object")

        tool_names = [
            name for name in (summary.get("toolNames") or []) if isinstance(name, str)
        ]
        expected_names = expected_tools[index] if index < len(expected_tools) else None
        if expected_names is None or tool_names != list(expected_names):
            errors.append(
                f"{label} tool names mismatch: expected {expected_names!r}, got {tool_names!r}"
            )

        raw_results = summary.get("toolResults")
        raw_results = raw_results if isinstance(raw_results, list) else []
        results = [_clean_result(item) for item in raw_results]
        if len(results) != len(tool_names) or (
            expected_names is not None and len(results) != len(expected_names)
        ):
            errors.append(
                f"{label} tool result count mismatch: {len(results)} results for "
                f"{len(tool_names)} tool calls (expected {len(expected_names or [])})"
            )
        for result_index, result in enumerate(results):
            if result["isError"] or result["error"] is not None:
                errors.append(
                    f"{label} tool result {result_index} failed: "
                    f"isError={result['isError']}, error={result['error']!r}, "
                    f"text={result['text']!r}"
                )

        raw_spans = summary.get("toolSpans")
        spans = [_clean_span(item) for item in raw_spans] if isinstance(raw_spans, list) else []
        for span in spans:
            span["turnIndex"] = index
            flat_spans.append(span)
        for result in results:
            flat_result = dict(result, turnIndex=index)
            flat_results.append(flat_result)

        assistant_text = (
            summary.get("assistantText")
            if isinstance(summary.get("assistantText"), str)
            else ""
        )
        final_assistant_text = _final_assistant_text(turn, summary)
        marker = expected_markers[index] if index < len(expected_markers) else None
        if marker is not None and final_assistant_text.strip() != str(marker).strip():
            errors.append(
                f"{label} final assistant text must be exactly {marker!r}, "
                f"got {final_assistant_text!r}"
            )

        clean_summary = {
            "turnMs": _number(summary.get("turnMs")),
            "llmMs": _number(summary.get("llmMs")),
            "toolMs": _number(summary.get("toolMs")),
            "toolNames": tool_names,
            "toolSpans": [_clean_span(span) for span in spans],
            "toolResults": results,
            "assistantText": assistant_text,
            "finalAssistantText": final_assistant_text,
        }
        clean_summaries.append(clean_summary)
        out_turns.append(
            {
                "index": index,
                "runMs": _number(turn.get("runMs")),
                "preset": turn.get("preset"),
                **clean_summary,
            }
        )

    # Evidence checks read clean per-turn results (already stripped of raw events).
    evidence_errors = _tool_evidence_errors(
        metadata, clean_summaries, flat_results, raw_turns
    )
    # Keep the deleted-text check from matching only top-level toolResults list
    # strings: _deleted_evidence receives raw turn events for nested JSON evidence.
    errors.extend(evidence_errors)

    total_run_ms = sum(_number(turn.get("runMs")) for turn in raw_turns)
    total_turn_ms = sum(turn["turnMs"] for turn in clean_summaries)
    total_llm_ms = sum(turn["llmMs"] for turn in clean_summaries)
    total_tool_ms = sum(turn["toolMs"] for turn in clean_summaries)
    create_ms = _number(record.get("createMs"))
    dispose_ms = _number(record.get("disposeMs"))

    valid = not errors
    return {
        "id": record.get("id"),
        "phase": record.get("phase"),
        "ok": valid,
        "valid": valid,
        "driverOk": driver_ok,
        "driverFailed": driver_failed,
        "driverError": driver_error,
        "errors": errors,
        "createMs": create_ms,
        "disposeMs": dispose_ms,
        "totalRunMs": total_run_ms,
        "totalTurnMs": total_turn_ms,
        "totalLlmMs": total_llm_ms,
        "totalToolMs": total_tool_ms,
        "finalAssistantText": out_turns[-1]["finalAssistantText"] if out_turns else "",
        "toolSpans": flat_spans,
        "toolResults": flat_results,
        "turns": out_turns,
    }


def _read_json_file(path: Path) -> dict[str, Any]:
    if not path.is_file():
        raise FileNotFoundError(f"required benchmark result file not found: {path}")
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise ValueError(f"invalid JSON in {path}: {exc}") from exc
    if not isinstance(value, dict):
        raise ValueError(f"expected JSON object in {path}, got {type(value).__name__}")
    return value


def _read_jsonl(path: Path) -> list[dict[str, Any]]:
    if not path.is_file():
        raise FileNotFoundError(f"required benchmark results file not found: {path}")
    records: list[dict[str, Any]] = []
    for line_number, line in enumerate(
        path.read_text(encoding="utf-8").splitlines(), start=1
    ):
        if not line.strip():
            continue
        try:
            value = json.loads(line)
        except json.JSONDecodeError as exc:
            raise ValueError(f"invalid JSON on {path} line {line_number}: {exc}") from exc
        if not isinstance(value, dict):
            raise ValueError(
                f"expected JSON object on {path} line {line_number}, got {type(value).__name__}"
            )
        records.append(value)
    return records


def analyze_run(
    metadata: Mapping[str, Any], control_dir: str | Path | None = None
) -> dict[str, Any]:
    """Analyze one completed (or partially failed) benchmark control directory.

    ``metadata`` is the dict returned by :func:`web_workloads.prepare`. Missing or
    malformed required result files raise explicit ``FileNotFoundError`` or
    ``ValueError``; job/model validation failures are reported in the returned
    dict without dropping or retrying any attempt.
    """
    if not isinstance(metadata, Mapping):
        raise TypeError("metadata must be a mapping returned by web_workloads.prepare")
    for field in ("component", "mode", "preset"):
        if not metadata.get(field):
            raise ValueError(f"metadata missing required field {field!r}")

    if control_dir is None:
        configured = (
            metadata.get("control_dir")
            or metadata.get("control")
            or (
                Path(str(metadata["run_dir"])) / "control"
                if metadata.get("run_dir")
                else None
            )
        )
        if configured is None:
            raise ValueError("control_dir not provided and metadata has no control_dir")
        control = Path(str(configured))
    else:
        control = Path(control_dir)

    raw_jobs = _read_jsonl(control / "results.jsonl")
    result_doc = _read_json_file(control / "result.json")
    host_path = control / "host-result.json"
    host_doc = _read_json_file(host_path) if host_path.exists() else None

    jobs = [_validate_job(record, metadata) for record in raw_jobs]

    expected_warmup = int(metadata.get("warmup_count") or 0)
    expected_measured = int(metadata.get("iteration_count") or 0)
    expected_total = expected_warmup + expected_measured
    warmup_jobs = [job for job in jobs if job["phase"] == "warmup"]
    measured_jobs = [job for job in jobs if job["phase"] == "measured"]
    unknown_phase = len(jobs) - len(warmup_jobs) - len(measured_jobs)

    run_errors: list[str] = []
    if result_doc.get("ok") is not True:
        run_errors.append(
            f"driver result.json reports ok={result_doc.get('ok')!r}"
        )
    if len(warmup_jobs) != expected_warmup:
        run_errors.append(
            f"warmup job count mismatch: expected {expected_warmup}, got {len(warmup_jobs)}"
        )
    if len(measured_jobs) != expected_measured:
        run_errors.append(
            f"measured job count mismatch: expected {expected_measured}, "
            f"got {len(measured_jobs)}"
        )
    if unknown_phase:
        run_errors.append(f"{unknown_phase} job(s) have missing or invalid phase")

    counts = {
        "expectedTotal": expected_total,
        "expectedWarmup": expected_warmup,
        "expectedMeasured": expected_measured,
        "total": len(jobs),
        "warmup": len(warmup_jobs),
        "measured": len(measured_jobs),
        "valid": sum(1 for job in jobs if job["valid"]),
        "invalid": sum(1 for job in jobs if not job["valid"]),
        "driverErrors": sum(1 for job in jobs if job["driverFailed"]),
    }

    host_cleanup: dict[str, Any] | None = None
    provider_calls: Any = None
    if host_doc is not None:
        cleanup_keys = ("cleanupError", "processesClean", "socketsClean")
        host_cleanup = {key: host_doc[key] for key in cleanup_keys if key in host_doc}
        provider_calls = host_doc.get("providerCalls")

    aggregates = {
        phase: {
            "all": _aggregate(phase_jobs),
            "valid": _aggregate([job for job in phase_jobs if job["valid"]]),
        }
        for phase, phase_jobs in (("warmup", warmup_jobs), ("measured", measured_jobs))
    }

    return {
        "component": metadata.get("component"),
        "mode": metadata.get("mode"),
        "architecture": metadata.get("architecture"),
        "preset": metadata.get("preset"),
        "provider": metadata.get("provider"),
        "model": metadata.get("model"),
        "runDir": metadata.get("run_dir"),
        "controlDir": str(control),
        "valid": not run_errors and counts["invalid"] == 0,
        "errors": run_errors,
        "counts": counts,
        "result": result_doc,
        "hostResult": host_doc,
        "hostCleanup": host_cleanup,
        "providerCalls": provider_calls,
        "aggregates": aggregates,
        "jobs": jobs,
    }
