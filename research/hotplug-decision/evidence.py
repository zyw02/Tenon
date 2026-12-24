"""Verify stored summaries against raw measurements. Uses only the Python stdlib
and the repository's own test helpers. --snapshot also archives a complete run.
"""
import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import re
from engines import summary
from restart import describe, ROOT
from scale import summarize as scales
from concurrent_load import summarize as loads

HERE=Path(__file__).resolve().parent
WORK=ROOT/"target/hotplug-evidence"
CASES=("builtin","linked","static-add","activate","install","native","worker","js","mixed",
       "history-256","history-4096")


def read(folder, name):
    return json.loads((folder/(name+".json")).read_text())


def save(folder, name, value, *, compact=False):
    path=folder/(name+".json")
    path.parent.mkdir(exist_ok=True,parents=True)
    body=json.dumps(value, separators=(",",":") if compact else None,
                    indent=None if compact else 2,allow_nan=False)
    path.write_text(body+"\n")


def archive(folder):
    root = WORK
    for name in (*CASES,"gates","failures"):
        save(folder,"restart/"+name,read(root,"restart/"+name),compact=True)
    for name in ("guest","engines","limits","engine-trials"):
        save(folder,name,read(root,"engine-results/"+name),compact=name in ("guest","engine-trials"))
    for name in ("scale","concurrent"):
        save(folder,name,read(root,name),compact=True)
    for name in ("source-build","serving"):
        save(folder,name,read(root,name))
    builds = read(root,"artifacts")
    if "plain-add" not in builds:
        builds.update(read(root,"added"))
    builds.update(read(root,"guest-artifacts"))
    artifacts = {}
    for name,info in builds.items():
        if isinstance(info,str):
            artifacts[name]=info
            continue
        f=root/"bin"/name
        assert info["sha256"] == sha256(f.read_bytes()).hexdigest(),f
        assert info.get("size", info.get("bytes")) == f.stat().st_size,f
        artifacts[name]={"bytes":f.stat().st_size,"sha256":info["sha256"]}
    save(folder,"builds",artifacts)
    evidence = [s for s in (root/"parity.log").read_text().splitlines()
                if s.startswith(("✔ ", "ℹ ", "PASS ", "RESULT "))]
    assert any(s.startswith("ℹ pass 9") for s in evidence)
    assert any(s.startswith("ℹ fail 0") for s in evidence)
    assert any(s.startswith("PASS 8 libraries x 48 cycles") for s in evidence)
    (folder/"parity.txt").write_text("\n".join(evidence)+"\n")
    suites=(root/"kernel-check.log").read_text()
    assert "FAILED" not in suites and "error:" not in suites
    lines=[s.split(" (")[0].strip() for s in suites.splitlines()
           if s.startswith("test result:") or "Running tests/" in s]
    assert len(lines)==14
    (folder/"tests.txt").write_text("\n".join(lines)+"\n")
    formal_logs=(root/"verus.log",root/"tlc.log",root/"runtime-mutations.log")
    if os.environ.get("HP_INCLUDE_PROOFS") == "1":
        v,t,r=[f.read_text() for f in formal_logs]
        names=re.findall(r"^Parsing file \S+/verification/(\w+)\.tla$",t,re.M)
        states=list(map(int,re.findall(r"^\d+ states generated, (\d+) distinct",t,re.M)))
        assert len(names)==len(states)==t.count("No error has been found")==25
        assert "106 verified, 0 errors" in v and "53 mutations rejected" in v
        assert "Checked all 11 requirements" in r
        defects=[x for x in t.splitlines() if x.startswith("Rejected model mutation:")]
        assert len(defects)==36
        records=[f"{name}  {n}" for name,n in zip(names,states)]
        text=[v.strip(),"","TLC distinct states per model",*records,f"Sum  {sum(states)}",
              *defects,"",r.strip()]
        (folder/"verification.txt").write_text("\n".join(text)+"\n")
    sources=[]
    for area in ("src", "agent/src", "agent/examples", "native/src", "native/sdk/src",
                 "agent/adapters","agent/tests","verification"):
        sources += [p for p in (ROOT/area).rglob("*")
                    if p.suffix in (".rs",".mjs",".py",".cfg",".tla") and "target" not in p.parts]
    sources += [ROOT/d/n for d in (".","agent","native") for n in ("Cargo.toml","Cargo.lock")]
    sources += [p for p in HERE.rglob("*") if p.is_file() and p.suffix in
                (".sh",".py",".mjs",".rs",".toml",".lock",".wit") and "target" not in p.parts]
    paths=sorted(set(p.relative_to(ROOT) for p in sources))
    (folder/"sources.sha256").write_text("".join(
        f"{sha256((ROOT/p).read_bytes()).hexdigest()}  {p}\n" for p in paths))


def groups(items,field):
    output={}
    for method in sorted({r[field] for r in items}):
        tests=[r for r in items if r[field]==method]
        output[method]={k:describe([r[k] for r in tests]) for k,v in tests[0].items()
                        if type(v) in (int,float)}
    return output


def verify(folder):
    assert __debug__, "Run with assertions enabled"
    report={}
    for name in CASES:
        x=read(folder,"restart/"+name)
        n=23 if name in ("js","mixed","history-256","history-4096") else 41
        modes={"stock","fast"} if name in ("linked","static-add") else {"stock","fast","live"}
        assert set(x["data"]) == modes == set(x["summary"]),name
        for mode,rows in x["data"].items():
            assert len(rows)==n
            for k,s in x["summary"][mode].items():
                values=[r[k] if k.endswith("_ms") else r[k.removesuffix("_pss_kib")]["pss_kib"]
                        for r in rows]
                assert describe(values)==s,(name,mode,k)
            for r in rows:
                if mode!="live":
                    assert round(r["exit_ms"]+r["restart_start_ms"],4)==r["ready_ms"]
                if x["probe"]:
                    assert r["through_reply_ms"]==round(r["ready_ms"]+r["probe_ms"],4)
        report[name]=x["summary"]
    held=read(folder,"restart/gates")["rows"]
    assert len(held)==21 and all(r["residual_ms"]==250 for r in held)
    for r in held:
        if r["method"]=="live":
            assert r["new_answer_ms"] < r["old_answer_ms"] <= r["both_done_and_retired_ms"]
        assert r["old_result"]==("interrupted-no-auto-retry" if r["method"]=="hard" else "completed-v1")
    report["gates"]=groups(held,"method")
    fails=read(folder,"restart/failures")
    assert all(v is True for k,v in fails.items() if k!="hot_reject_ms")
    reads=read(folder,"serving")
    assert len(reads)==30
    assert all(r["old_new_request_completed_ms"]<r["ready_ms"] for r in reads if r["name"]=="watch")
    report["serving"]=groups(reads,"name")
    calls=read(folder,"guest")
    for k,rows in calls["samples"].items():
        assert len(rows)==25
        for rule in ("bad_candidate_kept_old","new_completed_before_old",
                     "rollback_recreated_private_state","all_instances_retired"):
            assert calls["checks"][k][rule] is True
        for metric,s in calls["summary"][k].items():
            assert describe([r[metric] for r in rows])==s
    report["guest"]=calls["summary"]
    runs=read(folder,"engine-trials")
    stats=read(folder,"engines")
    assert len(runs)==12 and all(len(rows)==31 for rows in runs.values())
    assert summary(runs,stats["inputs"])==stats["summary"]
    limits=read(folder,"limits")
    assert "component_model" in limits["incompatible_image"]
    for kind in ("interpreter-fuel","aot-fuel","aot-epoch","component-fuel"):
        checks=limits[kind]
        assert checks["blocking_host"]["ms"]>=39
        assert all(checks[x]["state"]=="err" for x in ("growth","thread","trap","compute"))
    build=read(folder,"source-build")
    for k,rows in build["rows"].items():
        assert len({r["digest"] for r in rows})==7
        for metric,s in build["summary"][k].items():
            assert describe([r[metric] for r in rows])==s
    report["source-build"]=build["summary"]
    for name,calc,count in [("scale",scales,7),("concurrent",loads,18)]:
        trial=read(folder,name)
        assert len(trial["data"])==count
        assert all(len(rows)==9 for rows in trial["data"].values())
        assert calc(trial["data"])==trial["summary"]
        report[name]=trial["summary"]
    assert len(re.findall("test result: ok",(folder/"tests.txt").read_text()))==7
    return report


if __name__=="__main__":
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    parser=argparse.ArgumentParser()
    parser.add_argument("--snapshot", action="store_true")
    parser.add_argument("--folder", type=Path, default=HERE/"results")
    args=parser.parse_args()
    if args.snapshot:
        archive(args.folder)
    report=verify(args.folder)
    if args.snapshot:
        save(args.folder,"summary",report)
    else:
        assert report==read(args.folder,"summary")
    print("Verified restart, held tasks, serving, four Agent backends, twelve engine configurations and source builds.")
