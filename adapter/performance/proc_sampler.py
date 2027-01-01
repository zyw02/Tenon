"""Linux process-tree resource sampler using only the Python standard library.

``ProcessTreeSampler`` samples a root PID and all of its descendants from
``/proc`` every ``interval`` seconds on a background thread. Each sample is kept
in ``sampler.samples`` and optionally appended as one JSON object per line to a
JSONL file or writable text stream. ``set_phase`` labels subsequent samples with
a phase name (for example ``startup``, ``idle``, ``measured`` or ``post``).

Memory accounting caveat (RSS shared pages):
    ``total_rss_kib`` sums per-process resident set sizes, so pages shared
    between processes in the tree (shared libraries, tmpfs mappings, pages
    inherited across fork, etc.) are counted once per mapping process and can
    substantially overstate the unique memory used by the tree. ``total_pss_kib``
    sums proportional set sizes from ``smaps_rollup`` and is generally a better
    estimate of the tree's proportional memory footprint. Both sums only cover
    non-zombie processes observed at sample instants; short-lived processes that
    start and exit between samples are not observed. Per-process ``pss_kib`` is
    ``None`` when ``smaps_rollup`` cannot be read (for example due to permissions),
    in which case ``rss_kib`` falls back to the resident pages in ``stat`` and the
    process is counted in ``pss_missing_count``.

Safety notes:
    - Uses only ``/proc/<pid>/stat`` and ``/proc/<pid>/smaps_rollup``; never runs
      shell commands, never uses ``psutil``, and never reads ``environ`` or
      ``cmdline`` (no credentials, environment variables or arguments captured).
    - Z (zombie) and X (dead) processes are excluded from samples. Parent/child
      links are still built from all parsed stat records so live descendants of
      a transient zombie are not orphaned during traversal.
    - Tree discovery is O(P) in total ``/proc`` processes for one stat pass plus
      O(P) breadth-first traversal from the root.
    - PID reuse is guarded by comparing the ``starttime`` field (field 22 of
      ``stat``): the root PID's ``starttime`` is pinned on first observation, and
      every candidate process re-reads ``stat`` after reading ``smaps_rollup`` so
      a process that exited (or was replaced by a reused PID) mid-sample is
      skipped rather than reported with mismatched memory.
"""

from __future__ import annotations

import json
import os
import statistics
import threading
import time
from collections import Counter, deque
from collections.abc import Iterable, Mapping
from pathlib import Path
from typing import Any, TextIO

__all__ = [
    "DEFAULT_PHASES",
    "ProcessTreeSampler",
    "collect_process_tree",
    "parse_smaps_rollup",
    "parse_stat",
    "summarize_samples",
]

DEFAULT_PHASES = ("startup", "idle", "measured", "post")
DEFAULT_INTERVAL = 0.25
_SKIP_STATES = frozenset({"Z", "X"})


def _page_size_kib() -> int:
    try:
        return max(1, int(os.sysconf("SC_PAGESIZE")) // 1024)
    except (ValueError, OSError, AttributeError):
        return 4


def _clock_ticks_per_second() -> int:
    try:
        return max(1, int(os.sysconf("SC_CLK_TCK")))
    except (ValueError, OSError, AttributeError):
        return 100


def parse_stat(text: str) -> dict[str, Any]:
    """Parse a ``/proc/<pid>/stat`` line into the fields needed by the sampler.

    ``comm`` (field 2) may itself contain spaces and parentheses, so splitting
    happens at the first ``(`` and the last ``)``. Raises ``ValueError`` on
    malformed or truncated lines (which also occur when a process is exiting).
    """
    lparen = text.find("(")
    rparen = text.rfind(")")
    if lparen <= 0 or rparen <= lparen or rparen + 2 >= len(text):
        raise ValueError("malformed stat record: missing comm delimiters")

    try:
        pid = int(text[:lparen].strip())
    except ValueError as exc:
        raise ValueError("malformed stat record: non-integer pid") from exc
    if pid <= 0:
        raise ValueError("malformed stat record: non-positive pid")

    comm = text[lparen + 1 : rparen]
    fields = text[rparen + 2 :].split()
    # fields[0] is stat field 3 (state), so field N lives at fields[N - 3].
    if len(fields) < 22:
        raise ValueError(f"malformed stat record: only {len(fields) + 2} fields")

    try:
        return {
            "pid": pid,
            "comm": comm,
            "state": fields[0],
            "ppid": int(fields[1]),
            "utime": int(fields[11]),
            "stime": int(fields[12]),
            "starttime": int(fields[19]),
            "rss_pages": int(fields[21]),
        }
    except ValueError as exc:
        raise ValueError("malformed stat record: non-integer numeric field") from exc


def parse_smaps_rollup(text: str) -> tuple[int | None, int | None]:
    """Return ``(rss_kib, pss_kib)`` from ``/proc/<pid>/smaps_rollup`` content.

    Linux reports smaps values in ``kB`` (which are KiB units). A missing row
    yields ``None`` for that metric.
    """
    rss_kib: int | None = None
    pss_kib: int | None = None
    for line in text.splitlines():
        if line.startswith("Rss:"):
            parts = line.split()
            if len(parts) >= 2:
                rss_kib = int(parts[1])
        elif line.startswith("Pss:"):
            parts = line.split()
            if len(parts) >= 2:
                pss_kib = int(parts[1])
    return rss_kib, pss_kib


def _read_text(path: Path) -> str:
    with open(path, "r", encoding="utf-8", errors="replace") as handle:
        return handle.read()


def _read_stat_path(path: Path) -> dict[str, Any] | None:
    try:
        return parse_stat(_read_text(path))
    except (OSError, ValueError):
        # FileNotFoundError, ProcessLookupError, PermissionError and races where
        # the process exits partway through reading all land here.
        return None


def _read_smaps(smaps_path: Path) -> tuple[int | None, int | None] | None:
    """Return ``(rss_kib, pss_kib)``; None on vanish/parse race; PermissionError passthrough."""
    try:
        return parse_smaps_rollup(_read_text(smaps_path))
    except PermissionError:
        # Caller falls back to stat RSS with pss_kib=None, after re-verifying stat.
        raise
    except (OSError, ValueError):
        return None


def collect_process_tree(
    root_pid: int,
    *,
    proc_root: str | os.PathLike[str] = "/proc",
    root_starttime: int | None = None,
    page_size_kib: int | None = None,
) -> tuple[list[dict[str, Any]], int | None]:
    """Collect live process records for ``root_pid`` and all its descendants.

    Returns ``(processes, observed_root_starttime)`` where ``processes`` is sorted
    by PID. If ``root_starttime`` is given and no longer matches the root's
    current ``starttime`` (or root has exited), ``processes`` is empty so a reused
    root PID is never followed. ``observed_root_starttime`` is the root starttime
    observed in this pass, or ``root_starttime`` if unchanged/not visible.
    """
    proc = Path(proc_root)
    stats: dict[int, dict[str, Any]] = {}
    try:
        entries = list(os.scandir(proc))
    except OSError:
        return [], root_starttime

    for entry in entries:
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        stat = _read_stat_path(proc / entry.name / "stat")
        if stat is not None:
            stats[pid] = stat

    root_stat = stats.get(root_pid)
    if root_stat is None:
        return [], root_starttime
    observed_starttime = root_stat["starttime"]
    if root_starttime is not None and observed_starttime != root_starttime:
        # Root PID now belongs to a different process; do not follow its tree.
        return [], root_starttime

    children_by_ppid: dict[int, list[int]] = {}
    for pid, stat in stats.items():
        children_by_ppid.setdefault(stat["ppid"], []).append(pid)

    # Breadth-first traversal over the full topology (including Z links so a
    # zombie's not-yet-reparented children stay reachable), filtering Z/X later.
    visited = {root_pid}
    queue = deque([root_pid])
    candidate_pids: list[int] = []
    while queue:
        current = queue.popleft()
        candidate_pids.append(current)
        for child_pid in children_by_ppid.get(current, ()):
            if child_pid not in visited:
                visited.add(child_pid)
                queue.append(child_pid)

    psize_kib = page_size_kib if page_size_kib is not None else _page_size_kib()
    processes: list[dict[str, Any]] = []
    for pid in sorted(candidate_pids):
        initial = stats.get(pid)
        if initial is None or initial["state"] in _SKIP_STATES:
            continue

        try:
            smaps_result = _read_smaps(proc / str(pid) / "smaps_rollup")
        except PermissionError:
            # Some hardened kernels restrict smaps_rollup for other UIDs.
            rss_kib: int | None = max(0, initial["rss_pages"]) * psize_kib
            pss_kib: int | None = None
        else:
            if smaps_result is None:
                # Process exited (or smaps unreadable) during the sample: skip it.
                continue
            smaps_rss, pss_kib = smaps_result
            rss_kib = (
                smaps_rss
                if smaps_rss is not None
                else max(0, initial["rss_pages"]) * psize_kib
            )

        # Verify PID identity and liveness after reading smaps_rollup.
        verified = _read_stat_path(proc / str(pid) / "stat")
        if verified is None or verified["starttime"] != initial["starttime"]:
            continue
        if verified["state"] in _SKIP_STATES:
            continue

        cpu_ticks = verified["utime"] + verified["stime"]
        processes.append(
            {
                "pid": pid,
                "ppid": verified["ppid"],
                "comm": verified["comm"],
                "state": verified["state"],
                "starttime_ticks": verified["starttime"],
                "rss_kib": rss_kib,
                "pss_kib": pss_kib,
                "utime_ticks": verified["utime"],
                "stime_ticks": verified["stime"],
                "cpu_ticks": cpu_ticks,
            }
        )

    return processes, observed_starttime


class ProcessTreeSampler:
    """Background sampler of a process tree with phase labels and JSONL output.

    Args:
        root_pid: Root process ID to follow (and re-pin its ``starttime``).
        interval: Sampling interval in seconds (default ``0.25``).
        output: Optional JSONL destination: a filesystem path (overwritten on
            ``start``) or an open text stream (left open for the caller). When
            omitted, raw samples are still retained in ``self.samples``.
        phase: Initial phase label for samples (default ``"startup"``).
        proc_root: Procfs mount point (default ``"/proc"``; injectable for tests).

    Use ``start()``/``stop()`` (or a ``with`` block), ``set_phase(name)`` to switch
    phases, and ``summary()`` (also returned by ``stop()``) for phase statistics
    alongside the preserved raw samples. No shell commands or ``psutil`` are used.
    """

    def __init__(
        self,
        root_pid: int,
        interval: float = DEFAULT_INTERVAL,
        output: str | os.PathLike[str] | TextIO | None = None,
        phase: str = DEFAULT_PHASES[0],
        *,
        proc_root: str | os.PathLike[str] = "/proc",
    ) -> None:
        if root_pid <= 0:
            raise ValueError("root_pid must be positive")
        if interval <= 0:
            raise ValueError("interval must be positive")
        if not phase or not isinstance(phase, str):
            raise ValueError("phase must be a non-empty string")

        self.root_pid = root_pid
        self.interval = float(interval)
        self.proc_root = proc_root
        self._phase = phase
        self._phase_lock = threading.Lock()
        self._output = output
        self._stream: TextIO | None = None
        self._owns_stream = False
        self._stop_event = threading.Event()
        self._thread: threading.Thread | None = None
        self._samples_lock = threading.Lock()
        self.samples: list[dict[str, Any]] = []
        self.error: BaseException | None = None
        self._root_starttime: int | None = None

    @property
    def phase(self) -> str:
        with self._phase_lock:
            return self._phase

    def set_phase(self, phase: str) -> None:
        """Set the phase string recorded on subsequent samples."""
        if not phase or not isinstance(phase, str):
            raise ValueError("phase must be a non-empty string")
        with self._phase_lock:
            self._phase = phase

    def start(self) -> None:
        """Start sampling immediately, then once per ``interval`` seconds."""
        if self._thread is not None and self._thread.is_alive():
            raise RuntimeError("sampler is already running")
        if self._owns_stream and self._stream is not None:
            self._stream.close()
            self._stream = None
        self._stop_event = threading.Event()
        self.error = None
        self._stream = self._open_output()
        self._thread = threading.Thread(
            target=self._run,
            name=f"proc-tree-sampler-{self.root_pid}",
            daemon=True,
        )
        self._thread.start()

    def _open_output(self) -> TextIO | None:
        if self._output is None:
            return None
        if isinstance(self._output, (str, os.PathLike)):
            path = Path(self._output)
            path.parent.mkdir(parents=True, exist_ok=True)
            self._owns_stream = True
            return open(path, "w", encoding="utf-8")
        self._owns_stream = False
        return self._output

    def _record_sample(self, sample: dict[str, Any]) -> None:
        with self._samples_lock:
            self.samples.append(sample)
        if self._stream is not None:
            self._stream.write(json.dumps(sample, separators=(",", ":")) + "\n")
            self._stream.flush()

    def _sample_once(self) -> None:
        processes, observed = collect_process_tree(
            self.root_pid,
            proc_root=self.proc_root,
            root_starttime=self._root_starttime,
        )
        if self._root_starttime is None and observed is not None:
            self._root_starttime = observed

        total_rss = sum(p["rss_kib"] for p in processes if p["rss_kib"] is not None)
        total_pss = sum(p["pss_kib"] for p in processes if p["pss_kib"] is not None)
        total_cpu = sum(p["cpu_ticks"] for p in processes)
        pss_missing = sum(1 for p in processes if p["pss_kib"] is None)
        sample = {
            "wall_time": time.time(),
            "monotonic": time.monotonic(),
            "phase": self.phase,
            "root_pid": self.root_pid,
            "process_count": len(processes),
            "total_rss_kib": total_rss,
            "total_pss_kib": None if pss_missing else total_pss,
            "total_pss_partial": bool(pss_missing),
            "total_cpu_ticks": total_cpu,
            "pss_missing_count": pss_missing,
            "processes": processes,
        }
        self._record_sample(sample)

    def _run(self) -> None:
        next_tick = time.monotonic()
        try:
            while not self._stop_event.is_set():
                self._sample_once()
                next_tick += self.interval
                now = time.monotonic()
                if next_tick < now:
                    # Sampling took longer than interval: reschedule without burst.
                    next_tick = now + self.interval
                self._stop_event.wait(next_tick - now)
        except BaseException as exc:  # surfaced on stop() rather than silently lost
            self.error = exc

    def stop(self, timeout: float = 10.0) -> dict[str, Any]:
        """Stop sampling, join the worker, close owned output, return summary."""
        self._stop_event.set()
        if self._thread is not None:
            self._thread.join(timeout=timeout)
            if self._thread.is_alive():
                raise TimeoutError("sampler thread did not stop in time")
        if self._stream is not None and self._owns_stream:
            self._stream.close()
        if self._stream is not None and not self._owns_stream:
            self._stream.flush()
        self._stream = None
        if self.error is not None:
            raise self.error
        return self.summary()

    def summary(self) -> dict[str, Any]:
        """Summarize phase metrics while keeping raw samples attached."""
        with self._samples_lock:
            snapshot = list(self.samples)
        return summarize_samples(snapshot)

    def write_jsonl(self, path: str | os.PathLike[str]) -> None:
        """Write all preserved raw samples as JSON Lines to ``path``."""
        with open(path, "w", encoding="utf-8") as handle:
            for sample in self.samples:
                handle.write(json.dumps(sample, separators=(",", ":")) + "\n")

    def __enter__(self) -> ProcessTreeSampler:
        self.start()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.stop()


def _metric_stats(values: list[float | int]) -> dict[str, float | int | None]:
    if not values:
        return {"min": None, "median": None, "mean": None, "max": None}
    return {
        "min": min(values),
        "median": statistics.median(values),
        "mean": statistics.fmean(values),
        "max": max(values),
    }


def summarize_samples(
    samples: Iterable[Mapping[str, Any]],
    *,
    clk_tck: int | None = None,
) -> dict[str, Any]:
    """Summarize RSS, PSS, process count and CPU by phase; preserve raw samples.

    Returns a dict with ``sample_count``, ``phases`` (always containing
    ``startup``, ``idle``, ``measured`` and ``post`` plus any other phase names
    present) and ``samples`` (the untouched input samples in original order).

    Phase totals summarize tree ``total_rss_kib`` and ``total_pss_kib`` (RSS and
    PSS are never merged; see module docstring for the shared-page RSS caveat).
    ``per_process`` maps string PID to max RSS/PSS, max cumulative CPU ticks and
    ``cpu_ticks_used`` (sum of non-negative per-interval CPU counter deltas within
    the phase, immune to PID reuse jumps because ``starttime_ticks`` is part of
    the counter identity) plus ``cpu_time_seconds`` when tick rate is available.
    """
    raw = list(samples)
    ticks_per_sec = clk_tck if clk_tck is not None else _clock_ticks_per_second()

    phase_names: list[str] = list(DEFAULT_PHASES)
    for sample in raw:
        name = sample.get("phase")
        if isinstance(name, str) and name not in phase_names:
            phase_names.append(name)

    phases_summary: dict[str, dict[str, Any]] = {}
    # Charge each interval to the phase of its ending sample. Grouping first
    # would reorder warmup, custom or repeated phases and corrupt the deltas.
    last_cpu: dict[tuple[int, Any], int] = {}
    used: Counter[tuple[str, int]] = Counter()
    for sample in sorted(raw, key=lambda s: s.get("monotonic", 0)):
        phase = sample.get("phase")
        if not isinstance(phase, str):
            continue
        for proc in sample.get("processes", []):
            pid = int(proc["pid"])
            key = (pid, proc.get("starttime_ticks"))
            cpu = int(proc.get("cpu_ticks", 0))
            used[phase, pid] += max(0, cpu - last_cpu.get(key, cpu))
            last_cpu[key] = cpu

    for phase_name in phase_names:
        phase_samples = [s for s in raw if s.get("phase") == phase_name]
        rss_values = [s["total_rss_kib"] for s in phase_samples]
        # Samples with unreadable smaps_rollup carry partial PSS totals; keep
        # them out of the PSS aggregates instead of reporting them as complete.
        pss_values = [
            s["total_pss_kib"] for s in phase_samples
            if s.get("total_pss_kib") is not None
            and not s.get("total_pss_partial")
            and not s.get("pss_missing_count")
        ]
        peak_count = max(
            (int(s.get("process_count", len(s.get("processes", [])))) for s in phase_samples),
            default=0,
        )

        per_proc: dict[str, dict[str, Any]] = {}
        for sample in phase_samples:
            for proc in sample.get("processes", []):
                pid = int(proc["pid"])
                cpu = int(proc.get("cpu_ticks", 0))
                pid_key = str(pid)
                entry = per_proc.get(pid_key)
                if entry is None:
                    entry = {
                        "comm": proc.get("comm", ""),
                        "samples_seen": 0,
                        "max_rss_kib": None,
                        "max_pss_kib": None,
                        "max_cpu_ticks": None,
                        "cpu_ticks_used": used[phase_name, pid],
                    }
                    per_proc[pid_key] = entry
                entry["samples_seen"] += 1
                rss = proc.get("rss_kib")
                if rss is not None:
                    entry["max_rss_kib"] = (
                        rss if entry["max_rss_kib"] is None else max(entry["max_rss_kib"], rss)
                    )
                pss = proc.get("pss_kib")
                if pss is not None:
                    entry["max_pss_kib"] = (
                        pss if entry["max_pss_kib"] is None else max(entry["max_pss_kib"], pss)
                    )
                entry["max_cpu_ticks"] = (
                    cpu if entry["max_cpu_ticks"] is None else max(entry["max_cpu_ticks"], cpu)
                )

        if ticks_per_sec:
            for entry in per_proc.values():
                entry["cpu_time_seconds"] = round(entry["cpu_ticks_used"] / ticks_per_sec, 6)
        else:
            for entry in per_proc.values():
                entry["cpu_time_seconds"] = None

        phases_summary[phase_name] = {
            "sample_count": len(phase_samples),
            "rss_kib": _metric_stats(rss_values),
            "pss_kib": _metric_stats(pss_values),
            "pss_incomplete_samples": len(phase_samples) - len(pss_values),
            "peak_process_count": peak_count,
            "per_process": per_proc,
        }

    return {
        "sample_count": len(raw),
        "phases": phases_summary,
        "samples": raw,
    }
