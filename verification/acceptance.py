"""Run the plan in the portable source tree, retaining per-case evidence outside it."""
import argparse
import json
import os
from pathlib import Path
import signal
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]
from contracts import (check_bounds, dylib, models, native_runtime, plan, proofs,
                       revision, runtime)
from evidence import Report, Stopped


def tools(source):
    def locate(key, default):
        path = source / os.environ.get(key, default)
        os.environ[key] = str(path.resolve())
        return path.resolve()

    verus = locate("AIOS_VERUS", "target/proof-verus/verus-x86-linux/verus")
    jar = locate("AIOS_TLA_JAR", "target/tla2tools.jar")
    if not os.access(verus, os.X_OK) or not verus.is_file():
        raise Stopped("ERROR", "Set AIOS_VERUS to the Verus executable. See verification/README.md")
    if not os.environ.get("AIOS_Z3"):
        os.environ["AIOS_Z3"] = str(verus.with_name("z3"))
    elif "/" in os.environ["AIOS_Z3"]:
        locate("AIOS_Z3", "")
    return verus, jar


def execute(source, work, report):
    mode = work["mode"]
    selected = set(work["required"])
    if mode == "affected":
        if not work["base"]:
            raise Stopped("ERROR", "--affected needs a Git baseline and tracked inputs. "
                          "Stage new files or run ./verify formal for a full check.")
        snapshot = revision(source, mode, work["base"], snapshot=Path.cwd())
        if any(snapshot[key] != work[key] for key in ("head", "base", "changes", "diff_sha256")):
            raise Stopped("ERROR", "working files differ from the private verification snapshot")

    verus, jar = tools(source)
    if "tlc.java" in selected:
        models.validate_jar(jar)
        report.run("tlc.java", ["java", "-version"], phase="setup", echo=True,
                   expected=r'^(?:openjdk|java) version "17(?:\.|")')
    report.run("kernel.version", [verus, "--version"], phase="setup", echo=True,
               expected=r"^\s*Version: 0\.2026\.10\.04\.426d8b0\s*$")
    report.run("kernel.proof", [verus, "--no-cheating", "--crate-type", "lib",
                                "--triggers-mode", "silent", "verification/kernel_proof.rs"],
               kind="verus", echo=True)
    check_bounds.main(report, verbose=mode == "formal")
    if mode == "quick":
        # Keep debug assertions; skip debug symbols on the short developer path.
        env = os.environ.copy()
        env.setdefault("CARGO_PROFILE_TEST_DEBUG", "0")
        report.run("joint", ["cargo", "test", "--locked", "-p", "kernel", "--test", "extension_contract",
                             "--", "--color", "never"],
                   kind="rust", expected=[runtime.JOINT], env=env)
        print("Passed extension_contract including the joint regression for all eleven requirements.",
              flush=True)
        dylib.verify(False, selected, report)
        return

    if any(key.startswith("proof.") for key in selected):
        proofs.check(str(verus), selected, report)
    if any(key.startswith("model.") for key in selected):
        models.baselines(jar, selected, report)
        models.check(jar, selected, report)
    runtime.check(selected, report)
    if "dylib.fetch" in selected:
        report.run("dylib.fetch", ["cargo", "fetch", "--manifest-path", "native/dylib/Cargo.toml",
                                    "--locked"], phase="setup", kind="build", echo=True)
    dylib.verify(any(key.startswith("dylib.RustUnload") for key in selected), selected, report)
    if "dylib.fetch" in selected:
        native_runtime.check(selected, report)


def main():
    parser = argparse.ArgumentParser(prog="./verify formal", allow_abbrev=False)
    parser.add_argument("source", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("targets", type=Path, help=argparse.SUPPRESS)
    scope = parser.add_mutually_exclusive_group()
    scope.add_argument("--quick", action="store_const", const="quick", dest="mode",
                       help="positive proofs, integer constraints and joint tests")
    scope.add_argument("--affected", action="store_const", const="affected", dest="mode",
                       help="check tracked changes and the eleven representative mutations")
    parser.set_defaults(mode="formal")
    parser.add_argument("--plan", action="store_true", help="preview the checks without executing them")
    parser.add_argument("--base", help="compare against this Git revision (default: HEAD)")
    parser.add_argument("--json", action="store_true", help="print the plan as JSON")
    args = parser.parse_args()
    if args.json and not args.plan:
        parser.error("--json requires --plan")
    if args.base is not None and (args.mode != "affected" or not args.base):
        parser.error("--base requires --affected and a Git revision")
    rev = revision(args.source, args.mode, args.base)
    work = plan(args.mode, rev)
    if args.plan:
        if args.json:
            print(json.dumps(work, indent=2, sort_keys=True))
        else:
            label = work["head"] or "source archive"
            if work["dirty"]:
                label += " with local edits"
            print(f"{args.mode}: {label}")
            if work["base"]:
                print(f"  Compared with {work['base']} ({len(work['changes'])} changed paths)")
            elif args.mode == "affected":
                print("  Preview only: execution requires a Git baseline and tracked files.")
            for key, area in work["contracts"].items():
                print(f"  {key} {area['requirements']} <- {', '.join(area['paths'])}")
            if work["fallback"]:
                paths = work["fallback"]
                print("  Full formal coverage: " + ", ".join(paths[:5])
                      + (f" and {len(paths)-5} more" if len(paths) > 5 else ""))
            required = work["required"]
            print(f"Required ({len(required)}), grouped by stage:")
            for stage in sorted({key.split('.')[0] for key in required}):
                ids = [key for key in required if key.split('.')[0] == stage]
                print(f"  {stage}: " + (", ".join(ids) if len(ids) <= 5 else f"{len(ids)} checks"))
            print("Use --plan --json for individual IDs.")
        return 0
    parent = args.targets / "reports"
    parent.mkdir(parents=True, exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix=args.mode + "-", dir=parent))
    report = Report(directory)
    report.write("plan.json", work)
    print(f"==> {args.mode}: {len(work['required'])} checks. Evidence: {directory}", flush=True)
    status, reason = "PASS", None
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    try:
        execute(args.source, work, report)
        if args.mode == "affected" and revision(args.source, args.mode, args.base) != rev:
            raise Stopped("ERROR", "baseline or working files changed during verification")
    except Stopped as error:
        status, reason = error.status, str(error)
    except KeyboardInterrupt:
        status, reason = "CANCELLED", "verification interrupted"
    except (Exception, SystemExit) as error:
        status, reason = "ERROR", str(error)
    result = report.finish(work, status, reason)
    if reason:
        print(reason, file=sys.stderr)
    print(f"==> {args.mode} {result} · {directory}/summary.json")
    return {"PASS": 0, "FAIL": 1, "ERROR": 2, "TIMEOUT": 124, "CANCELLED": 130}[result]


if __name__ == "__main__":
    sys.exit(main())
