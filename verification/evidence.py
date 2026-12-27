"""Record an observation only after checking the expected result of that command."""
from collections import Counter
import json
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import tempfile
import time


class Stopped(SystemExit):
    def __init__(self, status, message):
        self.status = status
        super().__init__(message)


def slug(label):
    return re.sub('[^a-z0-9]+', '-', label.lower()).strip('-')


def rebuilt_test(text, directory):
    """Require Cargo to rebuild this crate and its test, even with incremental codegen."""
    manifest = str(directory / "Cargo.toml")
    source = str(directory / "src/lib.rs")
    compiled = linked = False
    for line in text.splitlines():
        if not line.startswith("{"):
            continue
        try:
            event = json.loads(line)
        except ValueError:
            return False
        if not isinstance(event, dict):
            return False
        if event.get("reason") == "build-finished":
            return event.get("success") is True and compiled and linked
        if (event.get("reason") != "compiler-artifact" or event.get("manifest_path") != manifest
                or event.get("fresh") is not False):
            continue
        # A --lib test compiles and links src/lib.rs in a single artifact.
        if not isinstance(event.get("target"), dict) or not isinstance(event.get("profile"), dict):
            return False
        if event["target"].get("src_path") == source:
            compiled = True
        if event.get("executable") and event["profile"].get("test") is True:
            linked = True
    return False


def coverage(rows):
    """Separate successful baselines from detected faults, with no credit for skips."""
    result = {"kernel": Counter(), "dylib": Counter()}
    for row in rows:
        if row["status"] != "PASS":
            continue
        counts = result["dylib" if row["id"].startswith("dylib.") else "kernel"]
        kind = row["kind"]
        if row["phase"] == "mutation":
            counts[kind + "_detections"] += 1
        elif row["phase"] == "baseline":
            if kind == "verus":
                counts["verified"] += row["verified"]
            elif kind == "z3":
                counts["implications"] += row["implications"]
            elif kind == "tlc":
                counts["model_runs"] += 1
            elif kind == "rust":
                counts["rust_runs"] += 1
                if row["id"] in ("joint", "runtime.baseline.extension_contract"):
                    counts["contract_tests"] += row["tests_passed"]
    return result


def verdict(kind, code, text, expected, mutation):
    """A negative check needs its particular witness, never just a failing exit."""
    if code == 124 or (kind == "verus" and re.search(
            r"(?im)^error: .*?(?:timed out|resource limit exceeded|exceeded resource limit)", text)):
        return "TIMEOUT"
    if code < 0:
        return "ERROR"
    if kind == "verus":
        result = re.findall(r"^verification results:: (\d+) verified, (\d+) errors?\b", text, re.M)
        if len(result) != 1:
            return "ERROR"
        proved, errors = map(int, result[0])
        if code not in (0, 1):
            return "ERROR"
        if mutation:
            ok = code == 1 and errors > 0
        else:
            ok = code == 0 and proved > 0 and errors == 0
    elif kind == "tlc":
        # Match the diagnostic itself. A suffix of a different invariant, or
        # the intended name appearing later in a state trace, is insufficient.
        violations = re.findall(
            r"^Error: (?:(?:Invariant|Action property) )?(\w+ is violated|Temporal properties were violated)"
            r"(?:\.| by the initial state:)$", text, re.M)
        complete = ("Model checking completed. No error has been found." in text
                    and re.search(r"^\d+ states generated, \d+ distinct states found, 0 states left on queue\.",
                                  text, re.M))
        if code == 0:
            if not complete or violations:
                return "ERROR"
            return "FAIL" if mutation else "PASS"
        if mutation:
            if code not in (12, 13) or len(violations) != 1:
                return "ERROR"
            ok = re.fullmatch(expected, violations[0])
        else:
            return "FAIL" if violations or "Deadlock reached" in text else "ERROR"
    elif kind == "rust":
        if code not in (0, 101) or not re.search(r"^test result: (?:ok|FAILED)\.", text, re.M):
            return "ERROR"
        if mutation:
            if code == 0:
                ran = (f"test {expected} ... ok" in text.splitlines()
                       and "test result: ok. 1 passed; 0 failed;" in text)
                return "FAIL" if ran else "ERROR"
            ok = (f"test {expected} ... FAILED" in text.splitlines()
                  and "test result: FAILED. 0 passed; 1 failed;" in text)
        else:
            lines = set(text.splitlines())
            ok = (code == 0 and re.search(r"^test result: ok\. [1-9]\d* passed; 0 failed;", text, re.M)
                  and all(f"test {name} ... ok" in lines for name in expected))
            if code == 0 and not ok:
                return "ERROR"
    elif kind == "z3":
        if "timeout" in text.splitlines():
            return "TIMEOUT"
        if code or "unknown" in text.splitlines():
            return "ERROR"
        ok = text.splitlines() == expected
    elif kind == "build":
        return "PASS" if code == 0 else "ERROR"
    elif kind == "success" and not mutation:
        if code and re.search(r"(?m)^error: (could not compile|linking with|failed to (get|download))", text):
            return "ERROR"
        if code == 0 and expected and not re.search(expected, text, re.M):
            return "ERROR"
        ok = code == 0
    else:
        raise ValueError(f"unsupported check: {kind}, mutation={mutation}")
    return "PASS" if ok else "FAIL"


class Report:
    """The standalone checkers share the same predicates, without writing a report."""
    def __init__(self, directory=None):
        self.directory = directory
        self.rows = {}
        self.start = time.monotonic()

    def write(self, name, data):
        if self.directory:
            tmp = self.directory / (name + ".tmp")
            tmp.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")
            tmp.replace(self.directory / name)

    def run(self, key, args, *, cwd=None, env=None, kind="success", expected=None,
            mutation=False, timeout=None, echo=False, phase=None, rebuild=False):
        if key in self.rows:
            raise Stopped("ERROR", f"duplicate evidence: {key}")
        args = list(map(str, args))
        phase = phase or ("mutation" if mutation else "baseline")
        row = dict(id=key, phase=phase, kind=kind, command=shlex.join(args),
                   cwd=str(cwd or Path.cwd()), limit_s=timeout, expected=expected,
                   exit_code=None, status="ERROR")
        if kind == "rust" or rebuild:
            row["cargo_incremental"] = (env if env is not None else os.environ).get("CARGO_INCREMENTAL")
        start = time.monotonic()
        proc = None
        text = ""
        if self.directory:
            row["log"] = f"{len(self.rows)+1:04d}.log"
            log = (self.directory / row["log"]).open("x+b")
        else:
            log = tempfile.TemporaryFile()
        with log, tempfile.TemporaryFile() as errors:
            try:
                proc = subprocess.Popen(args, cwd=cwd, env=env, start_new_session=True,
                                        stdout=log, stderr=errors if kind == "z3" else subprocess.STDOUT)
                row["exit_code"] = proc.wait(timeout=timeout)
                if errors.tell():
                    errors.seek(0)
                    log.write(errors.read())
                log.seek(0)
                text = log.read().decode(errors="replace")
                row["status"] = verdict(kind, proc.returncode, text, expected, mutation)
                if rebuild and row["status"] in ("PASS", "FAIL"):
                    row["rebuilt"] = rebuilt_test(text, Path(row["cwd"]))
                    if not row["rebuilt"]:
                        row.update(status="ERROR", reason="missing Cargo rebuild of the crate or its test")
                if errors.tell() or (phase == "setup" and row["status"] == "FAIL"):
                    row["status"] = "ERROR"
                if kind == "rust":
                    passed = re.search(r"^test result: ok\. (\d+) passed;", text, re.M)
                    if passed:
                        row["tests_passed"] = int(passed[1])
                    build = re.search(r"Finished .+ profile .+ in (?:(\d+)m )?([\d.]+)s", text)
                    if build:
                        row["cargo_build_s"] = 60 * int(build[1] or 0) + float(build[2])
                    elapsed = re.search(r"test result: .*finished in ([\d.]+)s", text)
                    if elapsed:
                        row["test_s"] = float(elapsed[1])
                if kind == "verus":
                    totals = re.search(r"verification results:: (\d+) verified, (\d+) errors?", text)
                    if totals:
                        row.update(verified=int(totals[1]), errors=int(totals[2]))
                if kind == "tlc":
                    states = re.search(r"^(\d+) states generated, (\d+) distinct states found,", text, re.M)
                    if states:
                        row.update(generated=int(states[1]), distinct=int(states[2]))
                if kind == "z3":
                    row["implications"] = len(expected) // 3
            except subprocess.TimeoutExpired:
                row["status"] = "TIMEOUT"
            except KeyboardInterrupt:
                row["status"] = "CANCELLED"
                raise
            except OSError as error:
                row["reason"] = str(error)
                log.write(str(error).encode())
            finally:
                if proc and proc.returncode is None:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    proc.wait()
                row["elapsed_s"] = round(time.monotonic() - start, 3)
                self.rows[key] = row
                if self.directory:
                    with (self.directory / "results.jsonl").open("a") as stream:
                        print(json.dumps(row), file=stream)
        if echo or row["status"] != "PASS":
            print(text if echo else text[-4000:], end="", flush=True)
        if row["status"] != "PASS":
            limit = f" (limit={timeout}s)" if timeout is not None else ""
            raise Stopped(row["status"], f"{row['status']} {phase} {key}{limit}: "
                          f"{row['command']} {row.get('reason', '')}")
        return text

    def finish(self, plan, status, reason=None):
        required = set(plan["required"])
        missing = sorted(required - self.rows.keys())
        counts = Counter(row["status"] for row in self.rows.values())
        if status == "PASS" and (required != self.rows.keys() or counts["PASS"] != len(self.rows)):
            status, reason = "ERROR", f"incomplete or unexpected evidence, missing: {missing}"
        detected = Counter(r["kind"] for r in self.rows.values()
                           if r["phase"] == "mutation" and r["status"] == "PASS")
        by_scope = coverage(self.rows.values())
        if self.directory:
            for scope, totals in by_scope.items():
                if totals:
                    print(f"  {scope}: " + ", ".join(f"{key}={n}" for key, n in totals.items()))
        self.write("summary.json", dict(
            mode=plan["mode"], head=plan["head"], tree=plan["tree"], base=plan["base"],
            dirty=plan["dirty"], diff_sha256=plan.get("diff_sha256"), status=status, reason=reason,
            policy_sha256=plan["policy_sha256"],
            elapsed_s=round(time.monotonic() - self.start, 3), counts=counts, not_run=missing,
            detected=sum(detected.values()), detections=detected, coverage=by_scope,
            timeouts=[r for r in self.rows.values() if r["status"] == "TIMEOUT"]))
        return status
