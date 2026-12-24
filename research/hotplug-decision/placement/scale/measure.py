"""32 trusted, stateless libraries x four tools on the actual AIOS Agent."""
from pathlib import Path
import json
import os
import random
import sys
from types import SimpleNamespace
from time import sleep

from build import HERE, WORK, OUT, IDS, digest
sys.path.insert(0, str(HERE.parent))
from paired import model
from restart import (instance, write, call, follow, request, children, mapped, open_images,
                     now, ms, describe)

# Width and simultaneous active plugin limit per process.
CASES = {
    "one_eager":[(32,32)],
    "two_eager":[(1,1),(31,31)],
    "per_plugin":[(1,1)]*32,
    "one_limited":[(32,4)],
    "two_limited":[(1,1),(31,3)]
}
CLI = WORK/"size-build/release/aios-agent"
REPEATS=11


def plans(case):
    i=0
    for n,limit in CASES[case]:
        yield IDS[i:i+n],limit
        i+=n
    assert i==len(IDS)


def publish(h,case,version):
    graph={}
    for i,name in enumerate(IDS):
        file=f"{name}.so"
        if i==0 or version=="v1":
            src=OUT/f"{name}-{version if not i else 'v1'}.so"
            os.link(src,h.root/"stage")
            (h.root/"stage").replace(h.root/file)
        graph[file]=[]
    for members,limit in plans(case):
        cfg=f"{members[0]}.json"
        graph[cfg]=[f"{m}.so" for m in members]
        if version=="v1" or members[0]==IDS[0]:
            entries=[[m,digest(h.root/f"{m}.so"),1+4*IDS.index(m)] for m in members]
            write(h.root/"stage",[limit,entries])
            (h.root/"stage").replace(h.root/cfg)
    write(h.root/"stage",{"version":1,"files":[{"path":p,"imports":imports,"sha256":digest(h.root/p)}
                                              for p,imports in graph.items()]})
    (h.root/"stage").replace(h.root/"release.json")


def config(h,case):
    h.bin=CLI
    roots=[g[0] for g,_ in plans(case)]
    h.config.pop("native")
    h.config["workers"]=[{"id":name,"program":str(OUT/"host"),"args":[str(h.root/f"{name}.json")],
        "reload":{"argument":0},"capabilities":["tool"]} for name in roots]
    h.config["profiles"]["native"]={"driver":"rust","tools":roots}
    h.config["code_update"]["manifest"]=str(h.root/"release.json")
    write(h.profile,h.config)
    publish(h,case,"v1")


def point(p,counts):
    assert not mapped(p) and not open_images(p)
    kids=children(p)
    images=[]
    row={"children":len(kids),"worker_kib":0,"worker_threads":0}
    for pid in [p.pid,*sorted(kids)]:
        proc=SimpleNamespace(pid=pid)
        if pid!=p.pid:
            assert not children(proc)
            live=mapped(proc)
            assert live==open_images(proc)
            images.append(len(live))
        path=Path("/proc")/str(pid)
        mem=int(next(s for s in (path/"smaps_rollup").read_text().splitlines() if s.startswith("Pss:")).split()[1])
        threads=int(next(s for s in (path/"status").read_text().splitlines() if s.startswith("Threads:")).split()[1])
        if pid==p.pid:
            row.update(agent_kib=mem,agent_threads=threads)
        else:
            row["worker_kib"]+=mem
            row["worker_threads"]+=threads
    assert sorted(images)==sorted(counts),(images,counts)
    assert kids==children(p)
    row.update(images=sum(images),total_kib=row["worker_kib"]+row["agent_kib"])
    return row


def verify_tool(p,i,text,version,ticket):
    result=json.loads(follow(p,ticket))
    output=[text.upper(),text[::-1],str(len(text)),text.lower()][(i-1)%4]
    assert result=={"failed":False,"data":{"plugin":IDS[(i-1)//4],"version":version,
        "tool":"echo" if i==1 else f"echo{i}","output":output}},result


def invoke(p,i,tag,version="v1"):
    text="live echo" if i==1 else f"touch-{i}"
    label=f"{tag}-{i}"
    verify_tool(p,i,text,version,call(p,label,text,label))


def wait_for(p,count):
    start=now()
    while len(children(p))!=count:
        assert ms(start)<6000
        sleep(.002)


def trial(server,case):
    server.entered.clear()
    server.release.clear()
    limits=[limit for n,limit in CASES[case]]
    startup=[n if n==limit else 0 for n,limit in CASES[case]]
    with instance(server,"native") as h:
        config(h,case)
        boot,view=h.start()
        p=h.p
        first=children(p)
        row={"boot_ms":boot,"ready":point(p,startup)}
        began=now()
        for i in range(1,129):
            invoke(p,i,"sweep")
            assert first==children(p)
            if case.endswith("limited"):
                loaded=sum(len(mapped(SimpleNamespace(pid=pid))) for pid in first)
                assert loaded==min((i-1)//4+1,4), (i,loaded)
        row.update(sweep_ms=ms(began),verified_tools=128,active=point(p,limits))
        held=call(p,"held","pinned","held")
        try:
            assert server.entered.wait(5)
            publish(h,case,"v2")
            _,ready=h.live(view)
            assert first<children(p)
            row["update_ms"]=ready
            row["overlap"]=point(p,limits+[max(1,startup[0])])
            # Use every available slot in the changed group during handover.
            invoke(p,1,"new","v2")
            for j in range(1,4):
                invoke(p,1+4*j,"new")
            row["full_overlap"]=point(p,limits+[limits[0]])
            assert not server.release.is_set()
        finally:
            server.release.set()
        verify_tool(p,1,"pinned","v1",held)
        wait_for(p,len(limits))
        assert len(first-children(p))==1
        invoke(p,1,"later","v2")
        row["after"]=point(p,limits)
        request(p,"assemble",expected_revision=view["revision"]+1,layout={"driver":"rust","tools":[]})
        wait_for(p,0)
        row["off"]=point(p,[])
        h.stop()
        assert not list(h.cache.iterdir())
        return row


def summary(rows):
    return {case:{**{k:describe([r[k] for r in data]) for k in ("boot_ms","sweep_ms","update_ms")},
        **{phase:{k:describe([r[phase][k] for r in data]) for k in data[0][phase]}
            for phase in ("ready","active","overlap","full_overlap","after","off")}}
        for case,data in rows.items()}


def verify(data):
    assert len(data["pins"])==32 and set(data["runs"])==set(CASES)
    assert data["summary"]==summary(data["runs"])
    for case,series in data["runs"].items():
        assert len(series)==REPEATS
        limits=[n for _,n in CASES[case]]
        startup=[n if n==limit else 0 for n,limit in CASES[case]]
        for row in series:
            assert row["verified_tools"]==128
            for label,expected in [("ready",startup),("active",limits),
                                  ("overlap",limits+[max(startup[0],1)]),
                                  ("full_overlap",limits+[limits[0]]),("after",limits),("off",[])]:
                state=row[label]
                assert state["children"]==len(expected) and state["images"]==sum(expected)
                assert state["total_kib"]==state["agent_kib"]+state["worker_kib"]
                assert state["worker_threads"]==sum(expected)+len(expected),state


def main():
    if not __debug__:
        raise RuntimeError("Assertions required")
    if len(sys.argv)==2 and sys.argv[1]=="verify":
        verify(json.loads((HERE.parent/"results/scale.json").read_text()))
        print("Verified all 32-plugin layouts, per-phase process counts, library counts and summaries.")
        return
    if len(sys.argv)>1:
        with model() as s:
            for case in sys.argv[1:]:
                print(case,trial(s,case),flush=True)
        return
    runs={case:[] for case in CASES}
    rng=random.Random(213237)
    order=list(CASES)
    with model() as server:
        for iteration in range(REPEATS+1):
            rng.shuffle(order)
            for case in order:
                row=trial(server,case)
                if iteration:
                    runs[case].append(row)
                print(iteration,case,row["active"]["total_kib"],row["full_overlap"]["total_kib"],
                      row["update_ms"],row["sweep_ms"],flush=True)
    data={"runs":runs,"summary":summary(runs),"agent":digest(CLI),"host":digest(OUT/"host"),
          "pins":json.loads((OUT/"allowed.json").read_text())}
    verify(data)
    (WORK/"scale.json").write_text(json.dumps(data,separators=(",",":"))+"\n")


if __name__=="__main__":
    main()
