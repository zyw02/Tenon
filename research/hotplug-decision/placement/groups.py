"""Group replacement in a disposable external plugin host vs direct load."""
import json
import os
import random
from time import sleep
from types import SimpleNamespace

from paired import blocked, model
from group_build import MEMBERS, FOLDER, WORK, digest
from restart import (call, children, describe, echo, follow, instance, mapped, ms, now,
                     open_images, request, snapshot, write)

CAPS = ["tool","guard_tool"]
# Total members stays constant. Width 0 means direct loading in the Agent.
WIDTHS = [0, 1, 2, 4, 8, '1+7']


def chunks(width):
    if width in ("1+7","7+1"):
        pivot = 1 if width=="1+7" else 7
        return [MEMBERS[:pivot], MEMBERS[pivot:]]
    n = width or 1
    return [MEMBERS[i:i+n] for i in range(0,len(MEMBERS),n)]


def configure(h,width):
    groups = chunks(width)
    ids = [g[0] for g in groups]
    h.new = {"driver":"rust","tools":ids,"hooks":ids}
    h.config["profiles"]["native"] = h.new
    h.config["code_update"]["manifest"] = str(h.root/"release.json")
    if not width:
        h.config["native"]["plugins"] = [{"id":i,"capabilities":CAPS} for i in ids]
    else:
        h.config.pop("native")
        h.config["workers"] = [{"id":i,"program":str(FOLDER/"host"),
                                "args":[str(h.root/f"{i}.json")],
                                "capabilities":CAPS, "reload":{"argument":0}} for i in ids]
    write(h.profile,h.config)
    publish(h,width,"v1")


def publish(h,width,version):
    graph = {}
    for i,name in enumerate(MEMBERS):
        file = f"{name}.so"
        source = FOLDER/f"{name}-{version if not i else 'v1'}.so"
        if not i or version=="v1":
            tmp=h.root/"stage"
            os.link(source,tmp)
            tmp.replace(h.root/file)
        graph[file] = []
    if width:
        for group in chunks(width):
            label = group[0]+".json"
            if group[0]=="counter" or version=="v1":
                pairs = [[name, digest(h.root/f"{name}.so")] for name in group]
                write(h.root/"stage",pairs)
                (h.root/"stage").replace(h.root/label)
            graph[label]=[f"{name}.so" for name in group]
    release={"version":1,"files":[{"path":name,"imports":imports,"sha256":digest(h.root/name)}
                                  for name,imports in graph.items()]}
    write(h.root/"pending.json",release)
    (h.root/"pending.json").replace(h.root/"release.json")


def inspect(p, width, n):
    # Prove that the requested number of actual libraries is present.
    processes = children(p) if width else {p.pid}
    expected = [len(group) for group in chunks(width)] if width else [n]
    if width:
        assert not mapped(p)
        if n>8:
            expected.append(expected[0])
    all_images = set()
    counts = []
    for pid in processes:
        handle = SimpleNamespace(pid=pid)
        images = mapped(handle)
        assert images == open_images(handle)
        counts.append(len(images))
        all_images.update((pid,inode) for inode in images)
    assert sorted(counts) == sorted(expected), (counts,expected)
    assert len(all_images)==n
    return all_images


def touch(proc,idx,label):
    session=f"{label}-{idx}"
    result=json.loads(follow(proc,call(proc,session,"touch-"+str(idx),session)))
    assert not result["failed"] and result["data"]["version"]=="v1"
    return result["data"]["calls"]


def run(server,width,fault=False):
    changed_members = len(chunks(width)[0])
    num_groups = len(chunks(width))
    server.entered.clear()
    server.release.clear()
    with instance(server,"native") as h:
        configure(h,width)
        boot,view = h.start()
        p=h.p
        initial=inspect(p,width,len(MEMBERS))
        row={"boot_ms":boot, "ready":snapshot(p)}
        blocked(p,"before")
        echo(p,"native","v1",key="warm")
        for i in range(2,9):
            assert touch(p,i,"warm")==1
        row["active"]=snapshot(p)
        if fault:
            assert width
            (h.root/".simulate-exit").touch()
            publish(h,width,"exit")
            err=request(p,"reload_code",expected_revision=view["revision"],error=True)
            assert err and (h.root/".probe-ran").read_text()=="yes"
            assert request(p,"inspect")==view
            blocked(p,"fault")
            for i in range(2,9):
                assert touch(p,i,"after-rejection")==2
            response=json.loads(follow(p,call(p,"survived","live echo","survivor")))
            assert response=={"failed":False,"data":{"version":"v1","calls":2}}
            assert inspect(p,width,len(MEMBERS))==initial
            return {"failed_candidate_kept_all_8":True}
        old=call(p,"hold","pinned","old")
        try:
            assert server.entered.wait(5)
            publish(h,width,"v2")
            commit, ready=h.live(view)
            row.update(commit_ms=commit,ready_ms=ready)
            overlap=inspect(p,width,8+changed_members)
            assert initial < overlap
            row["overlap"]=snapshot(p)
            echo(p,"native","v2",key="second",session="other")
            blocked(p,"after")
            assert not server.release.is_set()
        finally:
            server.release.set()
        result=json.loads(follow(p,old))
        assert result=={"failed":False,"data":{"version":"v1","calls":2}},result
        t=now()
        while ms(t)<6000:
            if width and len(children(p))==num_groups:
                break
            if not width and len(mapped(p))==8 and mapped(p)==open_images(p):
                break
            sleep(.001)
        current=inspect(p,width,8)
        assert len(current-initial)==changed_members
        assert current<=overlap
        row["settled"]=snapshot(p)
        changed=[]
        for i in range(2,9):
            calls=touch(p,i,"after")
            assert calls in (1,2)
            if calls==1:
                changed.append(i)
        assert changed==list(range(2,changed_members+1)),changed
        row["unchanged_counters_reset"]=len(changed)
        row["reloaded_images"]=len(current-initial)
        h.stop()
        assert not list(h.cache.iterdir())
        return row


def summarize(data):
    report={}
    for name,rows in data.items():
        report[name]={k:describe([r[k] for r in rows])
                      for k in ("boot_ms","commit_ms","ready_ms","unchanged_counters_reset","reloaded_images")}
        for phase in ("ready","active","overlap","settled"):
            for key in ("pss_kib","threads","children"):
                report[name][phase+"_"+key]=describe([r[phase][key] for r in rows])
    return report


def main():
    assert __debug__
    n=int(os.environ.get("PL_ROUNDS","21"))
    rng=random.Random(132584)
    order=WIDTHS[:]
    data={str(w):[] for w in order}
    with model() as server:
        checks={str(w):run(server,w,True) for w in order if w}
        for i in range(n+1):
            rng.shuffle(order)
            for w in order:
                row=run(server,w)
                if i:
                    data[str(w)].append(row)
            print("round",i,flush=True)
    stats=summarize(data)
    report={"n":n,"checks":checks,"summary":stats,"data":data,
            "artifacts":{f.name:digest(f) for f in sorted(FOLDER.iterdir())}}
    out=WORK/("groups.json" if n==21 else "groups-smoke.json")
    out.write_text(json.dumps(report,separators=(",",":"))+"\n")
    for name,details in stats.items():
        print(name,{k:v["p50"] for k,v in details.items()})


def reverse_control():
    # Keep the same two group sizes. Now the change lands in the larger group.
    with model() as server:
        run(server,"7+1")
        rows={"7+1":[run(server,"7+1") for _ in range(21)]}
    record={"data":rows,"summary":summarize(rows)}
    (WORK/"reverse.json").write_text(json.dumps(record,separators=(",",":"))+"\n")
    print("Reverse control", {k:v["p50"] for k,v in record["summary"]["7+1"].items()})


if __name__=="__main__":
    main()
    reverse_control()
