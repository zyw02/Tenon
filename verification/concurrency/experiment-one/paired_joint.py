"""Check physical resource overlap, per-service FIFO and all original request times.
Use --binary to create a fresh dataset, omit it for offline verification.
"""
from collections import defaultdict
from pathlib import Path
from statistics import median
from hashlib import sha256
from paired_dispatch import target_of
import argparse
import json
import subprocess

INPUT = '0839cadbd46e7adb8c4b737712c186f135c39dd35b943a9e3f92c7d076cd3232'


def verify(row):
    case, n = row["layout"], row["n"]
    times = row["times"]
    assert len(times) == row["completed"] == n and n in (1000, 2000)
    assert row["workers"] == 4 and row["threads"] == 5
    single = case == "single"
    assert case in ('single','flex','fixed','shared','even','spare','concentrated') and row['mode'] in ('current','joint')
    workers = defaultdict(list)
    targets = [0]*16
    last_sub = done = 0
    cpu = row.get('worker_cpu_ns',[])
    if cpu:
        assert len(cpu)==n and min(cpu)>0 and sum(cpu)<=row['cpu_ns']
    for i,(a,s,b,e,c,k,w) in enumerate(times):
        assert 0 <= a <= s <= b < e <= c
        assert a >= last_sub and (a==0)==(i<1000)
        last_sub = a
        assert k == target_of(i,single) and 0 <= w < 4
        if case=='shared' or (case=='fixed' and k==0):
            assert w==0
        if case in ('spare','even','concentrated') and k>0:
            assert w==(k-1)%{'spare':3,'even':4,'concentrated':2}[case]
        if not single:
            assert targets[k] <= s
        targets[k] = c
        workers[w].append((b,e))
        done=max(done,c)
    for windows in workers.values():
        v=sorted(windows)
        assert all(l[1]<=r[0] for l,r in zip(v,v[1:]))
    if row['mode']=='joint':
        # The grant ends immediately before the caller records c. Check the
        # smaller, fully observable span from send through worker completion.
        for w in workers:
            v=sorted((s,e) for a,s,b,e,c,k,q in times if q==w)
            assert all(l[1]<=r[0] for l,r in zip(v,v[1:]))
    finished=sorted(r[4] for r in times)
    for i in range(n-1000):
        assert finished[i] <= times[i+1000][0] <= finished[i+1]
    def p95(q):
        return sorted(q)[(len(q)*95+99)//100-1]/1e6 if q else 0
    extra={}
    if cpu:
        extra['tool_cpu']=sum(cpu)/1e6
        extra['non_tool_cpu']=(row['cpu_ns']-sum(cpu))/1e6
        if not single:
            extra['other_cost']=median(v for v,t in zip(cpu,times) if t[5])/1e6
            extra['other_time']=median(e-b for a,s,b,e,c,k,w in times if k)/1e6
    return dict(end=done/1e6, first=max(r[4] for r in times[:1000])/1e6,
                p95=p95([c-a for a,s,b,e,c,k,w in times]),
                hot95=p95([c-a for a,s,b,e,c,k,w in times if k==0]),
                other95=p95([c-a for a,s,b,e,c,k,w in times if k!=0]),
                before95=p95([s-a for a,s,b,e,c,k,w in times]),
                worker95=p95([b-s for a,s,b,e,c,k,w in times]),
                cpu=row['cpu_ns']/1e6,cpu_pct=100*row['cpu_ns']/done,
                rss=row['rss_kib'], peak=row['peak_kib'],
                busy_pct=100*sum(e-b for a,s,b,e,c,k,w in times)/(done*4),
                rate=n*1e9/done,**extra)


def describe(rows):
    series=defaultdict(dict)
    for row in rows:
        key=(row['layout'],row['n'],row['pair'])
        assert row['mode'] not in series[key]
        series[key][row['mode']]=(verify(row),row['times'])
    for tag in sorted({k[:2] for k in series}):
        pairs=[v for k,v in series.items() if k[:2]==tag]
        print(*tag,'pairs',len(pairs),flush=True)
        assert all(set(p)=={'current','joint'}for p in pairs)
        for k in pairs[0]['current'][0]:
            old=[p['current'][0][k] for p in pairs]
            new=[p['joint'][0][k] for p in pairs]
            if max(old)==0:continue
            rel=[100*(b-a)/a for a,b in zip(old,new) if a]
            print(f'{k:<12} {median(old):10.3f} {median(new):10.3f} change {median(rel):+8.3f}% '
                  f'[{min(rel):+.3f},{max(rel):+.3f}] lower {sum(x<0 for x in rel)}/{len(rel)}')
        if tag[0]!='single':
            diffs=[]
            for p in pairs:
                diff=[(b[4]-b[0])-(a[4]-a[0]) for a,b in zip(p['current'][1],p['joint'][1]) if a[5]]
                diffs.append(100*sum(d>0 for d in diff)/len(diff))
            print('other requests with longer observed response (%)',round(median(diffs),2))
        print('paired change of total time, %', [round(100*(p["joint"][0]["end"]/p["current"][0]["end"]-1),2) for p in pairs],flush=True)


def main():
    ap=argparse.ArgumentParser()
    ap.add_argument('file',type=Path)
    ap.add_argument('--binary',type=Path)
    ap.add_argument('--pairs',type=int,default=6)
    ap.add_argument('--cases',nargs='+',default=['single:1000','flex:1000','fixed:1000','fixed:2000',
                                                 'even:1000','spare:1000','concentrated:1000'])
    args=ap.parse_args()
    if not __debug__: raise SystemExit('check with assertions enabled')
    if args.binary:
        base=Path(__file__).resolve().parents[4]/'agentcore-instance-check'
        assert sha256((base/'trace/sample.json').read_bytes()).hexdigest()==INPUT
        executable=args.binary.resolve()
        assert args.pairs>0
        with args.file.open('x') as out:
            for p in range(args.pairs):
                for i,x in enumerate(args.cases):
                    case,count=x.split(':')
                    order=['current','joint']
                    if (p+i)%2:order.reverse()
                    for mode in order:
                        r=json.loads(subprocess.check_output(
                            [executable,case,mode,count], cwd=base, timeout=45,text=True))
                        r['pair']=p
                        assert (r['layout'],r['n'],r['mode'])==(case,int(count),mode)
                        metrics=verify(r)
                        out.write(json.dumps(r,separators=(',',':'))+'\n')
                        out.flush()
                        print(p,case,count,mode,round(metrics['end'],2),round(metrics['other95'],2),flush=True)
    describe([json.loads(row)for row in args.file.read_text().splitlines()])


if __name__=='__main__':
    main()
