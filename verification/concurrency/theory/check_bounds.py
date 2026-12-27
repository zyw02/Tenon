"""Check symbolic scheduling bounds with Z3 only. No builds or traffic."""
import os
from pathlib import Path
import re
import shutil
import sys

BASE = Path(__file__).resolve().parent
sys.path.insert(0, str(BASE.parents[1]))
from evidence import Report

LOCAL = BASE.parents[2] / "target" / "proof-verus" / "verus-x86-linux" / "z3"
SPECS = {
    "channel_bounds.smt2": 24,
    "replica_routing.smt2": 5,
    "credit_return.smt2": 5,
    "route_optimum.smt2": 7,
    "dispatch.smt2": 6,
    "balanced_dispatch.smt2": 6,
    "early_prefix.smt2": 6,
    "stream_pacing.smt2": 6,
    "stream_admission.smt2": 5,
    "joint_scheduling.smt2": 7,
}


def check(solver: str, spec: Path, count: int, report: Report) -> list[str]:
    names = re.findall(r'^\(echo "([^"\n]+)"\)$', spec.read_text(), re.MULTILINE)
    if len(names) != count or len(set(names)) != count:
        sys.exit(f"{spec.name}: missing or duplicate proof labels.")
    expected = [entry for name in names for entry in (name, "sat", "unsat")]
    report.run("z3." + spec.stem, [solver, "-T:15", "-memory:128", "-smt2", spec],
               timeout=20, kind="z3", expected=expected)
    return names


def main(report=None, *, verbose=True) -> None:
    report = report or Report()
    solver = os.getenv("AIOS_Z3") or (str(LOCAL) if LOCAL.is_file() else shutil.which("z3"))
    if not solver:
        sys.exit("Set AIOS_Z3 to a local Z3 executable.")
    names = [name for spec, count in SPECS.items() for name in check(solver, BASE / spec, count, report)]
    report.run("z3.version", [solver, "-version"], phase="setup", echo=True)
    print(f"Verified {len(names)} symbolic implications with consistent premises.")
    print("Scope: integer models only. No Rust implementation or wall time was checked.")
    if verbose:
        print("\n".join(names))


if __name__ == "__main__":
    main()
