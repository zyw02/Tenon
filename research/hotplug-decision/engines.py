"""No external data: all inputs and oracle answers are generated here."""
import argparse
from contextlib import contextmanager
from pathlib import Path
from statistics import median
import json
import math
import platform
import random
import select
import subprocess

MASK = 2**64-1
PROGRAMS = ("linked", "direct", "native", "worker", "interpreter-fuel", "interpreter-plain",
            "jit-fuel", "aot-fuel", "aot-plain", "aot-epoch", "aot-tight", "component-fuel")


def observe(x):
    z = (x*2654435761) & 0xffffffff
    return ((z << 5 | z >> 27) & 0xffffffff) ^ 7919


def inputs(folder):
    cases = []
    def create(name, kind, blob, seed, expected):
        i = len(cases)
        message = bytes([kind]) + seed.to_bytes(4,"little") + blob
        (folder / f"in-{i}").write_bytes(message)
        cases.append(dict(name=name, index=i, nbytes=len(message), expected=expected))
    data = random.Random(88).randbytes(262144)
    create("scalar",0,b"",1,observe(1))
    for n in (4096,65536,262144):
        create(f"readends-{n}",1,data[:n],1,n ^ data[0] ^ (data[n-1] << 32))
    fold = 4711
    for byte in data[:65536]:
        x = (fold + byte) & MASK
        fold = (((x << 11) | (x >> 53)) * 0x9e3779b185ebca87) & MASK
    create("hash-64k",2,data[:65536],4711,fold)
    for n in (64,768):
        records = [dict(allow=i%3!=0, latency=i%110, score=i*13%171, name=f"t-{i:04}")
                   for i in range(n)]
        encoded = json.dumps(records,separators=(",",":")).encode()
        create(f"json-{n}",3,encoded,0,
               sum(row["score"] for row in records if row["allow"] and row["latency"]<=70))
    for n in (1,1024):
        expected = sum(map(observe,range(n)))
        create(f"imports-{n}",4,b"",n,expected)
        if n==1024:
            block = b"".join(observe(x).to_bytes(4,"little") for x in range(n))
            create(f"batch-{n}",5,block,0,expected)
    return cases


def process_stats(p):
    base=Path(f"/proc/{p.pid}")
    ids={p.pid}
    for f in (base/"task").glob("*/children"):
        try:
            ids.update(map(int,f.read_text().split()))
        except FileNotFoundError:
            pass
    totals=dict(pss=0,rss=0,virtual=0,threads=0,children=len(ids)-1)
    for pid in ids:
        proc=Path(f"/proc/{pid}")
        totals["threads"]+=len(list((proc/"task").iterdir()))
        for line in (proc/"smaps_rollup").read_text().splitlines():
            if line.startswith(("Rss:", "Pss:")):
                totals[line.split(":")[0].lower()]+=int(line.split()[1])
        totals["virtual"]+=next(int(line.split()[1]) for line in (proc/"status").read_text().splitlines()
                                if line.startswith("VmSize:"))
    return totals


def receive(p):
    if not select.select([p.stdout],[],[],30)[0]:
        raise TimeoutError(p.args[0])
    line = p.stdout.readline()
    if not line:
        raise RuntimeError(f"{p.args} exited {p.poll()}")
    return line.strip()


def ask(p, cmd):
    p.stdin.write(cmd+"\n")
    p.stdin.flush()
    return receive(p)


@contextmanager
def host(folder, name):
    kind, _, policy = name.partition("-")
    with subprocess.Popen([folder/kind,policy or "plain"], text=True, cwd=folder,
                          stdin=subprocess.PIPE,stdout=subprocess.PIPE) as p:
        try:
            assert receive(p)=="ready"
            yield p
        finally:
            p.stdin.close()
            try:
                p.wait(timeout=4)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
    assert p.returncode==0, (name,p.returncode)


def elapsed(p, case, count):
    value=ask(p, f"call {case['index']} {count}")
    ns, result=map(int, value.split())
    assert result==((case["expected"]*count) & MASK), (case,result)
    return ns/count


def sample(folder, name, cases, order, budget_ns):
    with host(folder,name) as p:
        before=process_stats(p)
        start, result=map(int,ask(p,"start").split())
        assert result == observe(1)
        ready=process_stats(p)
        calls={}
        for ix in order:
            case=cases[ix]
            warm = elapsed(p,case,3)
            n=max(1,min(1000000,round(budget_ns/max(warm,1))))
            measured=elapsed(p,case,n)
            calls[case["name"]]=dict(avg_ns=round(measured,3),repetitions=n)
        used=process_stats(p)
        stop=int(ask(p, "stop"))
        after=process_stats(p)
        assert after["children"]==0
        return dict(before=before,ready=ready,used=used,after=after,load_us=start/1000,
                    stop_us=stop/1000,calls=calls)


def stats(data):
    s=sorted(data)
    return {"p50":round(median(s),3),"p95":round(s[math.ceil(.95*len(s))-1],3)}


def summary(rows,cases):
    return {name:{phase:{field:median(r[phase][field] for r in tests) for field in tests[0][phase]}
                  for phase in ("before","ready","used","after")} |
            {what:stats([r[what] for r in tests]) for what in ("load_us","stop_us")} |
            {"calls_ns":{c["name"]:stats([r["calls"][c["name"]]["avg_ns"] for r in tests]) for c in cases}}
            for name,tests in rows.items()}


def check_limits(folder):
    output={}
    with host(folder,"aot-fuel") as p:
        failure = ask(p,"mismatch")
        assert "component_model" in failure, failure
        output["incompatible_image"] = failure
        assert int(ask(p,"start").split()[1])==observe(1)
        ask(p,"stop")
    for name in ("interpreter-fuel","aot-fuel","aot-epoch","component-fuel"):
        checks={}
        for kind,key in [(6,"blocking_host"),(7,"compute"),(8,"trap"),(9,"fs_unavailable"),
                         (10,"thread"),(11,"growth"),(12,"command_unavailable")]:
            with host(folder,name) as p:
                ask(p,"start")
                ns,state,value=ask(p,f"test {kind}").split(" ",2)
                if kind==6:
                    assert int(ns)>=39_000_000
                elif kind in (7,8,10,11):
                    assert state=="err",(name,key,state,value)
                else:
                    assert (state,value)==("ok","1"),(name,key,state,value)
                checks[key]=dict(ms=round(int(ns)/1e6,4),state=state,detail=value[:320])
                ask(p,"stop")
        output[name]=checks
    return output


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("--folder",type=Path,required=True)
    parser.add_argument("--out",type=Path,required=True)
    parser.add_argument("--rounds",type=int,default=15)
    parser.add_argument("--ms",type=int,default=8)
    parser.add_argument("--only",nargs="+",choices=PROGRAMS,default=PROGRAMS)
    parser.add_argument("--skip-check",action="store_true")
    args=parser.parse_args()
    folder=args.folder.resolve(strict=True)
    args.out.mkdir(exist_ok=True,parents=True)
    cases=inputs(folder)
    rng=random.Random(234)
    rows={name:[] for name in args.only}
    if not args.skip_check:
        limits=check_limits(folder)
        (args.out/"limits.json").write_text(json.dumps(limits,indent=2)+"\n")
    for r in range(args.rounds+1):
        programs=list(args.only)
        rng.shuffle(programs)
        order=list(range(len(cases)))
        rng.shuffle(order)
        for name in programs:
            trial=sample(folder,name,cases,order,args.ms*1000000)
            if r:
                rows[name].append(trial)
            if r==0:
                print("validated",name,round(trial["load_us"]),flush=True)
        print("round",r,flush=True)
    stats=summary(rows,cases)
    sizes={x.name:x.stat().st_size for x in sorted(folder.iterdir()) if not x.name.startswith("in-")}
    report={"system":platform.platform(),"rounds":args.rounds,"target_ms":args.ms,
            "inputs":cases, "sizes":sizes, "summary":stats}
    (args.out/"engines.json").write_text(json.dumps(report,indent=2)+"\n")
    (args.out/"engine-trials.json").write_text(json.dumps(rows,separators=(",",":"))+"\n")
    for name,v in stats.items():
        print(name,v["ready"]["pss"],v["load_us"]["p50"],[round(n["p50"],1) for n in v["calls_ns"].values()])


if __name__=="__main__":
    main()
