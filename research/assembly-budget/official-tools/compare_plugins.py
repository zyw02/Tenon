"""Measure two implementations of each selected tool on a single AIOS host."""
import argparse
import gzip
import json
import math
import os
from pathlib import Path
import random
import select
import statistics
import subprocess
import sys
import time

from provenance import COMMIT, RELEASE, sha, verify

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "search-docs" / "stack"))
from compare import cpu_clock, children, memory

NAMES = ("read", "grep", "skill")
ROUTES = ("rust", "ts")
SEEDS = (1204131, 910224)
ROUNDS = 10
WARMUP = 24
BLOCKS = 4
PER_BLOCK = 50
HZ = os.sysconf("SC_CLK_TCK")
TARGET_HZ = 100  # Match the offered workload, not the maximum throughput of each implementation.


def fixtures(docs, modules):
    docs = docs.resolve()
    rg = modules / "@vscode/ripgrep-linux-x64/bin/rg"
    assets = modules / "@deepseek-ai/dsh-skill-office/assets"
    files = sorted(docs.glob("*.md"))
    assert len(files) == 7 and all(f.is_file() and not f.is_symlink() for f in files)
    config = dict(docs=str(docs), rg=str(rg), assets=str(assets), files=[f.name for f in files])
    info = {"documents": {p.name: sha(p.read_bytes()) for p in files},
            "rg_sha256": sha(rg.read_bytes()),
            "rg_version": subprocess.check_output([rg, "--version"], text=True).splitlines()[0],
            "assets": {p.parent.name: sha(p.read_bytes()) for p in sorted(assets.glob("*/SKILL.md"))}}
    assert len(info["assets"]) == 4
    checks = {name: [] for name in NAMES}

    def add(name, args, expected):
        payload = json.dumps({"text": json.dumps(args, ensure_ascii=False)}, ensure_ascii=False)
        checks[name].append((payload.encode()+b"\n", expected))

    for file, start, n in [("architecture.md",1,100), ("architecture.md",30,5),
                           ("reliability.md",15,32), ("cordis-parity.md",93,12)]:
        p = docs / file
        data = p.read_text().splitlines()
        lines = [{"number": i+1, "text": data[i]} for i in range(start-1, min(start+n-1,len(data)))]
        assert len("\n".join(r["text"] for r in lines).encode()) <= 51200
        assert max(len(r["text"].encode("utf-16-le")) for r in lines) <= 4000
        add("read", dict(file_path=file, offset=start, limit=n),
            dict(path=str(p), offset=start, lines=lines, totalLines=len(data)))
    for word in ("动态库", "工具调用", "nomatch_official_tools_5284721"):
        matches = [dict(path="./"+f.name, lineNumber=i, line=line)
                   for f in files for i,line in enumerate(f.read_text().splitlines(),1) if word in line]
        add("grep", dict(pattern=word, include="*.md", path="."), dict(matches=matches))
    md = (assets/"office"/"SKILL.md").read_text()
    body = md.split("\n---\n", 1)[1].strip()
    add("skill", {"name":"office"}, dict(name="office", provider="dsh-office", content=body,
        resourceBase={"kind":"directory", "path":str(assets / "office")}))
    hits = checks["grep"][0][1]["matches"]
    info["tasks"] = dict(read_lines=len(checks["read"][0][1]["lines"]), grep_lines=len(hits),
                         grep_files=len({h["path"] for h in hits}), skill_body_bytes=len(body.encode()),
                         skill_sha256=sha(body.encode()), skill="office")
    assert (len(hits),info["tasks"]["grep_files"]) == (24,6)
    return config, checks, info


def line(p):
    if not select.select([p.stdout], [], [], 12)[0]:
        raise TimeoutError("tool did not respond")
    value = p.stdout.readline()
    assert value.endswith(b"\n"), "incomplete response"
    return value


def one(p, name, pair):
    request, expected = pair
    start = time.perf_counter_ns()
    p.stdin.write(request)
    p.stdin.flush()
    raw = line(p)
    elapsed = time.perf_counter_ns()-start
    internal, reply = json.loads(json.loads(raw))
    if name == "grep":
        # Parallel rg can return whole files out of order. Keep every match intact.
        reply["matches"].sort(key=lambda m:(m["path"],m["lineNumber"]))
    if reply != expected:
        raise AssertionError(f"unexpected {name} result")
    assert 0 < internal < elapsed
    return internal,elapsed


def cpu(pid, clock):
    # Process clock includes all live and exited threads. Add CPU ticks of
    # transient subprocesses already waited for (the packaged rg in grep).
    child_ticks = Path(f"/proc/{pid}/stat").read_text().rsplit(")",1)[1].split()[13:15]
    return time.clock_gettime_ns(clock), sum(map(int,child_ticks))


def wait_until(target):
    remaining = target - time.perf_counter_ns()
    if remaining > 0:
        time.sleep(remaining / 1e9)


def measure_block(p, name, case, clocks, count, rate):
    # Schedule against absolute deadlines. Each period includes waiting between
    # requests; the last period is included as well. Count all completions,
    # including late ones, and record actual elapsed time instead of assuming
    # that the machine sustained the requested rate.
    before = [cpu(*pair) for pair in clocks]
    start = time.perf_counter_ns()
    samples = []
    for i in range(count):
        if rate and i:
            wait_until(start + i * 1_000_000_000 // rate)
        samples.append(one(p, name, case))
    if rate:
        wait_until(start + count * 1_000_000_000 // rate)
    elapsed = time.perf_counter_ns() - start
    after = [cpu(*pair) for pair in clocks]
    running = [a[0] - b[0] for a, b in zip(after, before)]
    ended = [a[1] - b[1] for a, b in zip(after, before)]
    pids = [pid for pid, _ in clocks]
    assert pids[1:] == children(p.pid)
    assert all(not children(pid) for pid in pids[1:])
    # Use one smaps_rollup read per PID, outside the CPU measurement window.
    mem = [memory(pid) for pid in pids]
    return dict(ns=samples, cpu_ns=running, child_ticks=ended, elapsed_ns=elapsed,
                pss_kib=[m["Pss"] for m in mem], rss_kib=[m["Rss"] for m in mem])


def trial(directory, config, checks, name, mode, smoke, rate=TARGET_HZ):
    env = {"PATH":"/usr/bin:/bin","LD_LIBRARY_PATH":str(directory), "LANG":"C.UTF-8"}
    cmd = [directory/"official-host", mode, name, json.dumps(config)]
    p = subprocess.Popen(cmd, cwd=directory, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    try:
        assert line(p) == b"base\n" and not children(p.pid)
        baseline = memory(p.pid)
        start = time.perf_counter_ns()
        p.stdin.write(b"start\n")
        p.stdin.flush()
        assert line(p) == b"ready\n"
        ready = time.perf_counter_ns()-start
        pids = [p.pid, *children(p.pid)]
        assert len(pids) == (2 if mode == "ts" else 1)
        if mode == "ts":
            assert Path(f"/proc/{pids[-1]}/exe").readlink() == directory/"node"
        for test in checks[name]:
            one(p,name,test)
        for _ in range(2 if smoke else WARMUP):
            one(p,name,checks[name][0])
        clocks = [(pid,cpu_clock(pid)) for pid in pids]
        groups = []
        for _ in range(1 if smoke else BLOCKS):
            groups.append(measure_block(p, name, checks[name][0], clocks, 3 if smoke else PER_BLOCK, rate))
        p.stdin.close()
        assert p.wait(timeout=10) == 0 and p.stdout.read() == b""
        assert all(not Path(f"/proc/{pid}").exists() for pid in pids)
        return dict(tool=name, impl=mode, baseline_kib=baseline["Pss"], baseline_rss_kib=baseline["Rss"],
                    ready_ns=ready, groups=groups)
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
        p.stdin.close()
        p.stdout.close()


def schedule():
    for batch, seed in enumerate(SEEDS,1):
        rng = random.Random(seed)
        for i in range(1,ROUNDS+1):
            tools = list(NAMES)
            rng.shuffle(tools)
            for tool in tools:
                pair = list(ROUTES)
                rng.shuffle(pair)
                for mode in pair:
                    yield batch,i,tool,mode


def artifacts(folder):
    return {p.name:dict(bytes=p.stat().st_size,sha256=sha(p.read_bytes())) for p in sorted(folder.iterdir())
            if p.is_file()}


def run(work, smoke, rate=TARGET_HZ):
    assert rate >= 0
    modules = Path(os.environ["OFFM"]).resolve(strict=True)
    folder = work/"bin"
    assert (folder/"node_modules").resolve(strict=True) == modules
    provenance = verify()
    config, checks, info = fixtures(work/"input",modules)
    files = artifacts(folder)
    meta = dict(origin=provenance,inputs=info,artifacts=files,hz=HZ,
                target_calls_s=rate,logical_cpus=len(os.sched_getaffinity(0)),schema=2,
                platform=os.uname().sysname,arch=os.uname().machine,
                node=subprocess.check_output([folder/"node","-v"],text=True).strip(),
                rustc=subprocess.check_output(["rustc","-V"],text=True).strip(),
                cordis=json.loads((modules/"@deepseek-ai/cordis/package.json").read_text())["version"],
                seeds=SEEDS,rounds=ROUNDS,blocks=BLOCKS,warmup=WARMUP,per_block=PER_BLOCK)
    for tool in NAMES:
        for mode in ROUTES:
            sample=trial(folder,config,checks,tool,mode,True,rate)
            print("preflight",tool,mode, sample["groups"][0]["ns"][0],flush=True)
    if smoke:
        return
    rows=[]
    for batch,i,tool,mode in schedule():
        row=trial(folder,config,checks,tool,mode,False,rate)
        rows.append(dict(batch=batch,round=i,**row))
        if len(rows) % (5*len(NAMES)*len(ROUTES)) == 0:
            print("verified",batch,i,flush=True)
    assert files == artifacts(folder) and provenance == verify()
    assert (config,checks,info) == fixtures(work/"input",modules)
    return dict(meta=meta,rows=rows)


def validate(data):
    m=data["meta"]
    assert m["origin"]["commit"]==COMMIT
    for k,name in zip(["tool-fs","tool-fs-search","tool-skill"],NAMES,strict=True):
        rec=m["origin"]["packages"]["@deepseek-ai/dsh-"+k]
        assert rec["tool"]==name and rec["version"]==RELEASE and rec["sources_checked"]>0
    assert (m["rounds"],m["blocks"],m["per_block"],m["warmup"],tuple(m["seeds"])) == (
        ROUNDS,BLOCKS,PER_BLOCK,WARMUP,SEEDS)
    assert len(m["inputs"]["documents"])==7
    tasks=m["inputs"]["tasks"]
    assert (tasks["grep_lines"],tasks["grep_files"],tasks["read_lines"],tasks["skill_body_bytes"])==(
        24,6,100,772)
    assert m.get("schema", 1) in (1,2)
    extended = m.get("schema") == 2
    if extended:
        assert m["target_calls_s"] >= 0 and m["logical_cpus"] > 0
    for row, plan in zip(data["rows"],schedule(),strict=True):
        assert (row["batch"],row["round"],row["tool"],row["impl"])==plan
        assert len(row["groups"])==BLOCKS and row["baseline_kib"]>0 and row["ready_ns"]>0
        if extended:
            assert row["baseline_rss_kib"] >= row["baseline_kib"]
        count=2 if row["impl"]=="ts" else 1
        for g in row["groups"]:
            assert len(g["ns"])==PER_BLOCK and all(0<own<total for own,total in g["ns"])
            assert len(g["pss_kib"])==len(g["cpu_ns"])==len(g["child_ticks"])==count
            assert min(g["pss_kib"])>0 and min(g["cpu_ns"])>0
            if extended:
                assert len(g["rss_kib"]) == count
                assert all(r >= p for r,p in zip(g["rss_kib"], g["pss_kib"]))
                assert g["elapsed_ns"] >= sum(t for _,t in g["ns"])
                if m["target_calls_s"]:
                    assert g["elapsed_ns"] >= PER_BLOCK * 1_000_000_000 // m["target_calls_s"]
            assert min(g["child_ticks"])>=0
            if row["tool"]=="grep":
                assert g["child_ticks"][-1]>0
            else:
                assert sum(g["child_ticks"])==0


def summary(data, batch=None):
    hz=data["meta"]["hz"]
    result={}
    for name in NAMES:
        result[name]={}
        for mode in ROUTES:
            rows=[r for r in data["rows"] if r["tool"]==name and r["impl"]==mode
                  and (batch is None or batch==r["batch"])]
            groups=[g for r in rows for g in r["groups"]]
            cpu_main=sum(g["cpu_ns"][0] for g in groups)/1e6
            cpu_node=sum(sum(g["cpu_ns"][1:]) for g in groups)/1e6
            cpu_sub=sum(sum(g["child_ticks"]) for g in groups)*1e3/hz
            wall=[total for g in groups for own,total in g["ns"]]
            own=[own for g in groups for own,total in g["ns"]]
            mean=statistics.mean
            node=mean(sum(g["pss_kib"][1:]) for g in groups)/1024
            rust=mean(g["pss_kib"][0] for g in groups)/1024
            base=mean(r["baseline_kib"] for r in rows)/1024
            result[name][mode]=dict(calls=len(wall),exec_ms=statistics.median(own)/1e6,
                end_to_end_ms=statistics.median(wall)/1e6, end_to_end_p95_ms=sorted(wall)[math.ceil(.95*len(wall))-1]/1e6,
                activation_ms=statistics.median(r["ready_ns"] for r in rows)/1e6,
                mean_cpu_ms_per_100=(cpu_main+cpu_node+cpu_sub)*100/len(wall),
                rg_cpu_ms_per_100=cpu_sub*100/len(wall),node_cpu_ms_per_100=cpu_node*100/len(wall),
                baseline_mib=base,mean_pss_mib=rust+node,added_mib=rust+node-base,node_mib=node)
            if data["meta"].get("schema") == 2:
                base_rss = mean(r["baseline_rss_kib"] for r in rows) / 1024
                rss = mean(sum(g["rss_kib"]) for g in groups) / 1024
                node_rss = mean(sum(g["rss_kib"][1:]) for g in groups) / 1024
                elapsed_ms = sum(g["elapsed_ns"] for g in groups) / 1e6
                cpu_percent = 100 * (cpu_main + cpu_node + cpu_sub) / elapsed_ms
                result[name][mode].update(
                    elapsed_ms=elapsed_ms, achieved_calls_s=1000*len(wall)/elapsed_ms,
                    core_percent=cpu_percent, machine_percent=cpu_percent/data["meta"]["logical_cpus"],
                    node_core_percent=100*cpu_node/elapsed_ms, rg_core_percent=100*cpu_sub/elapsed_ms,
                    baseline_rss_mib=base_rss, mean_rss_mib=rss, added_rss_mib=rss-base_rss,
                    node_rss_mib=node_rss)
    return result


if __name__=="__main__":
    if not __debug__:
        raise RuntimeError("enable Python assertions")
    parser=argparse.ArgumentParser()
    src=parser.add_mutually_exclusive_group()
    src.add_argument("--run",type=Path)
    src.add_argument("--input",type=Path,default=HERE/"observations-100hz.json.gz")
    parser.add_argument("--batch",type=int,choices=(1,2))
    parser.add_argument("--smoke",action="store_true")
    parser.add_argument("--rate", type=int, default=TARGET_HZ, help="target calls/s on a new run, 0 for unpaced")
    opts=parser.parse_args()
    if opts.run:
        work=opts.run.resolve(strict=True)
        if not opts.smoke and (work/"observations.json").exists():
            raise FileExistsError(work/"observations.json")
        data=run(work,opts.smoke,opts.rate)
        if opts.smoke:
            sys.exit(0)
        with (work/"observations.json").open("x") as f:
            json.dump(data,f,ensure_ascii=False,separators=(",",":"))
            f.write("\n")
    elif opts.smoke:
        parser.error("--smoke requires --run")
    else:
        read=gzip.open if opts.input.suffix==".gz" else open
        with read(opts.input,"rt",encoding="utf-8") as f:
            data=json.load(f)
    validate(data)
    print(json.dumps(summary(data,opts.batch),indent=2))
