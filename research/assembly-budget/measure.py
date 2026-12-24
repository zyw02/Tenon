"""Measure cold-process time, resident memory and checked calls in one run.

Input and output validation are outside the per-call clock. Tool lookup for a
given batch is also outside the clock. Service admission, dispatch, IPC, guest
copying, checksum and response are inside. All paths use the same Rust kernel.
"""
import argparse
import csv
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import random
import select
from statistics import median
import subprocess
from time import perf_counter_ns

EXEC = {"bare":"bare","rust-empty":"dynamic","rust-lib":"dynamic","worker-empty":"worker",
        "rust":"worker","node":"worker","wasmi":"interpreter","wasmtime":"aot",
        "wasmi-thread":"interpreter","wasmtime-thread":"aot"}
EMPTY = {"bare","rust-empty","worker-empty"}

def read(child):
    if not select.select([child.stdout],[],[],12)[0]:
        raise RuntimeError("host did not reply")
    result=child.stdout.readline().decode().strip()
    if not result:
        raise RuntimeError(f"unexpected host exit {child.poll()}")
    return result

def descendants(pid):
    pids=[pid]
    for p in pids:
        for task in Path("/proc",str(p),"task").iterdir():
            try:
                subs=(task/"children").read_text().split()
            except FileNotFoundError:
                continue
            for sub in map(int,subs):
                if sub not in pids:
                    pids.append(sub)
    return pids

def memory(pid):
    m=Path("/proc",str(pid),"smaps_rollup").read_text()
    return {k:int(v.split()[0]) for line in m.splitlines() if line.startswith(("Rss:","Pss:"))
            for k,v in [line.split(":",1)]}

def snapshot(p):
    mem=[memory(i) for i in descendants(p.pid)]
    return {"pss":sum(m["Pss"] for m in mem),"rss":sum(m["Rss"] for m in mem),
            "child_pss":sum(m["Pss"] for m in mem[1:]),"children":len(mem)-1}

def once(folder,name,env):
    args=[str(folder/EXEC[name]),"bare" if name in EMPTY else name]
    # Supply the shared Rust runtime only to the dynamic host.
    run_env=env if EXEC[name]=="dynamic" else dict(os.environ)
    begin=perf_counter_ns()
    p=subprocess.Popen(args,cwd=folder,env=run_env,stdin=subprocess.PIPE,stdout=subprocess.PIPE)
    try:
        assert read(p)=="ready"
        elapsed=perf_counter_ns()-begin
        row={"name":name,"start_us":elapsed/1000}
        for key,value in snapshot(p).items():
            row["ready_"+key]=value
        assert row["ready_children"]==(1 if name in ("rust","node") else 0)
        if name not in EMPTY:
            for section,count in (("warm",256),("small",1024),("large",128)):
                p.stdin.write(section.encode()+b"\n")
                p.stdin.flush()
                n,p50,p95=map(int,read(p).split())
                assert n==count and 0<=p50<=p95
                if section!="warm":
                    row[section+"_p50_ns"]=p50
                    row[section+"_p95_ns"]=p95
                if section=="warm":
                    for key,value in snapshot(p).items():
                        row["warm_"+key]=value
            for key,value in snapshot(p).items():
                row["end_"+key]=value
        p.stdin.write(b"end\n")
        p.stdin.flush()
        assert p.wait(timeout=12)==0
        return row
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
        p.stdin.close()
        p.stdout.close()

def summarise(rows):
    report={}
    for mode in dict.fromkeys(r["name"] for r in rows):
        selected=[r for r in rows if r["name"]==mode]
        report[mode]={"trials":len(selected)}
        for field in selected[0]:
            if field=="name":
                continue
            values=sorted(r[field] for r in selected)
            report[mode][field]={"median":median(values),"p95":values[math.ceil(len(values)*.95)-1],
                                 "min":values[0],"max":values[-1]}
    return report

def main():
    if not __debug__:
        raise RuntimeError("enable Python assertions")
    ap=argparse.ArgumentParser()
    ap.add_argument("folder",type=Path)
    ap.add_argument("--trials",type=int,default=51)
    ap.add_argument("--cases",nargs="+",choices=EXEC,default=list(EXEC))
    opts=ap.parse_args()
    if opts.trials < 1 or len(opts.cases) != len(set(opts.cases)):
        ap.error("positive trial count and unique cases required")
    folder=opts.folder.resolve(strict=True)
    target=Path(subprocess.check_output(["rustc","--print","target-libdir"],text=True).strip())
    std,=target.glob("libstd-*.so")
    node=Path(os.environ["AB_NODE"]).resolve(strict=True)
    env=dict(os.environ,LD_LIBRARY_PATH=f"{folder}:{target}")
    files=[folder/name for name in set(EXEC.values())|{"libplugin_abi.so","hash.so","hash-child",
           "child.js","hash.wasm","hash.cwasm"}]+[std,node]
    artifact={}
    for file in files:
        if file.is_file():
            with file.open("rb") as stream:
                sha=hashlib.file_digest(stream,"sha256").hexdigest()
            artifact[file.name]={"bytes":file.stat().st_size,"sha256":sha}
    metadata={"rustc":subprocess.check_output(["rustc","-V"],text=True).strip(),
              "node":subprocess.check_output([node,"--version"],text=True).strip(),
              "tsc":subprocess.check_output([node,os.environ["AB_TSC"],"--version"],text=True).strip(),
              "platform":platform.platform(),"cpus":len(os.sched_getaffinity(0)),
              "artifacts":artifact}
    order=list(opts.cases)
    randomize=random.Random(4352817)
    for name in order:
        once(folder,name,env) # warm filesystem, no warmed process is reused
    rows=[]
    for i in range(opts.trials):
        randomize.shuffle(order)
        for name in order:
            rows.append(once(folder,name,env))
    report=summarise(rows)
    (folder/"summary.json").write_text(json.dumps(dict(meta=metadata,stats=report),sort_keys=True,indent=2)+"\n")
    with (folder/"trials.csv").open("w") as f:
        cols=["name"]+sorted(set().union(*(set(row) for row in rows))-{"name"})
        writer=csv.DictWriter(f,fieldnames=cols)
        writer.writeheader()
        writer.writerows(rows)
    for name,m in sorted(report.items()):
        print(name,m["trials"],*(m.get(field,{}).get("median","-") for field in
            ("start_us","ready_pss","ready_rss","warm_pss","warm_child_pss","small_p50_ns","small_p95_ns","large_p50_ns","large_p95_ns")))
if __name__=="__main__":
    main()
