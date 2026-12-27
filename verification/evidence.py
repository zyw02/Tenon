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
        if mutation:
            ok = code != 0 and errors > 0
        else:
            ok = code == 0 and proved > 0 and errors == 0
    elif kind == "tlc":
        if mutation:
            if code and not re.search(r"\bis violated\b|\bwere violated\b", text):
                return "ERROR"
            ok = code != 0 and re.search(expected, text)
        else:
            ok = (code == 0 and "Model checking completed. No error has been found." in text
                  and re.search(r"^\d+ states generated, \d+ distinct states found, 0 states left on queue\.", text, re.M))
            if not ok and not re.search(r"is violated|were violated|Deadlock reached", text):
                return "ERROR"
    elif kind == "rust":
        if not re.search(r"^test result: (?:ok|FAILED)\.", text, re.M):
            return "ERROR"
        if mutation:
            ok = (code == 101 and f"test {expected} ... FAILED" in text.splitlines()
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
        ok = code == 0 and (not expected or re.search(expected, text, re.M))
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
            mutation=False, timeout=None, echo=False, phase=None):
        if key in self.rows:
            raise Stopped("ERROR", f"duplicate evidence: {key}")
        args = list(map(str, args))
        phase = phase or ("mutation" if mutation else "baseline")
        row = dict(id=key, phase=phase, kind=kind, command=shlex.join(args),
                   cwd=str(cwd or Path.cwd()), limit_s=timeout, expected=expected,
                   exit_code=None, status="ERROR")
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
                if errors.tell():
                    row["status"] = "ERROR"
                if kind == "rust":
                    build = re.search(r"Finished .+ profile .+ in (?:(\d+)m )?([\d.]+)s", text)
                    if build:
                        row["cargo_build_s"] = 60 * int(build[1] or 0) + float(build[2])
                if kind == "verus":
                    totals = re.search(r"verification results:: (\d+) verified, (\d+) errors?", text)
                    if totals:
                        row.update(verified=int(totals[1]), errors=int(totals[2]))
                if kind == "tlc":
                    states = re.search(r"^(\d+) states generated, (\d+) distinct states found,", text, re.M)
                    if states:
                        row.update(generated=int(states[1]), distinct=int(states[2]))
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
        self.write("summary.json", dict(
            mode=plan["mode"], head=plan["head"], tree=plan["tree"], base=plan["base"],
            dirty=plan["dirty"], status=status, reason=reason, policy_sha256=plan["policy_sha256"],
            elapsed_s=round(time.monotonic() - self.start, 3), counts=counts, not_run=missing,
            detected=sum(detected.values()), detections=detected,
            timeouts=[r for r in self.rows.values() if r["status"] == "TIMEOUT"]))
        return status
