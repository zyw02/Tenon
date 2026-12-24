"""Compute paired changes and protected deadline cuts from joint_trace output.

No synthetic arrivals, builds or benchmark traffic. A cut is conditional on
holding durations fixed to the observed joint run, and never establishes a
new end-to-end latency for a different schedule.
"""
from bisect import bisect_right
from collections import defaultdict
from itertools import accumulate
from pathlib import Path
import csv
import json
import sys

from paired_joint import verify


def concurrent_work(row):
    """Integrate occupied workers over each other service's execution interval."""
    points=[(t[k],delta) for t in row['times'] for k,delta in ((2,1),(3,-1))]
    area=now=active=0
    cumulative={}
    for stamp,delta in sorted(points):
        area+=(stamp-now)*active
        active+=delta
        assert 0<=active<=row['workers']
        now=stamp
        cumulative[now]=area
    assert not active and area==sum(t[3]-t[2] for t in row['times'])
    # Include each request itself. Compare the occupied area with 3.5 times
    # its elapsed time exactly, without rounding a fractional worker count.
    return sum(2*(cumulative[e]-cumulative[b])>=7*(e-b)
               for _,_,b,e,_,target,_ in row['times'] if target)


def changes(old,new):
    a,b=verify(old),verify(new)
    fields=('layout','n','pair')
    for f in fields:
        assert old[f]==new[f]
    row={f:old[f] for f in fields}
    for key in a:
        if a[key]:
            metric={'cpu':'cpu_ms','cpu_pct':'cpu_utilization_pct',
                    'tool_cpu':'tool_cpu_ms','non_tool_cpu':'non_tool_cpu_ms',
                    'rss':'rss_kib','peak':'peak_kib'}.get(key,key)
            row[metric+'_old']=a[key]
            row[metric+'_new']=b[key]
            row[metric+'_change_pct']=100*(b[key]-a[key])/a[key]
    for mode,metrics in [('old',a),('new',b)]:
        row['non_tool_cpu_share_pct_'+mode]=100*metrics['non_tool_cpu']/metrics['cpu']
    if old['layout']=='single':
        return row
    row['other_occupancy_ge_3_5_old']=concurrent_work(old)
    row['other_occupancy_ge_3_5_new']=concurrent_work(new)
    groups=defaultdict(list)
    delays=[]
    diffs=[]
    for x,y in zip(old['times'],new['times']):
        assert x[5]==y[5]
        if x[5]==0:
            continue
        delta=(y[4]-y[0])-(x[4]-x[0])
        delays.append(delta)
        stages=[(y[i+1]-y[i])-(x[i+1]-x[i]) for i in range(4)]
        assert sum(stages)==delta
        diffs.append(stages)
        groups[x[5]].append((x[4]-x[0],y[4]-y[0]))
    row['protected_slow_pct']=100*sum(t>0 for t in delays)/len(delays)
    row['protected_mean_change_ms']=sum(delays)/len(delays)/1e6
    for name,values in zip(['front','worker_queue','compute','response'],zip(*diffs)):
        row[name+'_mean_change_ms']=sum(values)/len(values)/1e6
    def p95(xs):
        return sorted(xs)[(95*len(xs)+99)//100-1]
    row['slower_target_p95_count']=sum(p95(y)>p95(x) for x,y in (zip(*g) for g in groups.values()))
    # The service-level test is strictly weaker than comparing every request.
    # Compare raw values before rounding. Do not include the single-target run.
    faster=b['end']<a['end'] and b['cpu']<=a['cpu']
    row['faster_cpu_and_each_p95_ok']=int(faster and not row['slower_target_p95_count'])
    row['faster_cpu_and_each_request_ok']=int(faster and max(delays)<=0)
    row['faster_cpu_memory_and_each_p95_ok']=int(row['faster_cpu_and_each_p95_ok'] and b['peak']<=a['peak'])
    if old['layout'] not in ('even','spare','concentrated'):
        return row
    assert old['n']==1000 and len(delays)==750
    # Fixed worker affinity for all protected jobs and initial release at zero.
    # Grant the other targets every available nanosecond. Remove all overhead
    # and FIFO constraints, run shortest first on each worker. This relaxation
    # maximizes the number finished at any given time.
    k=(95*len(delays)+99)//100
    deadline=p95([v[4] for v in old['times'] if v[5]])
    for kind in ['service','cpu']:
        by_lane=defaultdict(list)
        for (arrival,send,start,end,c,t,w),cost in zip(new['times'],new['worker_cpu_ns']):
            if t:
                assert arrival==0
                by_lane[w].append(cost if kind=='cpu' else end-start)
        lower=sorted(instant for work in by_lane.values()
                     for instant in accumulate(sorted(work)))
        row[kind+'_needed']=k
        row[kind+'_possible']=bisect_right(lower,deadline)
        row[kind+'_p95_floor_ms']=lower[k-1]/1e6
        assert lower[k-1]<=p95([v[4] for v in new['times'] if v[5]])
    return row


def main():
    if not __debug__:
        raise SystemExit('Assertions are required')
    batches=defaultdict(dict)
    for row in map(json.loads,Path(sys.argv[1]).read_text().splitlines()):
        tag=(row['layout'],row['n'],row['pair'])
        assert row['mode'] not in batches[tag] and len(row['worker_cpu_ns'])==row['n']
        batches[tag][row['mode']]=row
    assert batches and all(set(run)=={'current','joint'} for run in batches.values())
    out=[changes(run['current'],run['joint']) for _,run in sorted(batches.items())]
    fields=list(dict.fromkeys(k for row in out for k in row))
    w=csv.DictWriter(sys.stdout,fieldnames=fields,lineterminator='\n')
    w.writeheader()
    for row in out:
        w.writerow({k:f'{v:.6f}' if isinstance(v,float) else v for k,v in row.items()})


if __name__=='__main__':
    main()
