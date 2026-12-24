"""Concurrent JSON execution by independent live instances, with sampled PSS."""
from pathlib import Path
import json
import os
import random
import subprocess
import tempfile
from statistics import median

from engines import receive, process_stats, ask
from scale import CASES, WORK, ENGINES, build

POLICIES={"native":("native",None), "native-2":("native",2), "native-4":("native",4),
          "native-8":("native",8), "worker":("worker",None), "cached":("cached",None)}


def run(base,kind,n):
    mode,limit=POLICIES[kind]
    env=dict(os.environ)
    for key in ("GLIBC_TUNABLES", "MALLOC_ARENA_MAX"):
        env.pop(key,None)
    if limit:
        env["GLIBC_TUNABLES"]=f"glibc.malloc.arena_max={limit}"
    with subprocess.Popen([base/mode,CASES[mode],str(n)],env=env,cwd=ENGINES,text=True,
                          stdin=subprocess.PIPE,stdout=subprocess.PIPE) as p:
        ns=int(receive(p))
        state=process_stats(p)
        p50,p95,max_ns=map(int,ask(p,"ok").split())
        p.stdin.close()
        assert p.wait(timeout=8)==0
    assert state["children"]==(n if mode=="worker" else 0)
    return {"qps":round(n*64*1e9/ns,2),"p50_us":p50/1000, "p95_us":p95/1000,
            "max_us":max_ns/1000,"pss_kib":state["pss"],"threads":state["threads"]}


def summarize(data):
    return {k:{metric:median([trial[metric] for trial in rows]) for metric in rows[0]}
            for k,rows in data.items()}


def main():
    os.environ["HP_DIGESTS"]=str(ENGINES/"pinned.txt")
    tests=[(mode,n) for n in (1,4,16) for mode in POLICIES]
    data={f"{name}/{n}":[] for name,n in tests}
    rng=random.Random(12013)
    with tempfile.TemporaryDirectory(dir=WORK/"tmp",prefix="parallel-") as directory:
        folder=Path(directory)
        build(folder,"concurrent.rs",("native","worker","cached"))
        for i in range(10):
            rng.shuffle(tests)
            for name,n in tests:
                result=run(folder,name,n)
                if i:
                    data[f"{name}/{n}"].append(result)
            print("Round",i,flush=True)
    summary=summarize(data)
    (WORK/"concurrent.json").write_text(json.dumps({"data":data,"summary":summary},indent=2)+"\n")
    for name,row in summary.items():
        print(name,row)


if __name__=="__main__":
    main()
