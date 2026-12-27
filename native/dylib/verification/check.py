"""Check the executable guards, induction proof, temporal model and counterexamples.

Proof mutations must reach Verus and fail an obligation. Model mutations
must reach a specific unsafe state. A syntax error never counts as detection.
"""
from argparse import ArgumentParser
from hashlib import sha256
import os
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import TemporaryDirectory

LAB = Path(__file__).resolve().parents[1]
ROOT = LAB.parents[1]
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

def run(args, cwd):
    r = subprocess.run(args, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                       text=True, timeout=90)
    return r.returncode, r.stdout

def check(label, file, old, new, directory, action, regex):
    source = directory / file
    pristine = source.read_text()
    assert pristine.count(old) == 1, f"invalid mutation location {label}"
    try:
        source.write_text(pristine.replace(old, new))
        status, output = action()
    finally:
        source.write_text(pristine)
    if status == 0 or not re.search(regex, output):
        raise SystemExit(f"no expected counterexample to {label}\n{output[-3000:]}")
    print(f"rejected {label}", flush=True)
    if label == "allow untracked callback":
        print("counterexample:", " -> ".join(re.findall(r"State \d+: <(\w+)", output)), flush=True)

def verify(mutants: bool):
    verus = Path(os.environ.get("AIOS_VERUS", ROOT/"target/proof-verus/verus-x86-linux/verus")).resolve(strict=True)
    version = subprocess.check_output([verus, "--version"], text=True)
    if "Version: 0.2026.10.04.426d8b0" not in version:
        raise SystemExit("use the same Verus as verification/prove.sh")
    jar = Path(os.environ.get("AIOS_TLA_JAR", ROOT/"target/tla2tools.jar")).resolve(strict=True)
    if sha256(jar.read_bytes()).hexdigest() != "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88":
        raise SystemExit("expected the TLC 1.7.4 jar used by verification/check.sh")
    with TemporaryDirectory(prefix="plugin-dylib-proof-") as tmp:
        lab = Path(tmp)/"native/dylib"
        for file in [VFILE, GATE, NATIVE, TLA, CFG, SWITCH, SWITCH_CFG]:
            (lab/file).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(LAB/file, lab/file)
        def proof():
            return run([verus, "--no-cheating", "--crate-type", "lib", "--triggers-mode", "silent", VFILE], lab)
        def model():
            return run(["java", "-XX:+UseParallelGC", "-Xmx384m", "-jar", jar, "-workers", "1",
                        "-config", "RustUnload.cfg", "RustUnload.tla"], lab/"verification")
        def event_switch():
            return run(["java", "-XX:+UseParallelGC", "-Xmx256m", "-jar", jar, "-workers", "1",
                        "-config", "EventSwitch.cfg", "EventSwitch.tla"], lab/"verification")
        code, result = event_switch()
        if code or "No error has been found" not in result:
            raise SystemExit(result)
        print("event switch:", next(line for line in result.splitlines()
                                    if re.match(r"\d+ states generated,", line)), flush=True)
        if mutants:
            for label, old, new, violation in SWITCH_ERRORS:
                check(label, SWITCH, old, new, lab, event_switch, rf"{violation} is violated")
            print(f"{len(SWITCH_ERRORS)} event switch mutations rejected.", flush=True)
        for action, expected in [(proof, "verified, 0 errors"), (model, "No error has been found")]:
            code, result = action()
            if code or expected not in result:
                raise SystemExit(result)
            print("\n".join(line for line in result.splitlines()
                            if expected in line or re.match(r"\d+ states generated,", line)), flush=True)
        cfg = lab/CFG
        dedicated = cfg.read_text()
        cfg.write_text(dedicated.replace("Shared = FALSE","Shared = TRUE"))
        code, result = model()
        if code or "No error has been found" not in result:
            raise SystemExit(result)
        print("shared actor:", next(line for line in result.splitlines() if re.match(r"\d+ states generated,", line)), flush=True)
        if not mutants:
            return
        check("join shared actor before dropping plugin", TLA, r"~instance /\ ~tls /\ ~joined",
              r"~tls /\ ~joined", lab, model, "JoinedAfterDrop is violated")
        cfg.write_text(dedicated)
        for item in PROOF:
            check(*item, lab, proof, r"verification results:: \d+ verified, [1-9]\d* errors?")
        # Three clients suffice for the negative searches. The positive model
        # above always uses the checked-in five-client bound.
        cfg = lab/CFG
        cfg.write_text(cfg.read_text().replace("Clients = 5","Clients = 3"))
        for *item, violation in MODEL:
            check(*item, lab, model, rf"{violation} is violated")
        print(f"{len(PROOF)} proof and {len(MODEL)+1} model mutations rejected.")

if __name__ == "__main__":
    args = ArgumentParser()
    args.add_argument("--mutations", action="store_true")
    verify(args.parse_args().mutations)
