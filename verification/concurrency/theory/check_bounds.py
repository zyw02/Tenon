"""Check symbolic scheduling bounds with Z3 only. No builds or traffic."""
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

BASE = Path(__file__).resolve().parent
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


def check(solver: str, spec: Path, count: int) -> list[str]:
    names = re.findall(r'^\(echo "([^"\n]+)"\)$', spec.read_text(), re.MULTILINE)
    if len(names) != count or len(set(names)) != count:
        sys.exit(f"{spec.name}: missing or duplicate proof labels.")
    expected = [entry for name in names for entry in (name, "sat", "unsat")]
    result = subprocess.run(
        [solver, "-T:15", "-memory:128", "-smt2", str(spec)],
        capture_output=True, text=True, timeout=20,
    )
    if result.returncode or result.stderr or result.stdout.splitlines() != expected:
        sys.exit(f"{spec.name}: unproven condition or solver error.\n{result.stdout}\n{result.stderr}")
    return names


def main() -> None:
    solver = os.getenv("AIOS_Z3") or (str(LOCAL) if LOCAL.is_file() else shutil.which("z3"))
    if not solver:
        sys.exit("Set AIOS_Z3 to a local Z3 executable.")
    names = [name for spec, count in SPECS.items() for name in check(solver, BASE / spec, count)]
    print(subprocess.check_output([solver, "-version"], text=True).strip())
    print(f"Verified {len(names)} symbolic implications with consistent premises.")
    print("Scope: integer models only. No Rust implementation or wall time was checked.")
    print("\n".join(names))


if __name__ == "__main__":
    main()
