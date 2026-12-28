"""Select local formal checks for the tracked changes against one Git revision."""
from fnmatch import fnmatchcase
from hashlib import sha256
import os
from pathlib import Path
import subprocess
import tomllib

from evidence import slug
import model_mutations as models
import proof_mutations as proofs
import runtime_mutations as runtime
from concurrency.theory import check_bounds
from native.dylib.verification import check as dylib, runtime_mutations as native_runtime

HERE = Path(__file__).resolve().parent
POLICY = HERE / "contracts.toml"
FAST = {"kernel.version", "kernel.proof", "dylib.version", "dylib.proof", "z3.version",
        *("z3." + Path(spec).stem for spec in check_bounds.SPECS)}


def revision(root, mode, base_ref=None, *, snapshot=None):
    command = ["git", "--no-replace-objects", "--no-optional-locks"]
    if snapshot is not None:
        command.append(f"--work-tree={snapshot}")

    def git(*args):
        return subprocess.check_output([*command, *args], cwd=root, stderr=subprocess.PIPE)

    def commit(ref):
        return git("rev-parse", "--verify", "--end-of-options", ref + "^{commit}").decode().strip()

    result = dict(head=None, tree=None, base=None, dirty=None, changes=[], fallback=[], diff_sha256=None)
    if not (root / ".git").exists():
        if mode == "affected":
            result["fallback"].append("no Git history")
        return result
    try:
        result["head"] = commit("HEAD")
        result["dirty"] = bool(git("status", "--porcelain=v1", "-z", "--untracked-files=all"))
        if not result["dirty"]:
            result["tree"] = git("rev-parse", "HEAD^{tree}").decode().strip()
        if mode != "affected":
            return result
        base = commit(base_ref or "HEAD")
        # The private copy contains tracked files only. Never silently omit a new input.
        extra = git("ls-files", "--others", "--exclude-standard", "-z")
        options = ["diff", "--no-ext-diff", "--no-textconv", "--no-renames"]
        files = git(*options, "--name-only", "-z", base, "--") + extra
        result["changes"] = sorted(set(map(os.fsdecode, files.split(b"\0")[:-1])))
        if extra:
            result["fallback"].append("untracked files outside the snapshot")
            return result
        # A path list alone cannot distinguish two successive edits to the same file.
        diff = git(*options, "--binary", "--full-index", base, "--")
        result.update(base=base, diff_sha256=sha256(diff).hexdigest())
    except (OSError, subprocess.CalledProcessError) as error:
        result["fallback"].append(f"cannot establish revision: {error}")
    return result


def inventory():
    """Enumerate actual checks from the same declarations used by the runners."""
    table = {}

    def add(key, *dependencies):
        if key in table:
            raise ValueError(f"duplicate check ID {key}")
        table[key] = set(dependencies)

    for key in FAST:
        add(key)
    add("tlc.java")
    for label, *_ in proofs.MUTATIONS:
        add(proofs.proof_id(label), "kernel.proof")
    for model in models.MODELS:
        add("model." + model, "tlc.java")
    for case in models.CASES:
        add(models.model_id(*case), "model." + case[0])
    for suite, cases in runtime.SUITES.items():
        baseline = "runtime.baseline." + suite
        add(baseline + ".build")
        add(baseline, baseline + ".build")
        for label, *_ in cases:
            key = runtime.runtime_id(label)
            add(key + ".build", baseline)
            add(key, key + ".build")
    for group in dylib.BASELINES:
        if group != "dylib.proof":
            add(group, "tlc.java")
    for group, (label, *_) in dylib.cases():
        add(group + "." + slug(label), group)
    add("dylib.fetch")
    for label, *_ in native_runtime.CASES:
        key = native_runtime.runtime_id(label)
        add(key + ".baseline.build", "dylib.fetch")
        add(key + ".baseline", key + ".baseline.build")
        add(key + ".build", key + ".baseline")
        add(key, key + ".build")
    unknown = set().union(*table.values()) - table.keys()
    if unknown:
        raise ValueError(f"unknown prerequisites: {sorted(unknown)}")
    return table


def load_policy(table, raw):
    policy = tomllib.loads(raw.decode())
    if set(policy) != {"representatives", "contract"}:
        raise ValueError("unexpected sections in contracts.toml")
    representatives = policy["representatives"]
    if set(representatives) != set(map(str, runtime.REQUIRED)):
        raise ValueError("one runtime representative is required for each of the eleven requirements")
    actual_cases = {case[0]: suite for suite, cases in runtime.SUITES.items() for case in cases}
    for number, label in representatives.items():
        if not isinstance(label, str) or not label.startswith(number + ". ") or label not in actual_cases:
            raise ValueError(f"unknown representative {number}: {label}")
    if not any(actual_cases[label] == "extension_contract" for label in representatives.values()):
        raise ValueError("the representative cases must exercise the joint regression suite")
    model_set, suite_set, proof_set = set(), set(), set()
    known_proofs = {case[0] for case in proofs.MUTATIONS}
    for name, area in policy["contract"].items():
        allowed = {"requirements", "paths", "models", "proofs", "suites", "dylib"}
        if (set(area) - allowed or not area.get("paths") or "requirements" not in area
                or any(not isinstance(values, list) for key, values in area.items() if key != "dylib")
                or any(not isinstance(path, str) or not path for path in area["paths"])
                or any(type(n) is not int or n not in runtime.REQUIRED for n in area["requirements"])
                or type(area.get("dylib", False)) is not bool):
            raise ValueError(f"invalid contract: {name}")
        model_set.update(area.get("models", []))
        suite_set.update(area.get("suites", []))
        for label in area.get("proofs", []):
            if label not in known_proofs or proofs.proof_id(label) not in table:
                raise ValueError(f"unknown proof mutation: {label}")
            proof_set.add(label)
    if proof_set != known_proofs:
        raise ValueError(f"unassigned proof mutations: {sorted(known_proofs - proof_set)}")
    if suite_set != runtime.SUITES.keys() or model_set != set(models.MODELS):
        raise ValueError("each runtime suite and TLC model must be assigned to a contract")
    for suffix in ("cfg", "tla"):
        if {p.stem for p in HERE.glob("*." + suffix)} != model_set:
            raise ValueError(f"unpaired or unregistered model (*.{suffix})")
        names = {p.stem for p in (HERE.parent / "native/dylib/verification").glob("*." + suffix)}
        if names != {"EventSwitch", "RustUnload"}:
            raise ValueError(f"unpaired or unregistered dynamic library model (*.{suffix})")
    if {p.name for p in check_bounds.BASE.glob("*.smt2")} != check_bounds.SPECS.keys():
        raise ValueError("unregistered SMT input")
    return policy


def selection(area, table):
    selected = set()
    for model in area.get("models", []):
        key = "model." + model
        selected.add(key)
        selected.update(child for child, deps in table.items() if key in deps)
    for suite in area.get("suites", []):
        selected.update(runtime.runtime_id(row[0]) for row in runtime.SUITES[suite])
    selected.update(proofs.proof_id(label) for label in area.get("proofs", []))
    if area.get("dylib"):
        selected.update(key for key in table if key.startswith("dylib."))
    return selected


def plan(mode, rev, raw=None):
    raw = POLICY.read_bytes() if raw is None else raw
    table = inventory()
    policy = load_policy(table, raw)
    areas = policy["contract"]
    fallback = list(rev["fallback"])
    affected = {}
    changed = set(rev["changes"])
    direct = set()
    for path in sorted(changed):
        matches = []
        for name, area in areas.items():
            inputs = {f"verification/{model}.{ext}" for model in area.get("models", [])
                      for ext in ("cfg", "tla")}
            if path in inputs or any(fnmatchcase(path, pat) for pat in area["paths"]):
                matches.append(name)
        if (not matches or Path(path).name in {"Cargo.toml", "Cargo.lock", "build.rs", "config.toml"}
                or (path.startswith("native/dylib/verification/") and path.endswith(".py")
                    and path != "native/dylib/verification/late_listener.py")
                or path in {"docs/architecture.md", "docs/reliability.md"}):
            fallback.append(path)
        for name in matches:
            affected.setdefault(name, []).append(path)
    # Also follow physical edit sites and test files even across domain boundaries.
    for label, location, *_ in proofs.MUTATIONS:
        if location in changed:
            direct.add(proofs.proof_id(label))
    for suite, cases in runtime.SUITES.items():
        for label, location, *_ in cases:
            if "src/" + location in changed or f"tests/{suite}.rs" in changed:
                direct.add(runtime.runtime_id(label))
    representatives = {n: runtime.runtime_id(v) for n, v in policy["representatives"].items()}
    # Every affected run exercises the joint test in the extension_contract
    # baseline. Only the quick mode needs a separate invocation of that suite.
    selected = FAST | set(representatives.values()) | direct
    reasons = {}
    for name, paths in affected.items():
        area = areas[name]
        checks = selection(area, table)
        reasons[name] = dict(paths=paths, requirements=area["requirements"], checks=sorted(checks))
        selected.update(checks)
    if fallback:
        selected.update(table)
    pending = list(selected)
    while pending:
        for dep in table[pending.pop()] - selected:
            selected.add(dep)
            pending.append(dep)

    required = {"quick": FAST | {"joint"}, "affected": selected, "formal": set(table)}[mode]
    return dict(**{k: v for k, v in rev.items() if k != "fallback"},
                mode=mode, policy_sha256=sha256(raw).hexdigest(), fallback=fallback,
                contracts=reasons, representatives=representatives, direct=sorted(direct),
                required=sorted(required), unselected_formal=sorted(table.keys() - required))
