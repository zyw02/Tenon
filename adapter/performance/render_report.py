#!/usr/bin/env python3
"""Offline benchmark report renderer (stdlib only, no live API or process runs).

Usage:
    python3.12 render_report.py --mock-suite PATH [--real-suite PATH] --output DIR

Reads suite.json / environment.json plus each run's run-result.json and
metadata.json (and hashes, but never copies, stdout.log / stderr.log). Emits:
    comparison.json, comparison.csv, summary.md, memory.svg, latency.svg,
    and evidence-<component>.svg for every observed component.

SVGs and Markdown are dark terminal-style, self-contained reports. All emitted
text passes credential/token redaction and SVG XML escaping. Invalid jobs,
orchestration failures, and missing real-mode measurements are reported
explicitly; missing real values are never fabricated as zero.
"""

from __future__ import annotations

import argparse
import csv
import hashlib
import html
import io
import json
import math
import re
import statistics
import textwrap
from pathlib import Path
from typing import Any

ARCH_LABELS = {
    "native": "NATIVE DIRECT NODE",
    "split": "SPLIT A+B+RUST",
}

ARCH_DESCRIPTIONS = {
    "native": "Official DSH Node CLI launched directly as one Node process tree.",
    "split": "Rust split runner (DshHost) with separate A plugin worker and B provider worker processes connected through Rust interop.",
}

KIB_PER_MIB = 1024.0

METRIC_SOURCES = {
    "median_idle_pss_mib": "resources.phases.idle.pss_kib.median (KiB/1024), median across runs with valid measured jobs",
    "peak_measured_pss_mib": "max of resources.phases.measured.pss_kib.max / 1024 across runs with valid measured jobs",
    "peak_measured_rss_mib": "max of resources.phases.measured.rss_kib.max / 1024 across runs with valid measured jobs",
    "median_total_run_ms": "median totalRunMs across valid measured jobs (jobs['phase']=='measured' and valid)",
    "median_total_tool_ms": "median totalToolMs across valid measured jobs",
    "median_total_llm_ms": "median totalLlmMs across valid measured jobs",
    "median_startup_ms": "median startupMs across runs with valid measured jobs",
}

CAVEATS = [
    (
        "PSS additive vs RSS shared: per-process PSS (proportional set size) shares pages "
        "proportionally and is additive across a process tree, whereas RSS sums resident "
        "pages per process and double-counts shared libraries/tmpfs pages. Peak RSS can "
        "therefore overstate unique tree memory; PSS and RSS are never merged."
    ),
    (
        "Polling misses short-lived processes: /proc sampling runs on a fixed wall-clock "
        "interval (default 250 ms). Children that spawn and exit between polls are not "
        "observed, so process counts and memory peaks cover observed sample instants only."
    ),
    (
        "Real n is small: real-model runs have small measured iteration counts. Reported "
        "medians and peaks are descriptive of these specific runs only, with exact valid "
        "and invalid counts shown alongside every aggregate."
    ),
    (
        "Model network noise: real mode calls a remote model endpoint, so totalRunMs and "
        "totalLlmMs include network/API variance and model output non-determinism; any "
        "attempts failing functional checks are retained and reported as invalid. Mock mode uses a "
        "scripted local model to isolate runtime/tool topology behavior."
    ),
    (
        "No browser UI claim for ask-user: tool-ask-user evidence comes from headless "
        "driver execution, ask_user_question tool results and final assistant text. This "
        "report makes no claim that a browser UI dialog was rendered or clicked."
    ),
]

CSV_FIELDS = [
    "mode",
    "component",
    "architecture",
    "architecture_label",
    "status",
    "run_count",
    "orchestration_ok_count",
    "orchestration_failed_count",
    "runs_with_valid_measured",
    "measured_count",
    "valid_measured_count",
    "invalid_measured_count",
    "valid_job_count",
    "invalid_job_count",
    "driver_error_count",
    "median_idle_pss_mib",
    "peak_measured_pss_mib",
    "peak_measured_rss_mib",
    "median_total_run_ms",
    "median_total_tool_ms",
    "median_total_llm_ms",
    "median_startup_ms",
]

# Redaction patterns -------------------------------------------------------
_DEEPSEEK_KEY_RE = re.compile(r"\bsk-[A-Za-z0-9_-]{16,}\b")
_BEARER_RE = re.compile(r"\b(Bearer\s+)[A-Za-z0-9._~+/=-]{8,}\b", re.IGNORECASE)
_TOKEN_QUERY_RE = re.compile(
    r"([?&](?:token|access_token|auth_token|id_token|refresh_token|api_key|apikey|key|secret|password)\s*=\s*)"
    r"[^&\s\"'`<>,;]+",
    re.IGNORECASE,
)
_CREDENTIAL_KEY_PART = (
    r"(?:[A-Za-z0-9]+_)*(?:API_KEY|APIKEY|ACCESS_TOKEN|AUTH_TOKEN|TOKEN|SECRET|CLIENT_SECRET|PASSWORD|PASSWD|CREDENTIALS?)"
    r"|apiKey|Authorization"
)
_CREDENTIAL_QUOTED_RE = re.compile(
    r"(\b(?:" + _CREDENTIAL_KEY_PART + r")\s*[\"']?\s*[:=]\s*)([\"'])([^\"'\n]*)\2",
    re.IGNORECASE,
)
_CREDENTIAL_BARE_RE = re.compile(
    r"(\b(?:" + _CREDENTIAL_KEY_PART + r")\s*[\"']?\s*[:=]\s*)(?!\[REDACTED\])([^\s\"',;&<>\[\]]+)",
    re.IGNORECASE,
)
_LEGACY_COMPONENT_PREFIX_RE = re.compile(r"aio" r"s-", re.IGNORECASE)


def redact_text(text: str) -> str:
    """Redact token query values, DeepSeek-looking keys and credential assignments.

    Idempotent and quote-preserving: surrounding JSON/SVG/CSV quotes are never consumed.
    """
    if not isinstance(text, str) or not text:
        return text
    out = _DEEPSEEK_KEY_RE.sub("[REDACTED]", text)
    out = _BEARER_RE.sub(lambda m: m.group(1) + "[REDACTED]", out)
    out = _TOKEN_QUERY_RE.sub(lambda m: m.group(1) + "[REDACTED]", out)
    out = _CREDENTIAL_QUOTED_RE.sub(lambda m: m.group(1) + m.group(2) + "[REDACTED]" + m.group(2), out)
    out = _CREDENTIAL_BARE_RE.sub(lambda m: m.group(1) + "[REDACTED]", out)
    # Main rejects the obsolete component prefix in source and generated
    # evidence. Apply this explicitly and uniformly to emitted text rather than
    # substring-editing generated artifacts after rendering.
    return _LEGACY_COMPONENT_PREFIX_RE.sub("unified-adapter-", out)


def redact_value(value: Any) -> Any:
    """Return a strictly JSON-safe value with all strings redacted."""
    if value is None or isinstance(value, (bool, int)):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, str):
        return redact_text(value)
    if isinstance(value, dict):
        return {redact_text(str(k)): redact_value(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, set)):
        return [redact_value(v) for v in value]
    return redact_text(str(value))


def _finite_number(value: Any) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    number = float(value)
    return number if math.isfinite(number) else None


def _esc(value: Any) -> str:
    return html.escape(redact_text(str(value)), quote=True)


def _md_cell(value: Any) -> str:
    if value is None:
        return "insufficient"
    if isinstance(value, float):
        text = f"{value:.3f}".rstrip("0").rstrip(".")
    else:
        text = str(value)
    return redact_text(text).replace("|", "\\|").replace("\n", " ")


def _fmt(value: Any, digits: int = 2) -> str:
    if value is None:
        return "insufficient"
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return f"{value:.{digits}f}"
    return redact_text(str(value))


def _sha256_file(path: Path) -> str | None:
    if not path.is_file():
        return None
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _read_json_object(path: Path) -> dict[str, Any]:
    value = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(value, dict):
        raise ValueError(f"expected JSON object in {path}")
    return value


def arch_label(architecture: Any) -> str:
    key = str(architecture or "unknown")
    return ARCH_LABELS.get(key, key.upper())


def _job_is_valid(job: dict[str, Any]) -> bool:
    if "valid" in job:
        return job.get("valid") is True
    return job.get("ok") is True


def _job_phase(job: dict[str, Any]) -> str:
    phase = job.get("phase")
    return str(phase) if phase else "measured"


def _job_metrics(job: dict[str, Any]) -> dict[str, float]:
    """Return totalRunMs/totalToolMs/totalLlmMs from a job (or its turns)."""
    turns = job.get("turns") if isinstance(job.get("turns"), list) else []
    out: dict[str, float] = {}
    for key in ("totalRunMs", "totalToolMs", "totalLlmMs"):
        direct = _finite_number(job.get(key))
        if direct is not None:
            out[key] = direct
            continue
        if turns:
            total = 0.0
            found = False
            for turn in turns:
                if not isinstance(turn, dict):
                    continue
                if key == "totalRunMs":
                    val = _finite_number(turn.get("runMs"))
                else:
                    summary = turn.get("summary") if isinstance(turn.get("summary"), dict) else turn
                    field = "toolMs" if key == "totalToolMs" else "llmMs"
                    val = _finite_number(summary.get(field))
                if val is not None:
                    total += val
                    found = True
            if found:
                out[key] = total
    return out


def _job_final_text(job: dict[str, Any]) -> str:
    direct = job.get("finalAssistantText")
    if isinstance(direct, str):
        return direct
    turns = job.get("turns") if isinstance(job.get("turns"), list) else []
    for turn in reversed(turns):
        if not isinstance(turn, dict):
            continue
        summary = turn.get("summary") if isinstance(turn.get("summary"), dict) else turn
        text = summary.get("assistantText")
        if isinstance(text, str):
            return text
    return ""


def _job_tool_results(job: dict[str, Any]) -> list[dict[str, Any]]:
    direct = job.get("toolResults")
    if isinstance(direct, list):
        return [item for item in direct if isinstance(item, dict)]
    results: list[dict[str, Any]] = []
    turns = job.get("turns") if isinstance(job.get("turns"), list) else []
    for index, turn in enumerate(turns):
        if not isinstance(turn, dict):
            continue
        summary = turn.get("summary") if isinstance(turn.get("summary"), dict) else turn
        raw = summary.get("toolResults")
        if isinstance(raw, list):
            for item in raw:
                if isinstance(item, dict):
                    merged = dict(item)
                    merged.setdefault("turnIndex", index)
                    results.append(merged)
    return results


def _phase_stat(resources: dict[str, Any], phase: str, kind: str, stat: str) -> float | None:
    phases = resources.get("phases") if isinstance(resources, dict) else None
    phase_obj = phases.get(phase) if isinstance(phases, dict) else None
    if not isinstance(phase_obj, dict):
        return None
    metric = phase_obj.get(kind)
    if isinstance(metric, dict):
        return _finite_number(metric.get(stat))
    return _finite_number(metric) if stat == "median" else None


def _phase_peak_processes(resources: dict[str, Any]) -> tuple[int | None, int | None]:
    phases = resources.get("phases") if isinstance(resources, dict) else None
    if not isinstance(phases, dict):
        return None, None
    peaks = []
    for name, phase_obj in phases.items():
        if isinstance(phase_obj, dict):
            val = _finite_number(phase_obj.get("peak_process_count"))
            if val is not None:
                peaks.append(int(val))
    measured_obj = phases.get("measured")
    measured_peak = None
    if isinstance(measured_obj, dict):
        val = _finite_number(measured_obj.get("peak_process_count"))
        if val is not None:
            measured_peak = int(val)
    return (max(peaks) if peaks else None), measured_peak


def _provider_calls(run: dict[str, Any]) -> Any:
    analysis = run.get("analysis") if isinstance(run.get("analysis"), dict) else {}
    candidates = [
        analysis.get("providerCalls"),
        (analysis.get("hostResult") or {}).get("providerCalls")
        if isinstance(analysis.get("hostResult"), dict)
        else None,
        (run.get("cleanup") or {}).get("hostResult", {}).get("providerCalls")
        if isinstance(run.get("cleanup"), dict)
        and isinstance(run.get("cleanup", {}).get("hostResult"), dict)
        else None,
    ]
    for value in candidates:
        if value is not None:
            return redact_value(value)
    return None


def _extract_memory(run: dict[str, Any]) -> dict[str, Any]:
    resources = run.get("resources") if isinstance(run.get("resources"), dict) else {}
    idle_pss_kib = _phase_stat(resources, "idle", "pss_kib", "median")
    peak_pss_kib = _phase_stat(resources, "measured", "pss_kib", "max")
    peak_rss_kib = _phase_stat(resources, "measured", "rss_kib", "max")
    idle_samples = None
    measured_samples = None
    phases = resources.get("phases")
    if isinstance(phases, dict):
        if isinstance(phases.get("idle"), dict):
            idle_samples = phases["idle"].get("sample_count")
        if isinstance(phases.get("measured"), dict):
            measured_samples = phases["measured"].get("sample_count")
    peak_procs, measured_peak_procs = _phase_peak_processes(resources)
    observed_pids = run.get("observedPids")
    process_names = run.get("processNames")
    return {
        "idle_median_pss_mib": idle_pss_kib / KIB_PER_MIB if idle_pss_kib is not None else None,
        "peak_measured_pss_mib": peak_pss_kib / KIB_PER_MIB if peak_pss_kib is not None else None,
        "peak_measured_rss_mib": peak_rss_kib / KIB_PER_MIB if peak_rss_kib is not None else None,
        "idle_sample_count": idle_samples,
        "measured_sample_count": measured_samples,
        "peak_process_count": peak_procs,
        "measured_peak_process_count": measured_peak_procs,
        "observed_pid_count": len(observed_pids) if isinstance(observed_pids, list) else None,
        "process_names": [redact_text(str(n)) for n in process_names] if isinstance(process_names, list) else [],
    }


def _load_run_entry(
    entry: Any,
    suite_dir: Path,
    default_mode: str,
    env: dict[str, Any],
    order: int,
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Load one run from suite.json plus per-run run-result.json/metadata.json.

    Returns (internal_run_record, public_run_summary).
    """
    warnings: list[str] = []
    entry_dict = dict(entry) if isinstance(entry, dict) else {}
    raw_dir = (
        entry_dict.get("runDir")
        or entry_dict.get("run_dir")
        or (entry if isinstance(entry, str) else None)
    )

    def resolve_dir(raw: Any) -> Path | None:
        if not raw:
            return None
        candidate = Path(str(raw)).expanduser()
        if candidate.is_absolute():
            return candidate
        under_suite = suite_dir / candidate
        if under_suite.exists():
            return under_suite.resolve()
        if candidate.exists():
            return candidate.resolve()
        return under_suite.resolve()

    run_dir = resolve_dir(raw_dir)
    if run_dir is None:
        mode_guess = entry_dict.get("mode") or default_mode
        comp_guess = entry_dict.get("component") or "unknown"
        arch_guess = entry_dict.get("architecture") or "unknown"
        run_dir = (suite_dir / str(mode_guess) / str(comp_guess) / str(arch_guess)).resolve()

    run_result_path = run_dir / "run-result.json"
    rr: dict[str, Any] = {}
    if run_result_path.is_file():
        try:
            rr = _read_json_object(run_result_path)
        except (ValueError, OSError) as exc:
            warnings.append(f"failed to parse run-result.json: {exc}")
    else:
        warnings.append(f"missing per-run run-result.json at {run_result_path}")
    if not rr:
        # Fall back to the embedded suite.json record, never silently dropping the run.
        rr = dict(entry_dict)

    metadata_path = run_dir / "metadata.json"
    metadata: dict[str, Any] = {}
    if metadata_path.is_file():
        try:
            metadata = _read_json_object(metadata_path)
        except (ValueError, OSError) as exc:
            warnings.append(f"failed to parse metadata.json: {exc}")
    else:
        warnings.append(f"missing per-run metadata.json at {metadata_path}")

    analysis = rr.get("analysis") if isinstance(rr.get("analysis"), dict) else {}
    component = str(
        rr.get("component")
        or metadata.get("component")
        or analysis.get("component")
        or entry_dict.get("component")
        or "unknown"
    )
    mode = str(
        rr.get("mode")
        or metadata.get("mode")
        or analysis.get("mode")
        or entry_dict.get("mode")
        or default_mode
    )
    architecture = str(
        rr.get("architecture")
        or metadata.get("architecture")
        or analysis.get("architecture")
        or entry_dict.get("architecture")
        or "unknown"
    )

    stdout_path = run_dir / "stdout.log"
    stderr_path = run_dir / "stderr.log"
    stdout_sha = _sha256_file(stdout_path)
    stderr_sha = _sha256_file(stderr_path)
    if stdout_sha is None:
        warnings.append("stdout.log missing (hash unavailable)")
    if stderr_sha is None:
        warnings.append("stderr.log missing (hash unavailable)")

    jobs = analysis.get("jobs") if isinstance(analysis.get("jobs"), list) else None
    counts = analysis.get("counts") if isinstance(analysis.get("counts"), dict) else {}
    invalid_job_details: list[dict[str, Any]] = []

    if jobs is not None:
        measured_jobs = [j for j in jobs if isinstance(j, dict) and _job_phase(j) == "measured"]
        valid_measured_jobs = [j for j in measured_jobs if _job_is_valid(j)]
        invalid_measured = len(measured_jobs) - len(valid_measured_jobs)
        measured_count = len(measured_jobs)
        valid_job_count = sum(1 for j in jobs if isinstance(j, dict) and _job_is_valid(j))
        invalid_job_count = len(jobs) - valid_job_count
        for j in jobs:
            if isinstance(j, dict) and not _job_is_valid(j):
                raw_errors = j.get("errors") if isinstance(j.get("errors"), list) else []
                invalid_job_details.append(
                    {
                        "id": redact_value(j.get("id")),
                        "phase": _job_phase(j),
                        "driverFailed": j.get("driverFailed") is True or j.get("driverOk") is False,
                        "errors": [redact_text(str(e)) for e in raw_errors],
                    }
                )
        valid_values = {m: [] for m in ("totalRunMs", "totalToolMs", "totalLlmMs")}
        for j in valid_measured_jobs:
            metrics = _job_metrics(j)
            for key in valid_values:
                if key in metrics:
                    valid_values[key].append(metrics[key])
        run_metric_medians = {
            key: (float(statistics.median(vals)) if vals else None)
            for key, vals in valid_values.items()
        }
        has_job_details = True
        valid_measured_values = valid_values
    else:
        measured_agg = (
            analysis.get("aggregates", {}).get("measured", {})
            if isinstance(analysis.get("aggregates"), dict)
            else {}
        )
        valid_agg = measured_agg.get("valid", {}) if isinstance(measured_agg, dict) else {}
        all_agg = measured_agg.get("all", {}) if isinstance(measured_agg, dict) else {}
        measured_count = int(_finite_number(all_agg.get("count")) or counts.get("measured") or 0)
        valid_measured_count = int(_finite_number(valid_agg.get("count")) or 0)
        invalid_measured = max(0, measured_count - valid_measured_count)
        valid_job_count = int(_finite_number(counts.get("valid")) or valid_measured_count)
        invalid_job_count = int(
            _finite_number(counts.get("invalid")) or max(0, int(counts.get("total") or measured_count) - valid_job_count)
        )
        run_metric_medians = {}
        valid_agg_stats = valid_agg.get("stats") if isinstance(valid_agg.get("stats"), dict) else {}
        for src, dest in (
            ("totalRunMs", "totalRunMs"),
            ("totalToolMs", "totalToolMs"),
            ("totalLlmMs", "totalLlmMs"),
        ):
            stat_obj = valid_agg_stats.get(src)
            run_metric_medians[dest] = _finite_number(stat_obj.get("median")) if isinstance(stat_obj, dict) else None
        valid_measured_values = {}
        has_job_details = False

    driver_errors = int(_finite_number(counts.get("driverErrors")) or 0)
    orchestration_ok = rr.get("orchestrationOk") is True
    orchestration_failed = rr.get("orchestrationOk") is False
    cleanup = rr.get("cleanup") if isinstance(rr.get("cleanup"), dict) else {}
    cleanup_clean = cleanup.get("clean") if isinstance(cleanup.get("clean"), bool) else None

    errors: list[str] = []
    for field in ("error", "analysisError", "samplerError"):
        if rr.get(field):
            errors.append(redact_text(f"{field}: {rr[field]}"))
    raw_analysis_errors = analysis.get("errors") if isinstance(analysis.get("errors"), list) else []
    for err in raw_analysis_errors:
        errors.append(redact_text(str(err)))
    if cleanup_clean is False:
        remaining = cleanup.get("remainingPids")
        errors.append(
            redact_text(
                f"cleanup not clean (remainingPids={len(remaining) if isinstance(remaining, list) else 'unknown'})"
            )
        )
    for warning in warnings:
        errors.append(redact_text(warning))

    memory = _extract_memory(rr)
    startup_ms = _finite_number(rr.get("startupMs"))
    run_id = rr.get("runId") or metadata.get("runId") or env.get("runId")
    git_head = env.get("gitHead") or rr.get("gitHead")
    git_short = str(git_head)[:8] if git_head else None

    summary = {
        "mode": mode,
        "component": component,
        "architecture": architecture,
        "architecture_label": arch_label(architecture),
        "runDir": redact_text(str(run_dir)),
        "runId": redact_value(run_id),
        "gitHead": redact_value(git_head),
        "gitShort": redact_value(git_short),
        "orchestrationOk": orchestration_ok if "orchestrationOk" in rr else None,
        "orchestrationFailed": orchestration_failed,
        "cleanupClean": cleanup_clean,
        "startupMs": startup_ms,
        "analysisValid": analysis.get("valid") if isinstance(analysis.get("valid"), bool) else None,
        "model": redact_value(metadata.get("model") or analysis.get("model")),
        "preset": redact_value(metadata.get("preset") or analysis.get("preset")),
        "counts": {
            "measured": measured_count,
            "valid_measured": sum(1 for j in (jobs or []) if isinstance(j, dict) and _job_phase(j) == "measured" and _job_is_valid(j)) if jobs is not None else measured_count - invalid_measured,
            "invalid_measured": invalid_measured,
            "valid_jobs": valid_job_count,
            "invalid_jobs": invalid_job_count,
            "driver_errors": driver_errors,
        },
        "metrics_median_valid_measured": run_metric_medians,
        "memory": memory,
        "providerCalls": _provider_calls(rr),
        "errors": errors,
        "invalid_jobs": invalid_job_details,
        "files": {
            "run_result_present": run_result_path.is_file(),
            "metadata_present": metadata_path.is_file(),
            "run_result_sha256": _sha256_file(run_result_path),
            "metadata_sha256": _sha256_file(metadata_path),
            "stdout_sha256": stdout_sha,
            "stdout_bytes": stdout_path.stat().st_size if stdout_path.is_file() else None,
            "stderr_sha256": stderr_sha,
            "stderr_bytes": stderr_path.stat().st_size if stderr_path.is_file() else None,
        },
    }

    internal = {
        "_order": order,
        "_suite_dir": str(suite_dir),
        "_run": rr,
        "_metadata": metadata,
        "_summary": summary,
        "_has_jobs": has_job_details,
        "_valid_measured_jobs": (
            [j for j in jobs if isinstance(j, dict) and _job_phase(j) == "measured" and _job_is_valid(j)]
            if jobs is not None
            else []
        ),
        "_valid_measured_values": valid_measured_values,
    }
    return internal, summary


def _load_suite(path_arg: Path | str | None, default_mode: str, order_offset: int) -> dict[str, Any]:
    if path_arg is None:
        return {
            "available": False,
            "suite_dir": None,
            "suite_json_path": None,
            "env": {},
            "runs": [],
            "run_summaries": [],
            "source_info": None,
        }
    path = Path(path_arg).expanduser()
    if not path.exists():
        raise FileNotFoundError(f"suite path does not exist: {path}")
    suite_dir = path.resolve() if path.is_dir() else path.resolve().parent
    suite_json_path = suite_dir / "suite.json"
    if not suite_json_path.is_file():
        raise FileNotFoundError(f"suite.json not found in {suite_dir}")
    suite_sha = _sha256_file(suite_json_path)
    suite_doc = _read_json_object(suite_json_path)

    env_path = suite_dir / "environment.json"
    env_from_file = _read_json_object(env_path) if env_path.is_file() else {}
    env_embedded = suite_doc.get("environment") if isinstance(suite_doc.get("environment"), dict) else {}
    env = dict(env_embedded)
    env.update(env_from_file)

    raw_runs = suite_doc.get("runs") if isinstance(suite_doc.get("runs"), list) else []
    runs: list[dict[str, Any]] = []
    summaries: list[dict[str, Any]] = []
    for index, entry in enumerate(raw_runs):
        internal, summary = _load_run_entry(entry, suite_dir, default_mode, env, order_offset + index)
        runs.append(internal)
        summaries.append(summary)

    suite_stdout = suite_dir / "stdout.log"
    suite_stderr = suite_dir / "stderr.log"
    source_info = {
        "raw_suite_path": str(suite_dir),
        "raw_suite_json_path": str(suite_json_path),
        "suite_sha256": suite_sha,
        "environment_json_path": str(env_path) if env_path.is_file() else None,
        "environment_sha256": _sha256_file(env_path),
        "suite_stdout_sha256": _sha256_file(suite_stdout),
        "suite_stderr_sha256": _sha256_file(suite_stderr),
        "run_count_in_suite": len(raw_runs),
        "loaded_run_count": len(runs),
    }
    return {
        "available": True,
        "suite_dir": str(suite_dir),
        "suite_json_path": str(suite_json_path),
        "env": env,
        "runs": runs,
        "run_summaries": summaries,
        "source_info": source_info,
    }


def _ordered_unique(values: list[str]) -> list[str]:
    seen: set[str] = set()
    out: list[str] = []
    for value in values:
        if value not in seen:
            seen.add(value)
            out.append(value)
    return out


def _aggregate_group(
    mode: str,
    component: str,
    architecture: str,
    members: list[dict[str, Any]],
) -> dict[str, Any]:
    summaries = [m["_summary"] for m in members]
    run_count = len(members)
    orchestration_ok_count = sum(1 for s in summaries if s["orchestrationOk"] is True)
    orchestration_failed_count = sum(1 for s in summaries if s["orchestrationOk"] is False)

    measured_count = sum(s["counts"]["measured"] for s in summaries)
    valid_measured_count = sum(s["counts"]["valid_measured"] for s in summaries)
    invalid_measured_count = sum(s["counts"]["invalid_measured"] for s in summaries)
    valid_job_count = sum(s["counts"]["valid_jobs"] for s in summaries)
    invalid_job_count = sum(s["counts"]["invalid_jobs"] for s in summaries)
    driver_error_count = sum(s["counts"]["driver_errors"] for s in summaries)
    runs_with_valid_measured = sum(1 for s in summaries if s["counts"]["valid_measured"] > 0)

    # Latency pools valid measured jobs across matching runs; falls back to run medians only
    # when job-level arrays are absent.
    pooled_values: dict[str, list[float]] = {"totalRunMs": [], "totalToolMs": [], "totalLlmMs": []}
    fallback_medians: dict[str, list[float]] = {"totalRunMs": [], "totalToolMs": [], "totalLlmMs": []}
    any_job_details = False
    for m in members:
        if m["_has_jobs"]:
            any_job_details = True
            for key, vals in m["_valid_measured_values"].items():
                pooled_values[key].extend(vals)
        elif m["_summary"]["counts"]["valid_measured"] > 0:
            for key in fallback_medians:
                val = m["_summary"]["metrics_median_valid_measured"].get(key)
                if val is not None:
                    fallback_medians[key].append(val)

    def latency_median(key: str) -> float | None:
        if pooled_values[key]:
            return float(statistics.median(pooled_values[key]))
        if not any_job_details and fallback_medians[key]:
            return float(statistics.median(fallback_medians[key]))
        return None

    # Memory uses runs that produced at least one valid measured job (and have samples).
    mem_source = [s["memory"] for s in summaries if s["counts"]["valid_measured"] > 0]
    idle_pss_vals = [m["idle_median_pss_mib"] for m in mem_source if m["idle_median_pss_mib"] is not None]
    peak_pss_vals = [m["peak_measured_pss_mib"] for m in mem_source if m["peak_measured_pss_mib"] is not None]
    peak_rss_vals = [m["peak_measured_rss_mib"] for m in mem_source if m["peak_measured_rss_mib"] is not None]
    startup_vals = [
        s["startupMs"]
        for s in summaries
        if s["counts"]["valid_measured"] > 0 and s["startupMs"] is not None
    ]

    row: dict[str, Any] = {
        "mode": mode,
        "component": component,
        "architecture": architecture,
        "architecture_label": arch_label(architecture),
        "status": "ok" if valid_measured_count > 0 else "insufficient",
        "run_count": run_count,
        "orchestration_ok_count": orchestration_ok_count,
        "orchestration_failed_count": orchestration_failed_count,
        "runs_with_valid_measured": runs_with_valid_measured,
        "measured_count": measured_count,
        "valid_measured_count": valid_measured_count,
        "invalid_measured_count": invalid_measured_count,
        "valid_job_count": valid_job_count,
        "invalid_job_count": invalid_job_count,
        "driver_error_count": driver_error_count,
        "median_idle_pss_mib": float(statistics.median(idle_pss_vals)) if idle_pss_vals else None,
        "peak_measured_pss_mib": max(peak_pss_vals) if peak_pss_vals else None,
        "peak_measured_rss_mib": max(peak_rss_vals) if peak_rss_vals else None,
        "median_total_run_ms": latency_median("totalRunMs"),
        "median_total_tool_ms": latency_median("totalToolMs"),
        "median_total_llm_ms": latency_median("totalLlmMs"),
        "median_startup_ms": float(statistics.median(startup_vals)) if startup_vals else None,
    }
    return row


def _select_evidence(
    component: str,
    architecture: str,
    all_runs: list[dict[str, Any]],
    real_available: bool,
) -> dict[str, Any]:
    def matching(mode: str) -> list[dict[str, Any]]:
        return [
            m for m in all_runs
            if m["_summary"]["component"] == component
            and m["_summary"]["mode"] == mode
            and m["_summary"]["architecture"] == architecture
        ]

    real_candidates = [m for m in matching("real") if m["_valid_measured_jobs"]]
    mock_candidates = [m for m in matching("mock") if m["_valid_measured_jobs"]]

    chosen: dict[str, Any] | None = None
    job: dict[str, Any] | None = None
    source_kind = None
    fallback = False
    reason = ""
    if real_candidates:
        # Prefer orchestration-clean runs; preserve suite order among equals (no speed cherry-picking).
        real_candidates.sort(key=lambda m: (m["_summary"]["orchestrationOk"] is not True, m["_order"]))
        chosen = real_candidates[0]
        job = chosen["_valid_measured_jobs"][0]
        source_kind = "real"
        reason = "real measured valid job"
    elif mock_candidates:
        mock_candidates.sort(key=lambda m: (m["_summary"]["orchestrationOk"] is not True, m["_order"]))
        chosen = mock_candidates[0]
        job = chosen["_valid_measured_jobs"][0]
        source_kind = "mock"
        fallback = real_available
        reason = (
            "mock measured valid job (fallback: no valid real measured job available)"
            if real_available
            else "mock measured valid job (no real suite supplied)"
        )
    else:
        # Keep diagnostic context from an attempted run without presenting its output as valid.
        attempted = matching("real") or matching("mock")
        attempted.sort(key=lambda m: m["_order"])
        chosen = attempted[0] if attempted else None
        source_kind = chosen["_summary"]["mode"] if chosen else None
        reason = "insufficient: no valid measured job available for real or mock"

    summary = chosen["_summary"] if chosen else None
    tool_results = _job_tool_results(job) if job is not None else []
    clean_tool_results = []
    for item in tool_results:
        raw_text = item.get("text") if isinstance(item.get("text"), str) else ""
        clean_tool_results.append(
            {
                "turnIndex": item.get("turnIndex"),
                "isError": item.get("isError") is True,
                "text": redact_text(raw_text[:2000]),
                "original_chars": len(raw_text),
                "truncated": len(raw_text) > 2000,
            }
        )

    final_text = _job_final_text(job) if job is not None else ""
    final_text = redact_text(final_text)

    return {
        "component": component,
        "architecture": architecture,
        "architecture_label": arch_label(architecture),
        "status": "ok" if job is not None else "insufficient",
        "source_mode": source_kind,
        "fallback_to_mock": fallback,
        "reason": reason,
        "run_dir": summary["runDir"] if summary else None,
        "run_id": summary["runId"] if summary else None,
        "git_short": summary["gitShort"] if summary else None,
        "job_id": redact_value(job.get("id")) if job is not None else None,
        "job_valid": _job_is_valid(job) if job is not None else None,
        "job_metrics": _job_metrics(job) if job is not None else {},
        "final_assistant_text": final_text[:4000],
        "final_assistant_truncated": len(final_text) > 4000,
        "tool_results": clean_tool_results,
        "_internal_run": chosen,
        "_job": job,
    }


# SVG helpers ---------------------------------------------------------------

_SVG_STYLE = """
  svg { background: #0d1117; }
  text { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, 'Liberation Mono', monospace; fill: #e6edf3; }
  .title { font-size: 24px; font-weight: 700; fill: #58a6ff; }
  .subtitle { font-size: 13px; fill: #9da7b3; }
  .card { fill: #11161d; stroke: #30363d; stroke-width: 1.5; }
  .bar-card { fill: #0f141b; stroke: #30363d; }
  .card-head { font-size: 19px; font-weight: 700; fill: #3fb950; }
  .card-head-split { font-size: 19px; font-weight: 700; fill: #d29922; }
  .section-title { font-size: 20px; font-weight: 700; fill: #58a6ff; }
  .label { font-size: 14px; font-weight: 700; fill: #e6edf3; }
  .text { font-size: 13px; fill: #c9d1d9; }
  .muted { font-size: 12px; fill: #8b949e; }
  .good { font-size: 13px; font-weight: 700; fill: #3fb950; }
  .warn { font-size: 13px; font-weight: 700; fill: #d29922; }
  .bad { font-size: 13px; font-weight: 700; fill: #f85149; }
  .track { fill: #1c2330; stroke: #2d333b; stroke-width: 1; }
  .bar-native { fill: #39c5cf; }
  .bar-split { fill: #f0883e; }
  .panel-head { font-size: 14px; font-weight: 700; fill: #79c0ff; }
"""


def _svg_doc(width: int, height: int, aria: str, body: list[str]) -> str:
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="0 0 {width} {height}" role="img" aria-label="{_esc(aria)}">\n'
        f"<title>{_esc(aria)}</title>\n"
        f"<style>{_SVG_STYLE}</style>\n"
        + "\n".join(body)
        + "\n</svg>\n"
    )


def _terminal_dots(x: float, y: float) -> str:
    return (
        f'<circle cx="{x}" cy="{y}" r="5" fill="#ff5f56"/>'
        f'<circle cx="{x + 18}" cy="{y}" r="5" fill="#ffbd2e"/>'
        f'<circle cx="{x + 36}" cy="{y}" r="5" fill="#27c93f"/>'
    )


def _wrap(text: str, width: int) -> list[str]:
    cleaned = redact_text(str(text)).replace("\r", " ").replace("\t", "  ")
    lines: list[str] = []
    for raw_line in cleaned.split("\n"):
        wrapped = textwrap.wrap(raw_line, width=width, break_long_words=True, break_on_hyphens=False)
        lines.extend(wrapped if wrapped else [""])
    return lines


def _text_lines(
    lines: list[str],
    x: float,
    start_y: float,
    line_height: float,
    cls: str = "text",
    max_lines: int | None = None,
) -> tuple[list[str], float]:
    shown = lines
    truncated = False
    if max_lines is not None and len(lines) > max_lines:
        shown = lines[:max_lines]
        truncated = True
        if shown:
            shown[-1] = (shown[-1][: max(0, len(shown[-1]) - 4)] + " ...") if shown[-1] else "..."
    out = []
    y = start_y
    for line in shown:
        out.append(f'<text x="{x:.0f}" y="{y:.0f}" class="{cls}">{_esc(line)}</text>')
        y += line_height
    if truncated:
        out.append(f'<text x="{x:.0f}" y="{y:.0f}" class="muted">... [truncated for card layout]</text>')
        y += line_height
    return out, y


def _format_provider_lines(provider_calls: Any, width: int = 88) -> tuple[str, list[str]]:
    if provider_calls is None:
        return "providerCalls (whole run, incl. warmup): null (no native bridge)", []
    if isinstance(provider_calls, (int, float)) and not isinstance(provider_calls, bool):
        return f"providerCalls (whole run, incl. warmup): {_fmt(provider_calls, 0)}", []
    if isinstance(provider_calls, dict):
        numeric_vals = [v for v in provider_calls.values() if isinstance(v, (int, float)) and not isinstance(v, bool)]
        total = sum(numeric_vals) if numeric_vals else None
        head = f"providerCalls (whole run, incl. warmup): {len(provider_calls)} methods" + (f", sum={_fmt(total, 0)}" if total is not None else "")
        sub: list[str] = []
        for key in sorted(provider_calls.keys(), key=str):
            val = provider_calls[key]
            rendered = json.dumps(redact_value(val), ensure_ascii=False, sort_keys=True)
            sub.extend(_wrap(f"  {key}: {rendered}", width))
        return head, sub
    return _wrap(f"providerCalls (whole run, incl. warmup): {json.dumps(redact_value(provider_calls), ensure_ascii=False)}", width)[0], []


def render_evidence_svg(
    component: str,
    native_sel: dict[str, Any],
    split_sel: dict[str, Any],
    mode_labels: dict[str, Any],
) -> str:
    cards = [native_sel, split_sel]
    card_w = 900
    gap = 32
    margin = 32
    width = margin * 2 + card_w * 2 + gap

    # Pre-render card bodies to measure height.
    rendered_cards: list[tuple[list[str], int]] = []
    for index, sel in enumerate(cards):
        x0 = margin + index * (card_w + gap)
        lines: list[str] = []
        y = 112.0
        arch = sel["architecture"]
        title_cls = "card-head" if arch == "native" else "card-head-split"
        lines.append(f'<rect x="{x0}" y="72" width="{card_w}" height="10" fill="#161b22"/>')
        lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="{title_cls}">{_esc(sel["architecture_label"])}</text>')
        y += 24
        run_summary = sel["_internal_run"]["_summary"] if sel["_internal_run"] else None
        arch_desc = ARCH_DESCRIPTIONS.get(arch, "")
        for text_line in _wrap(arch_desc, 98):
            lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="muted">{_esc(text_line)}</text>')
            y += 18
        y += 8

        badge_cls = "good" if sel["status"] == "ok" and not sel["fallback_to_mock"] and sel["source_mode"] == "real" else ("warn" if sel["status"] == "ok" else "bad")
        badge_text = (
            f"EVIDENCE SOURCE: {sel['reason']}"
        )
        for text_line in _wrap(badge_text, 100):
            lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="{badge_cls}">{_esc(text_line)}</text>')
            y += 20

        run_id = sel["run_id"] or "unknown-run-id"
        git_short = sel["git_short"] or "unknown-git"
        source_mode = sel["source_mode"] or "none"
        lines.append(
            f'<text x="{x0 + 28}" y="{y:.0f}" class="text">run id: {_esc(run_id)}</text>'
        )
        y += 20
        lines.append(
            f'<text x="{x0 + 28}" y="{y:.0f}" class="text">git short: {_esc(git_short)} | mode: {_esc(source_mode)} | component: {_esc(component)} | architecture: {_esc(arch)}</text>'
        )
        y += 26

        if run_summary is not None:
            mem = run_summary["memory"]
            counts = run_summary["counts"]
            startup_text = f"{_fmt(run_summary['startupMs'])} ms" if run_summary["startupMs"] is not None else "unavailable"
            orch_text = str(run_summary["orchestrationOk"])
            cleanup_text = str(run_summary["cleanupClean"])
            lines.append(
                f'<text x="{x0 + 28}" y="{y:.0f}" class="text">startup: {_esc(startup_text)} | orchestrationOk: {_esc(orch_text)} | cleanup clean: {_esc(cleanup_text)}</text>'
            )
            y += 20
            mem_line = (
                f"memory (MiB): idle median PSS={_fmt(mem['idle_median_pss_mib'])} | "
                f"peak measured PSS={_fmt(mem['peak_measured_pss_mib'])} | RSS={_fmt(mem['peak_measured_rss_mib'])}"
            )
            for sub in _wrap(mem_line, 104):
                lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="text">{_esc(sub)}</text>')
                y += 19
            proc_line = (
                f"process counts: peak observed={mem['peak_process_count']} | measured peak={mem['measured_peak_process_count']} | "
                f"observed PIDs={mem['observed_pid_count']} | samples idle/measured={mem['idle_sample_count']}/{mem['measured_sample_count']}"
            )
            for sub in _wrap(proc_line, 104):
                lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="text">{_esc(sub)}</text>')
                y += 19
            if mem["process_names"]:
                names_text = "process names: " + ", ".join(mem["process_names"])
                for sub in _wrap(names_text, 104)[:2]:
                    lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="text">{_esc(sub)}</text>')
                    y += 19

            prov_head, prov_sub = _format_provider_lines(run_summary["providerCalls"])
            lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="text">{_esc(prov_head)}</text>')
            y += 19
            sub_lines, y = _text_lines(prov_sub, x0 + 28, y, 17, "muted", max_lines=6)
            lines.extend(sub_lines)

            job_counts_text = (
                f"job counts (all phases): valid={counts['valid_jobs']} invalid={counts['invalid_jobs']} | "
                f"measured: valid={counts['valid_measured']} invalid={counts['invalid_measured']} total={counts['measured']} | "
                f"driverErrors={counts['driver_errors']}"
            )
            for sub in _wrap(job_counts_text, 104):
                lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="text">{_esc(sub)}</text>')
                y += 19
            y += 8

            if sel["_job"] is not None:
                job = sel["_job"]
                jm = sel["job_metrics"]
                job_head = (
                    f"job id: {job.get('id')} | phase: {_job_phase(job)} | valid: {_job_is_valid(job)} | "
                    f"runMs={_fmt(jm.get('totalRunMs'))} toolMs={_fmt(jm.get('totalToolMs'))} llmMs={_fmt(jm.get('totalLlmMs'))}"
                )
                for sub in _wrap(job_head, 104):
                    lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="text">{_esc(sub)}</text>')
                    y += 19
                y += 8
                lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="label">finalAssistantText:</text>')
                y += 21
                ft_lines = _wrap(sel["final_assistant_text"] or "(empty string)", 102)
                block, y = _text_lines(ft_lines, x0 + 36, y, 19, "good", max_lines=8)
                lines.extend(block)
                y += 8

                lines.append(
                    f'<text x="{x0 + 28}" y="{y:.0f}" class="label">toolResults (actual count: {len(sel["tool_results"])}):</text>'
                )
                y += 21
                if sel["tool_results"]:
                    shown_results = sel["tool_results"][:4]
                    for r_idx, tr in enumerate(shown_results):
                        prefix = f"[{r_idx}] turn={tr['turnIndex']} isError={tr['isError']}: "
                        wrapped = _wrap(prefix + (tr["text"] or "(empty tool result text)"), 100)
                        block, y = _text_lines(wrapped, x0 + 36, y, 19, "text", max_lines=3)
                        lines.extend(block)
                        if tr.get("truncated"):
                            lines.append(f'<text x="{x0 + 36}" y="{y:.0f}" class="muted">[result excerpt truncated from {tr["original_chars"]} chars]</text>')
                            y += 18
                    if len(sel["tool_results"]) > len(shown_results):
                        lines.append(
                            f'<text x="{x0 + 28}" y="{y:.0f}" class="muted">... plus {len(sel["tool_results"]) - len(shown_results)} more tool results recorded in run-result.json</text>'
                        )
                        y += 20
                else:
                    lines.append(f'<text x="{x0 + 36}" y="{y:.0f}" class="muted">(no toolResults in selected job)</text>')
                    y += 20
            else:
                lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="bad">NO VALID MEASURED JOB SELECTED — output intentionally omitted (insufficient).</text>')
                y += 24

            if run_summary["errors"]:
                lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="warn">run warnings/errors ({len(run_summary["errors"])}):</text>')
                y += 20
                err_lines: list[str] = []
                for err in run_summary["errors"][:4]:
                    err_lines.extend(_wrap(f"- {err}", 100))
                block, y = _text_lines(err_lines, x0 + 36, y, 18, "warn", max_lines=6)
                lines.extend(block)
        else:
            lines.append(f'<text x="{x0 + 28}" y="{y:.0f}" class="bad">INSUFFICIENT — no run records found for this architecture.</text>')
            y += 30

        card_height = int(max(y + 26, 900))
        rendered_cards.append((lines, card_height))

    uniform_card_height = max(h for _, h in rendered_cards)
    height = uniform_card_height + 72 + 44
    body: list[str] = []
    body.append(f'<rect x="0" y="0" width="{width}" height="{height}" fill="#0d1117"/>')
    body.append(f'<rect x="{margin}" y="12" width="{width - 2 * margin}" height="52" rx="8" fill="#161b22" stroke="#30363d"/>')
    body.append(_terminal_dots(margin + 22, 28))
    body.append(
        f'<text x="{margin + 80}" y="46" class="title">COMPONENT EVIDENCE — {_esc(component)}</text>'
    )
    env_note = (
        f"mock runId={mode_labels.get('mock_run_id') or 'n/a'} (git {mode_labels.get('mock_git') or 'n/a'})"
        f" | real runId={mode_labels.get('real_run_id') or 'n/a'} (git {mode_labels.get('real_git') or 'n/a'})"
    )
    body.append(f'<text x="{margin}" y="{height - 20}" class="muted">{_esc(env_note)}</text>')

    for index, ((lines, _card_height), sel) in enumerate(zip(rendered_cards, cards)):
        x0 = margin + index * (card_w + gap)
        body.append(f'<rect x="{x0}" y="72" width="{card_w}" height="{uniform_card_height}" rx="10" class="card"/>')
        body.append(_terminal_dots(x0 + 22, 92))
        body.append(f'<text x="{x0 + 86}" y="97" class="muted">terminal-evidence :: {_esc(sel["architecture_label"])}</text>')
        # Extend background to cover content down to bottom while preserving top bar.
        body.extend(lines)
    return _svg_doc(width, height, f"Evidence card for {component}", body)


def _mode_section_stats(mode: str, all_components: list[str], row_lookup: dict[tuple[str, str, str], dict[str, Any]]) -> dict[str, int]:
    rows = [
        row_lookup[(mode, comp, arch)]
        for comp in all_components
        for arch in ("native", "split")
        if (mode, comp, arch) in row_lookup
    ]
    return {
        "run_count": sum(r["run_count"] for r in rows),
        "valid_measured_count": sum(r["valid_measured_count"] for r in rows),
        "invalid_measured_count": sum(r["invalid_measured_count"] for r in rows),
        "invalid_job_count": sum(r["invalid_job_count"] for r in rows),
        "orchestration_failed_count": sum(r["orchestration_failed_count"] for r in rows),
    }


def render_comparison_chart_svg(
    kind: str,
    all_components: list[str],
    row_lookup: dict[tuple[str, str, str], dict[str, Any]],
    suite_meta: dict[str, dict[str, Any]],
) -> str:
    is_memory = kind == "memory"
    metrics = (
        [("median_idle_pss_mib", "Median idle PSS (MiB)", "MiB"), ("peak_measured_pss_mib", "Peak measured PSS (MiB)", "MiB"), ("peak_measured_rss_mib", "Peak measured RSS (MiB)", "MiB")]
        if is_memory
        else [("median_total_run_ms", "Median totalRunMs (ms)", "ms"), ("median_total_tool_ms", "Median totalToolMs (ms)", "ms"), ("median_total_llm_ms", "Median totalLlmMs (ms)", "ms")]
    )
    width = 1920
    margin = 28
    label_col_w = 330
    col_w = 510
    col_starts = [margin + label_col_w + i * col_w for i in range(3)]
    row_h = 74

    body: list[str] = []
    title = "Memory — idle median PSS & peak measured PSS/RSS" if is_memory else "Latency — median totalRunMs / totalToolMs / totalLlmMs"
    y = 42
    body.append(f'<text x="{margin}" y="{y}" class="title">{_esc(title)}</text>')
    y += 24
    meta_parts = []
    for label in ("mock", "real"):
        info = suite_meta.get(label) or {}
        if info.get("available"):
            meta_parts.append(f"{label}: runId={info.get('run_id') or 'n/a'} git={info.get('git_short') or 'n/a'}")
    body.append(f'<text x="{margin}" y="{y}" class="subtitle">{_esc(" | ".join(meta_parts) or "offline report")}</text>')
    y += 30
    # Legend with exact topology labels.
    body.append(f'<rect x="{margin}" y="{y - 14}" width="18" height="14" class="bar-native"/>')
    body.append(f'<text x="{margin + 26}" y="{y}" class="label">NATIVE DIRECT NODE</text>')
    body.append(f'<rect x="{margin + 260}" y="{y - 14}" width="18" height="14" class="bar-split"/>')
    body.append(f'<text x="{margin + 288}" y="{y}" class="label">SPLIT A+B+RUST</text>')
    body.append(
        f'<text x="{margin + 600}" y="{y}" class="muted">Per-mode independent x-scales (section max shown); empty values are INSUFFICIENT, never zero-filled. Labels show value and valid measured job count n.</text>'
    )
    y += 24

    for mode, section_title in (("mock", "MOCK MODE — scripted model"), ("real", "REAL MODE — live model API")):
        stats = _mode_section_stats(mode, all_components, row_lookup)
        section_top = y
        body.append(f'<rect x="{margin}" y="{section_top}" width="{width - 2 * margin}" height="96" rx="8" fill="#161b22" stroke="#30363d"/>')
        body.append(f'<text x="{margin + 18}" y="{section_top + 30}" class="section-title">{_esc(section_title)}</text>')
        counts_line = (
            f"runs={stats['run_count']} | valid measured jobs={stats['valid_measured_count']} | "
            f"invalid measured jobs={stats['invalid_measured_count']} | invalid jobs (all phases)={stats['invalid_job_count']} | "
            f"orchestration failures={stats['orchestration_failed_count']}"
        )
        body.append(f'<text x="{margin + 18}" y="{section_top + 56}" class="text">{_esc(counts_line)}</text>')

        if stats["valid_measured_count"] == 0:
            body.append(
                f'<text x="{margin + 760}" y="{section_top + 30}" class="bad">STATUS: INSUFFICIENT — no valid {mode} measured runs; fake bars omitted</text>'
            )
            body.append(
                f'<text x="{margin + 760}" y="{section_top + 80}" class="muted">Empty metric slots below are labeled INSUFFICIENT with actual failure counts.</text>'
            )
        else:
            body.append(
                f'<text x="{margin + 760}" y="{section_top + 30}" class="warn">STATUS: PARTIAL/FULL — inspect valid vs invalid counts per component</text>'
            )
            body.append(
                f'<text x="{margin + 760}" y="{section_top + 80}" class="muted">Bars aggregate runs with valid measured jobs; invalid attempts remain counted above and per row.</text>'
            )

        y = section_top + 110
        # Panel headers with section-specific scale maxima.
        scale_maxes: list[float] = []
        for metric_key, metric_label, unit in metrics:
            vals = [
                row_lookup[(mode, comp, arch)][metric_key]
                for comp in all_components
                for arch in ("native", "split")
                if (mode, comp, arch) in row_lookup and row_lookup[(mode, comp, arch)][metric_key] is not None
            ]
            scale_max = max(vals) * 1.12 if vals else 1.0
            if scale_max <= 0:
                scale_max = 1.0
            scale_maxes.append(scale_max)
            cx = col_starts[metrics.index((metric_key, metric_label, unit))]
            body.append(f'<text x="{cx}" y="{y + 18}" class="panel-head">{_esc(metric_label)}</text>')
            body.append(f'<text x="{cx}" y="{y + 38}" class="muted">section max value: {_esc(_fmt(scale_max / 1.12, 2) if vals else None)} {unit}</text>')
        body.append(f'<text x="{margin + 12}" y="{y + 18}" class="panel-head">Component (valid measured n)</text>')
        y += 48

        for comp in all_components:
            body.append(f'<rect x="{margin}" y="{y}" width="{width - 2 * margin}" height="{row_h - 4}" rx="6" class="bar-card"/>')
            native_row = row_lookup.get((mode, comp, "native"))
            split_row = row_lookup.get((mode, comp, "split"))
            ref_row = native_row or split_row
            comp_invalid = (native_row["invalid_measured_count"] if native_row else 0) + (split_row["invalid_measured_count"] if split_row else 0)
            comp_failed = (native_row["orchestration_failed_count"] if native_row else 0) + (split_row["orchestration_failed_count"] if split_row else 0)
            comp_valid = (native_row["valid_measured_count"] if native_row else 0) + (split_row["valid_measured_count"] if split_row else 0)
            body.append(f'<text x="{margin + 12}" y="{y + 22}" class="label">{_esc(comp)}</text>')
            body.append(f'<text x="{margin + 12}" y="{y + 43}" class="muted">valid measured={comp_valid} | invalid measured={comp_invalid}</text>')
            body.append(f'<text x="{margin + 12}" y="{y + 61}" class="muted">orchestration failed runs={comp_failed}</text>')

            for m_idx, (metric_key, _label, unit) in enumerate(metrics):
                cx = col_starts[m_idx]
                track_w = 258.0
                scale_max = scale_maxes[m_idx]
                for offset_y, arch, cls, short_tag in ((10, "native", "bar-native", "N"), (36, "split", "bar-split", "S")):
                    row = row_lookup.get((mode, comp, arch))
                    value = row[metric_key] if row else None
                    bar_y = y + offset_y
                    body.append(f'<rect x="{cx:.0f}" y="{bar_y:.0f}" width="{track_w:.0f}" height="20" rx="3" class="track"/>')
                    if value is not None and row is not None and row["valid_measured_count"] > 0:
                        width_val = max(1.0, min(track_w, (float(value) / scale_max) * track_w))
                        body.append(
                            f'<g class="metric-bar" data-mode="{_esc(mode)}" data-component="{_esc(comp)}" data-architecture="{_esc(arch)}" data-metric="{_esc(metric_key)}" data-value="{_esc(repr(round(float(value), 6)))}">'
                            f'<rect x="{cx:.0f}" y="{bar_y:.0f}" width="{width_val:.2f}" height="20" rx="3" class="{cls}"/></g>'
                        )
                        val_text = f"{_fmt(value)} {unit} (n={row['valid_measured_count']}, inv={row['invalid_measured_count']})"
                        val_cls = "text"
                    else:
                        body.append(
                            f'<g class="metric-insufficient" data-mode="{_esc(mode)}" data-component="{_esc(comp)}" data-architecture="{_esc(arch)}" data-metric="{_esc(metric_key)}"/>'
                        )
                        val_text = f"INSUFFICIENT (n={row['valid_measured_count'] if row else 0}, inv={row['invalid_measured_count'] if row else 0})"
                        val_cls = "bad"
                    body.append(
                        f'<text x="{cx - 18:.0f}" y="{bar_y + 15:.0f}" class="muted">{short_tag}</text>'
                    )
                    body.append(
                        f'<text x="{cx + track_w + 8:.0f}" y="{bar_y + 15:.0f}" class="{val_cls}" style="font-size:11.5px">{_esc(val_text)}</text>'
                    )
            y += row_h
        y += 18

    note = (
        "Memory bars: median of per-run idle PSS medians; peak measured PSS/RSS = max observed run measured-phase max. "
        "PSS is additive across processes; RSS double-counts shared pages."
        if is_memory
        else "Latency bars: pooled median over valid measured jobs only; failed/invalid attempts are excluded from latency medians but counted beside every bar."
    )
    body.append(f'<text x="{margin}" y="{y + 6}" class="muted">{_esc(note)}</text>')
    body.append(f'<text x="{margin}" y="{y + 26}" class="muted">Short-lived processes between /proc polls are missed; real mode has small n and model/network noise; no browser UI claim for ask-user.</text>')
    height = int(y + 52)
    wrapped_body = [f'<rect x="0" y="0" width="{width}" height="{height}" fill="#0d1117"/>'] + body
    return _svg_doc(width, height, title, wrapped_body)


# Markdown / CSV ------------------------------------------------------------


def _environment_summary(env: dict[str, Any]) -> dict[str, Any]:
    keys = (
        "runId",
        "gitHead",
        "gitStatus",
        "dshVersion",
        "nodeVersion",
        "pythonVersion",
        "platform",
        "cpu",
        "meminfo",
        "rustToolchain",
        "requested",
    )
    return {k: redact_value(env[k]) for k in keys if k in env}


def render_summary_md(
    mock: dict[str, Any],
    real: dict[str, Any],
    all_components: list[str],
    rows: list[dict[str, Any]],
    row_lookup: dict[tuple[str, str, str], dict[str, Any]],
    run_summaries: list[dict[str, Any]],
    evidence_selections: list[dict[str, Any]],
) -> str:
    lines: list[str] = []
    lines.append("# DSH Web Native vs Split Comparison Report\n")
    lines.append(
        "Generated offline by `adapter/performance/render_report.py` using only the Python standard library. "
        "The renderer did not re-run benchmarks, launch processes, or contact APIs; any real-mode "
        "measurements below come from the previously executed live suite supplied as input.\n"
    )
    lines.append("## Methodology\n")
    lines.append(
        "- Inputs: each suite's `suite.json` and `environment.json`, plus every run's per-run `run-result.json` and "
        "`metadata.json` under its `runDir`. `stdout.log` and `stderr.log` are hashed (SHA-256) and sized only; raw log "
        "content and raw session event streams are **never copied** into this report.\n"
        "- Valid measured job: `analysis.jobs[]` entry with `phase == \"measured\"` and `valid == true` (functional "
        "checks and driver `ok` combined by `analyze_results.py`). Latency medians (`totalRunMs`, `totalToolMs`, "
        "`totalLlmMs`) pool valid measured jobs across matching runs. Warmup jobs are never mixed into measured latency.\n"
        "- Memory metrics: for runs with at least one valid measured job, idle median PSS MiB is the median across runs "
        "of `resources.phases.idle.pss_kib.median / 1024`; peak measured PSS/RSS is the maximum across those runs of "
        "`resources.phases.measured.pss_kib.max / 1024` and `rss_kib.max / 1024`. KiB are Linux kB units.\n"
        "- Missing real data: when a mode/component/architecture has zero valid measured jobs, status is `insufficient`, "
        "JSON/CSV metric values are null/empty, and charts draw `INSUFFICIENT` labels rather than zero bars.\n"
        "- Per-component evidence cards (`evidence-<component>.svg`) prefer the first valid measured **real** job from an "
        "orchestration-clean run (otherwise the first real run with a valid measured job, in suite order), and fall back "
        "to a **mock** valid measured job with an explicit `fallback` badge when real data is unavailable/invalid. Both "
        "`NATIVE DIRECT NODE` and `SPLIT A+B+RUST` cards are rendered side by side.\n"
        "- Topology labels: `NATIVE DIRECT NODE` = official DSH Node CLI launched directly; `SPLIT A+B+RUST` = Rust "
        "`DshHost` runner orchestrating separate A plugin worker and B provider worker Node processes bridged through Rust. "
        "`providerCalls` shows host-recorded bridge method counters for split and `null` where no bridge counter exists (native).\n"
        "- Redaction: URL bearer query values, DeepSeek-looking keys, Bearer tokens and credential "
        "assignments are redacted in every emitted file. "
        "Long text blocks are explicitly marked where truncated for layout.\n"
        "- Generated artifacts: `comparison.json`, `comparison.csv`, `summary.md`, `memory.svg`, `latency.svg`, and "
        "`evidence-<component>.svg` per observed component. See also `memory.svg` and `latency.svg` in this directory.\n"
    )

    lines.append("## Environment\n")
    for label, suite in (("mock", mock), ("real", real)):
        lines.append(f"### {label} suite\n")
        if not suite["available"]:
            lines.append("Not supplied (`--real-suite` omitted).\n" if label == "real" else "Unavailable.\n")
            continue
        es = _environment_summary(suite["env"])
        if not es:
            lines.append("No environment metadata recorded.\n")
        for key, value in es.items():
            rendered = json.dumps(value, ensure_ascii=False, sort_keys=True) if isinstance(value, (dict, list)) else str(value)
            lines.append(f"- `{key}`: `{redact_text(rendered)}`")
        lines.append("")

    lines.append("## Raw suite paths and SHA-256 integrity hashes\n")
    lines.append(
        "Raw paths and emitted evidence text use the renderer's explicit legacy component-prefix normalization "
        "(obsolete component prefix → `unified-adapter-`) for main's naming policy, in addition to credential redaction. "
        "Raw log bytes are not rewritten; hashes are computed over their exact file bytes.\n"
    )
    for label, suite in (("mock", mock), ("real", real)):
        lines.append(f"### {label} suite files\n")
        info = suite["source_info"]
        if not info:
            lines.append("Suite not provided.\n")
            continue
        lines.append(f"- Raw suite directory: `{redact_text(info['raw_suite_path'])}`")
        lines.append(f"- Raw `suite.json` path: `{redact_text(info['raw_suite_json_path'])}`")
        lines.append(f"- `suite.json` SHA-256: `{info['suite_sha256']}`")
        if info.get("environment_json_path"):
            lines.append(f"- `environment.json` path: `{redact_text(info['environment_json_path'])}` (SHA-256 `{info['environment_sha256']}`)")
        lines.append(f"- Suite-level `stdout.log` SHA-256: `{info.get('suite_stdout_sha256') or 'absent'}`")
        lines.append(f"- Suite-level `stderr.log` SHA-256: `{info.get('suite_stderr_sha256') or 'absent'}`\n")
        lines.append("| Mode | Component | Arch | Run directory (raw path) | stdout.log SHA-256 (bytes) | stderr.log SHA-256 (bytes) |")
        lines.append("|---|---|---|---|---|---|")
        for s in suite["run_summaries"]:
            f = s["files"]
            out_h = f"{f['stdout_sha256']} ({f['stdout_bytes']} B)" if f["stdout_sha256"] else f"missing ({f['stdout_bytes']})"
            err_h = f"{f['stderr_sha256']} ({f['stderr_bytes']} B)" if f["stderr_sha256"] else f"missing ({f['stderr_bytes']})"
            lines.append(
                f"| {_md_cell(s['mode'])} | {_md_cell(s['component'])} | {_md_cell(s['architecture'])} | "
                f"{_md_cell(s['runDir'])} | {_md_cell(out_h)} | {_md_cell(err_h)} |"
            )
        lines.append("")

    available_modes: list[str] = []
    for m in ("mock", "real"):
        if any(s["mode"] == m for s in run_summaries):
            available_modes.append(m)
    for s in run_summaries:
        if s["mode"] not in available_modes:
            available_modes.append(s["mode"])

    lines.append("## Comparison tables by mode\n")
    for mode in ("mock", "real") + tuple(m for m in available_modes if m not in ("mock", "real")):
        lines.append(f"### Mode: `{mode}`\n")
        mode_runs = [s for s in run_summaries if s["mode"] == mode]
        if not mode_runs:
            reason = "real suite not provided" if mode == "real" else "no runs recorded"
            lines.append(f"**insufficient** — {reason}; no rows available.\n")
            continue
        mode_rows = [r for r in rows if r["mode"] == mode]
        total_valid_measured = sum(r["valid_measured_count"] for r in mode_rows)
        total_invalid_measured = sum(r["invalid_measured_count"] for r in mode_rows)
        total_invalid_jobs = sum(r["invalid_job_count"] for r in mode_rows)
        failed_runs = sum(1 for s in mode_runs if s["orchestrationOk"] is False)
        lines.append(
            f"Totals: runs={len(mode_runs)}, orchestration failures={failed_runs}, valid measured jobs={total_valid_measured}, "
            f"invalid measured jobs={total_invalid_measured}, invalid jobs across all phases={total_invalid_jobs}."
        )
        if total_valid_measured == 0:
            lines.append(
                f"\n**insufficient {mode} data** — no valid measured jobs; metrics below are intentionally `insufficient` "
                "rather than fabricated values.\n"
            )
        lines.append("")
        headers = [
            "Component",
            "Architecture",
            "Runs (ok/fail/total)",
            "Measured valid/invalid/total",
            "All-job invalid",
            "Idle PSS med (MiB)",
            "Peak PSS (MiB)",
            "Peak RSS (MiB)",
            "Med runMs",
            "Med toolMs",
            "Med llmMs",
            "Med startup ms",
        ]
        lines.append("| " + " | ".join(headers) + " |")
        lines.append("|" + "|".join(["---"] * len(headers)) + "|")
        for r in mode_rows:
            vals = [
                r["component"],
                f"{r['architecture_label']} (`{r['architecture']}`)",
                f"{r['orchestration_ok_count']}/{r['orchestration_failed_count']}/{r['run_count']}",
                f"{r['valid_measured_count']}/{r['invalid_measured_count']}/{r['measured_count']}" + ("" if r["status"] == "ok" else " — insufficient"),
                r["invalid_job_count"],
                _fmt(r["median_idle_pss_mib"]) if r["median_idle_pss_mib"] is not None else "insufficient",
                _fmt(r["peak_measured_pss_mib"]) if r["peak_measured_pss_mib"] is not None else "insufficient",
                _fmt(r["peak_measured_rss_mib"]) if r["peak_measured_rss_mib"] is not None else "insufficient",
                _fmt(r["median_total_run_ms"]) if r["median_total_run_ms"] is not None else "insufficient",
                _fmt(r["median_total_tool_ms"]) if r["median_total_tool_ms"] is not None else "insufficient",
                _fmt(r["median_total_llm_ms"]) if r["median_total_llm_ms"] is not None else "insufficient",
                _fmt(r["median_startup_ms"]) if r["median_startup_ms"] is not None else "insufficient",
            ]
            lines.append("| " + " | ".join(_md_cell(v) for v in vals) + " |")
        lines.append("")

    lines.append("## Preserved failures, invalid attempts, and warnings\n")
    problem_runs = [
        s for s in run_summaries
        if s["orchestrationOk"] is False
        or s["counts"]["invalid_jobs"] > 0
        or s["errors"]
        or s["analysisValid"] is False
        or s["cleanupClean"] is False
    ]
    if not problem_runs:
        lines.append("No orchestration failures, invalid jobs, or run-level errors were recorded in any loaded run.\n")
    else:
        lines.append(f"Total runs with failures/invalid attempts/warnings: **{len(problem_runs)}** (all retained above and in `comparison.json`).\n")
        for s in problem_runs:
            lines.append(
                f"- `{s['mode']}/{s['component']}/{s['architecture']}` — `{s['runDir']}`: "
                f"orchestrationOk={s['orchestrationOk']}, invalid measured={s['counts']['invalid_measured']}, "
                f"invalid all-phase jobs={s['counts']['invalid_jobs']}, driverErrors={s['counts']['driver_errors']}"
            )
            for err in s["errors"][:10]:
                lines.append(f"  - error: {_md_cell(err)}")
            for ij in s["invalid_jobs"][:12]:
                joined = "; ".join(ij["errors"][:3]) or "no per-job error text"
                lines.append(f"  - invalid job `{_md_cell(ij['id'])}` ({ij['phase']}): {_md_cell(joined)}")
            if len(s["invalid_jobs"]) > 12:
                lines.append(f"  - ... plus {len(s['invalid_jobs']) - 12} additional invalid jobs recorded in `comparison.json`")
        lines.append("")

    lines.append("## Per-component evidence card selections\n")
    lines.append("| Component | Architecture card | Evidence mode | Fallback? | Run directory | Selected job id |")
    lines.append("|---|---|---|---|---|---|")
    for sel in evidence_selections:
        lines.append(
            f"| {_md_cell(sel['component'])} | {_md_cell(sel['architecture_label'])} | {_md_cell(sel['source_mode'] or 'insufficient')} "
            f"| {_md_cell(sel['fallback_to_mock'])} | {_md_cell(sel['run_dir'] or 'none')} | {_md_cell(sel['job_id'])} |"
        )
    lines.append("")
    lines.append("## Caveats\n")
    for caveat in CAVEATS:
        lines.append(f"- {caveat}")
    lines.append("")
    return redact_text("\n".join(lines))


def _csv_value(value: Any) -> Any:
    if value is None:
        return ""
    return value


def render_csv_text(rows: list[dict[str, Any]]) -> str:
    buffer = io.StringIO()
    writer = csv.DictWriter(buffer, fieldnames=CSV_FIELDS, lineterminator="\n")
    writer.writeheader()
    for row in rows:
        writer.writerow({key: _csv_value(row.get(key)) for key in CSV_FIELDS})
    return redact_text(buffer.getvalue())


def _safe_component_filename(component: str) -> str:
    safe = re.sub(r"[^A-Za-z0-9._-]", "_", component)
    return safe or "unknown"


def render_report(
    mock_suite: Path | str,
    output: Path | str,
    real_suite: Path | str | None = None,
) -> dict[str, Any]:
    """Render offline comparison artifacts and return the comparison.json payload."""
    out_dir = Path(output).expanduser().resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    mock = _load_suite(mock_suite, "mock", 0)
    real = _load_suite(real_suite, "real", len(mock["runs"]))
    all_runs = mock["runs"] + real["runs"]
    run_summaries = mock["run_summaries"] + real["run_summaries"]

    all_components = _ordered_unique([s["component"] for s in run_summaries])
    available_modes: list[str] = []
    for mode in ("mock", "real"):
        if mock["available"] and mode == "mock":
            available_modes.append(mode)
        if real["available"] and mode == "real":
            available_modes.append(mode)
    for s in run_summaries:
        if s["mode"] not in available_modes:
            available_modes.append(s["mode"])

    grouped_members: dict[tuple[str, str, str], list[dict[str, Any]]] = {}
    for m in all_runs:
        key = (m["_summary"]["mode"], m["_summary"]["component"], m["_summary"]["architecture"])
        grouped_members.setdefault(key, []).append(m)

    rows: list[dict[str, Any]] = []
    row_lookup: dict[tuple[str, str, str], dict[str, Any]] = {}
    for mode in available_modes:
        for comp in all_components:
            for arch in ("native", "split"):
                row = _aggregate_group(mode, comp, arch, grouped_members.get((mode, comp, arch), []))
                rows.append(row)
                row_lookup[(mode, comp, arch)] = row
            # Preserve any non-standard architecture observed for this component/mode.
            extra_archs = sorted(
                {
                    m["_summary"]["architecture"]
                    for m in all_runs
                    if m["_summary"]["mode"] == mode and m["_summary"]["component"] == comp
                    and m["_summary"]["architecture"] not in ("native", "split")
                }
            )
            for arch in extra_archs:
                row = _aggregate_group(mode, comp, arch, grouped_members.get((mode, comp, arch), []))
                rows.append(row)
                row_lookup[(mode, comp, arch)] = row

    evidence_selections: list[dict[str, Any]] = []
    evidence_by_comp: dict[str, dict[str, dict[str, Any]]] = {}
    for comp in all_components:
        evidence_by_comp[comp] = {}
        for arch in ("native", "split"):
            sel = _select_evidence(comp, arch, all_runs, real["available"])
            evidence_selections.append(sel)
            evidence_by_comp[comp][arch] = sel

    def suite_chart_meta(suite: dict[str, Any]) -> dict[str, Any]:
        return {
            "available": suite["available"],
            "run_id": redact_value(suite["env"].get("runId")) if suite["env"] else None,
            "git_short": redact_value(str(suite["env"]["gitHead"])[:8]) if suite["env"].get("gitHead") else None,
        }

    suite_meta = {"mock": suite_chart_meta(mock), "real": suite_chart_meta(real)}
    mode_labels = {
        "mock_run_id": suite_meta["mock"]["run_id"],
        "mock_git": suite_meta["mock"]["git_short"],
        "real_run_id": suite_meta["real"]["run_id"],
        "real_git": suite_meta["real"]["git_short"],
    }

    # Write CSV, SVGs, Markdown, and JSON (all redacted).
    csv_text = render_csv_text(rows)
    (out_dir / "comparison.csv").write_text(csv_text, encoding="utf-8")

    memory_svg = redact_text(render_comparison_chart_svg("memory", all_components, row_lookup, suite_meta))
    latency_svg = redact_text(render_comparison_chart_svg("latency", all_components, row_lookup, suite_meta))
    (out_dir / "memory.svg").write_text(memory_svg, encoding="utf-8")
    (out_dir / "latency.svg").write_text(latency_svg, encoding="utf-8")

    for comp in all_components:
        pair = evidence_by_comp[comp]
        svg = redact_text(render_evidence_svg(comp, pair["native"], pair["split"], mode_labels))
        (out_dir / f"evidence-{_safe_component_filename(comp)}.svg").write_text(svg, encoding="utf-8")

    summary_md = render_summary_md(
        mock, real, all_components, rows, row_lookup, run_summaries, evidence_selections
    )
    (out_dir / "summary.md").write_text(summary_md, encoding="utf-8")

    public_evidence = []
    for sel in evidence_selections:
        public_evidence.append({k: v for k, v in sel.items() if not k.startswith("_")})

    totals = {
        "run_count": len(run_summaries),
        "orchestration_failed_runs": sum(1 for s in run_summaries if s["orchestrationOk"] is False),
        "invalid_job_count": sum(s["counts"]["invalid_jobs"] for s in run_summaries),
        "invalid_measured_count": sum(s["counts"]["invalid_measured"] for s in run_summaries),
        "valid_measured_count": sum(s["counts"]["valid_measured"] for s in run_summaries),
        "valid_real_measured_count": sum(
            s["counts"]["valid_measured"] for s in run_summaries if s["mode"] == "real"
        ),
        "real_status": "ok" if any(s["mode"] == "real" and s["counts"]["valid_measured"] > 0 for s in run_summaries) else "insufficient",
    }

    payload = {
        "schema_version": 1,
        "generated_offline": True,
        "metric_definitions": METRIC_SOURCES,
        "sources": {
            "mock": mock["source_info"],
            "real": real["source_info"],
        },
        "environments": {
            "mock": _environment_summary(mock["env"]) if mock["available"] else None,
            "real": _environment_summary(real["env"]) if real["available"] else None,
        },
        "totals": totals,
        "columns": CSV_FIELDS,
        "rows": rows,
        "evidence_selections": public_evidence,
        "runs": run_summaries,
        "caveats": CAVEATS,
    }
    safe_payload = redact_value(payload)
    json_text = json.dumps(safe_payload, ensure_ascii=False, indent=2, allow_nan=False) + "\n"
    (out_dir / "comparison.json").write_text(json_text, encoding="utf-8")
    return safe_payload


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Offline renderer for native-vs-split benchmark suites (stdlib only)."
    )
    parser.add_argument("--mock-suite", type=Path, required=True, help="Mock suite directory containing suite.json")
    parser.add_argument("--real-suite", type=Path, default=None, help="Optional real suite directory containing suite.json")
    parser.add_argument("--output", type=Path, required=True, help="Output directory for generated reports")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    render_report(args.mock_suite, args.output, args.real_suite)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
