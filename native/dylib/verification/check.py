"""Check the executable guards, induction proof, temporal model and counterexamples.

Proof mutations must reach Verus and fail an obligation. Model mutations
must reach a specific unsafe state. A syntax error never counts as detection.
"""
from argparse import ArgumentParser
import os
from pathlib import Path
import re
import shutil
import sys
from tempfile import TemporaryDirectory

LAB = Path(__file__).resolve().parents[1]
ROOT = LAB.parents[1]
sys.path.insert(0, str(ROOT / "verification"))
from evidence import Report, slug
from model_mutations import validate_jar

VFILE = "verification/unload.rs"
GATE = "src/gate.rs"
TLA = "verification/RustUnload.tla"
CFG = "verification/RustUnload.cfg"
SWITCH = "verification/EventSwitch.tla"
SWITCH_CFG = "verification/EventSwitch.cfg"
NATIVE = "../shared/unload.rs"

PROOF = [
    ("trust TLS on a shared worker", GATE, "    !shared || (!tls && !callbacks)\n}", "    !shared || !callbacks\n}"),
    ("trust exit callbacks on a shared worker", GATE, "    !shared || (!tls && !callbacks)\n}", "    !shared || !tls\n}"),
    ("miss a suspended future", GATE, " && futures == 0 && hooks == 0 && jobs == 0 && instances == 0\n}",
     " && hooks == 0 && jobs == 0 && instances == 0\n}"),
    ("allow a retained callback", GATE, " && hooks == 0 && jobs == 0 && instances == 0\n}",
     " && jobs == 0 && instances == 0\n}"),
    ("issue after deadline", GATE, "&& empty && in_time\n}", "&& empty\n}"),
    ("skip owner join", GATE, "may_close(leases, joined, stopped)", "may_close(leases, true, stopped)"),
    ("ignore remaining code leases", GATE, "may_close(leases, joined, stopped)", "may_close(1, joined, stopped)"),
    ("treat absent evidence as absence", NATIVE, "matches!(mapped, Some(false))", "!matches!(mapped, Some(true))"),
    ("forget a cancelled future", VFILE, "Step::CallerGone => s,", "Step::CallerGone => State{futures:0,..s},"),
    ("issue with outstanding task TLS", VFILE, "&& clear(s) && s.job_tls == 0 =>", "&& clear(s) =>"),
    ("skip owner TLS", VFILE, "Step::Join if !s.owner_tls", "Step::Join if s.stopped"),
    ("stall draining", VFILE, "if s.queue>0 {Step::Begin}", "if s.queue>0 {Step::CallerGone}"),
]

MODEL = [
    ("allow untracked callback", CFG, "AllowEscape = FALSE", "AllowEscape = TRUE", "NoDangling"),
    ("reopen old admission", TLA, r'~published /\ calls[i] = "new"', r'~sealed /\ calls[i] = "new"', "NoReadmission"),
    ("drop cancelled Future too soon", TLA, r"    /\ sealed /\ Drained", r"    /\ sealed /\ Detached", "NoEarlyDrop"),
    ("skip task TLS", TLA, r'job = "done" /\ hooks', r'job = "exited" /\ hooks', "NoEarlyDrop"),
    ("skip owner TLS", TLA, r"~tls /\ ~joined", r"~joined", "JoinedAfterDrop"),
    ("retry close", TLA, r'status = "wait" /\ sealed', r'~Finished /\ sealed', "OneClose"),
    ("unconfirmed close", TLA, "IF certified' THEN", "IF ok THEN", "Evidence"),
    ("accept late acknowledgement", TLA, r'status = "closing"' + "\n", r'attempts = 1 /\ status # "released"' + "\n", "Sticky"),
]

SWITCH_ERRORS = [
    ("publish a service without switching its listener", "service' = 2 /\\ listener' = 2",
     "service' = 2 /\\ listener' = 1", "SingleRevision"),
    ("publish a failed candidate", """phase' = "failed"
  /\\ UNCHANGED <<service,listener,mapped,job>>""",
     """phase' = "failed"
  /\\ service'=2 /\\ listener'=2 /\\ UNCHANGED <<mapped,job>>""", "Fallback"),
    ("unmap during a continuation", "~InUse(v)", "TRUE", "Pinned"),
    ("finish an old call with the latest result", "![i].reply = job[i].owner", "![i].reply = service", "SameReply"),
    ("permit a repeated continuation", 'job[i].stage = "hook" /\\ job[i].executions = 0',
     'job[i].stage \\in {"hook","next"} /\\ job[i].executions <= 1', "Once"),
    ("execute after a veto", '![i].stage = "denied"', '![i].stage = "denied", ![i].executions = 1', "Refusal"),
    ("fix the receive policy from a rejected batch", r"       /\ UNCHANGED catalog" + "\n",
     r'''       /\ catalog' = IF optedIn /\ ~complete /\ catalog.shape = shape
                                /\ catalog.receive = Unknown /\ receive # Unknown
                            THEN [catalog EXCEPT !.receive = receive] ELSE catalog''' + "\n",
     "RejectedKeepsCatalog"),
]

SHARED = ("join shared actor before dropping plugin", TLA, r"~instance /\ ~tls /\ ~joined",
          r"~tls /\ ~joined", "JoinedAfterDrop")
BASELINES = ("dylib.EventSwitch", "dylib.proof", "dylib.RustUnload", "dylib.RustUnload.shared")


def cases():
    for label, old, new, violation in SWITCH_ERRORS:
        yield BASELINES[0], (label, SWITCH, old, new, violation)
    yield BASELINES[3], SHARED
    for row in PROOF:
        yield BASELINES[1], (*row, None)
    for row in MODEL:
        yield BASELINES[2], row


def verify(mutants: bool, selected=None, report=None):
    report = report or Report()
    verus = Path(os.environ.get("AIOS_VERUS", ROOT/"target/proof-verus/verus-x86-linux/verus")).resolve(strict=True)
    report.run("dylib.version", [verus, "--version"], kind="success",
               expected=r"^\s*Version: 0\.2026\.10\.04\.426d8b0\s*$", phase="setup")
    jar = Path(os.environ.get("AIOS_TLA_JAR", ROOT/"target/tla2tools.jar"))

    def enabled(key):
        return selected is None or key in selected

    if any(enabled(key) for key in BASELINES if key != "dylib.proof"):
        jar = jar.resolve(strict=True)
        validate_jar(jar)
    with TemporaryDirectory(prefix="plugin-dylib-proof-") as tmp:
        lab = Path(tmp)/"native/dylib"
        for file in [VFILE, GATE, NATIVE, TLA, CFG, SWITCH, SWITCH_CFG]:
            (lab/file).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(LAB/file, lab/file)

        def run(group, key, mutation=False, violation=None):
            if group == "dylib.proof":
                return report.run(key, [verus, "--no-cheating", "--crate-type", "lib",
                                        "--triggers-mode", "silent", VFILE],
                                  cwd=lab, timeout=90, kind="verus", mutation=mutation)
            switch = group == "dylib.EventSwitch"
            model = "EventSwitch" if switch else "RustUnload"
            return report.run(key, ["java", "-XX:+UseParallelGC", "-Xmx256m" if switch else "-Xmx384m",
                                    "-jar", jar, "-workers", "1", "-config", model+".cfg", model+".tla"],
                              cwd=lab/"verification", timeout=90, kind="tlc",
                              mutation=mutation, expected=f"{violation} is violated" if violation else None)

        cfg = lab / CFG
        dedicated = cfg.read_text()
        if dedicated.count("Shared = FALSE") != 1 or dedicated.count("Clients = 5") != 1:
            raise SystemExit("unexpected RustUnload baseline bounds")
        shared = dedicated.replace("Shared = FALSE", "Shared = TRUE")
        counts = {group: 0 for group in BASELINES}

        def reject(group):
            for parent, (label, file, old, new, violation) in cases():
                key = parent + "." + slug(label)
                if group != parent or not enabled(key):
                    continue
                source = lab / file
                pristine = source.read_text()
                if pristine.count(old) != 1:
                    raise SystemExit(f"invalid mutation location {label}")
                try:
                    source.write_text(pristine.replace(old, new))
                    output = run(group, key, True, violation)
                finally:
                    source.write_text(pristine)
                counts[group] += 1
                print(f"rejected {label}", flush=True)
                if label == "allow untracked callback":
                    print("counterexample:", " -> ".join(re.findall(r"State \d+: <(\w+)", output)), flush=True)

        switch, proof, model, actor = BASELINES
        for group in BASELINES:
            if not enabled(group):
                continue
            if group == actor:
                cfg.write_text(shared)
            result = run(group, group)
            if group in (switch, actor):
                print("event switch:" if group == switch else "shared actor:",
                      next(line for line in result.splitlines() if re.match(r"\d+ states generated,", line)),
                      flush=True)
            else:
                print("\n".join(line for line in result.splitlines()
                                if "verified, 0 errors" in line or "No error has been found" in line
                                or re.match(r"\d+ states generated,", line)), flush=True)
            if group == switch and mutants:
                reject(switch)
                print(f"{counts[switch]} event switch mutations rejected.", flush=True)
        if mutants:
            if enabled(actor):
                reject(actor)
            cfg.write_text(dedicated)
            if enabled(proof):
                reject(proof)
            if enabled(model):
                # Only the negative searches use the smaller bound.
                cfg.write_text(dedicated.replace("Clients = 5", "Clients = 3"))
                reject(model)
            print(f"{counts[proof]} proof and {counts[model]+counts[actor]} model mutations rejected.")


if __name__ == "__main__":
    args = ArgumentParser()
    args.add_argument("--mutations", action="store_true")
    verify(args.parse_args().mutations)
