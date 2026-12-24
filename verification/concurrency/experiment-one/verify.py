#!/usr/bin/env python3
"""Rebuild all tables from per-request logs and process-tree samples, without Cargo or Node."""
from collections import defaultdict
from itertools import accumulate
import argparse
import csv
import gzip
import json
import math
from pathlib import Path
from statistics import median, fmean


def p(values, pct):
    return sorted(values)[math.ceil(len(values)*pct/100)-1]


def concurrent(pairs):
    marks = []
    for a,b in pairs:
        assert 0 < a < b
        marks.extend(((a,1),(b,-1)))
    return max(accumulate(diff for _,diff in sorted(marks)))


def memory_kills(events):
    return dict(x.split() for x in (events or '').splitlines()).get('oom_kill')


def stats(d):
    n, at, last, rows = d['n'], d['at'], d['last'], d['rows']
    kind, mode = d['plugin'], d['mode']
    late=d.get('late_count',0)
    assert late == (20 if mode.startswith('mix-') or 'Late' in mode else 0)
    offset=d.get('late_ns',0)
    assert offset == (250_000_000 if late else 0)
    release=[at + (offset if i>=n-late else 0) for i in range(n)]
    diagnostics={}
    assert d['correct']==len(rows)==n and [r['i'] for r in rows]==list(range(n))
    assert all(r['valid'] and r.get('error') is None for r in rows)
    assert memory_kills(d['memory_before']) == memory_kills(d['memory_after'])
    assert max(r['end'] for r in rows) == last
    assert min(r['end'] for r in rows) > at
    assert not d['direct_node'] or kind=='dsh'
    bridged = mode.startswith('rust')
    assert bridged == ('guard' in d)
    assert (mode=='tokio4') == bool(d.get('async_entry'))
    if not d['direct_node']:
        assert d['before']['t'] < at
        if mode!='tokio4':
            assert d['before']['Threads']>=n+1 and len({r['caller'] for r in rows}) == n
        diagnostics.update(caller_threads=len({r['caller'] for r in rows}))
        for r in rows:
            assert r['armed'] < at <= release[r['i']] <= r['arrived'] <= r['start'] <= r['end']
            assert r['submitted']<=r['delivered']<=r['finished']<=r['end']
            if kind!='dsh':
                a,b,c,e,f = r['events']
                assert r['start']<=a<=b<=c<=r['submitted']<=r['finished']<=e<=f<=r['end']
                assert r['caller']!=r['tid'] and r['tid']
        for key,cap,num in [('entry',0 if kind=='dsh' else d['entry_cap'],n),
                            ('tool',d['entry_cap'] if kind=='dsh' else d['tool_cap'],n-late),
                            ('second',d['tool_cap'] if late else 0,late)]:
            load = d.get(key)
            assert (cap>0) == (load is not None)
            if load:
                assert load['admitted']==num and 0 < load['peak_running']<=cap
                assert 0<=load['peak_queued']<=min(num,2048) and 0<=load['peak_bytes']<=8*1024*1024
                assert all(load[k]==0 for k in ['running','queued','queued_bytes','expired','cancelled','rejected'])
    trace = d.get('native_record')
    if kind=='dsh':
        assert trace['requests']==[1]*n and trace['steps']==[2]*n
        seq=trace['sequence']
        assert len(seq)==4*n
        for i,r in enumerate(rows):
            a,b,c,e = seq[i*4:i*4+4]
            assert r.get('delivered',at) <= a < b < c < e <= r.get('finished',r['end'])
        spans=[(seq[i*4],seq[i*4+3]) for i in range(n)]
        # Validate the limit where DSH enters the session, independently of
        # either the request counter or the IPC concurrency negotiation.
        actual=concurrent(spans)
        outer=d.get('entry_cap') or (int(mode[4:]) if mode.startswith("node") else n)
        assert actual <= outer
        pre=fmean(a-at for a,b in spans)
        inner=fmean(b-a for a,b in spans)
        post=fmean(r['end']-spans[i][1] for i,r in enumerate(rows))
        stage='dsh-turn'
        if bridged or late or mode in ('stock','step4','perSource4','shared4','hook4','flowsOpen','flows4'):
            obs=trace['origins']
            assert obs['mode']==mode and obs['count']==(2 if late else 8)
            assert obs['stepLimit']==(4 if mode=='step4' else 10)
            if not d['direct_node']:
                assert d['origins']==8
            marks=obs['marks']
            assert len(marks)==3*n
            for i in range(n):
                request,begin,end=marks[i*3:i*3+3]
                assert seq[4*i+1]<=request<=begin<end<=seq[4*i+2]
            executing=concurrent(zip(marks[1::3],marks[2::3]))
            calling=concurrent(zip(marks[::3],marks[2::3]))
            if late:
                assert actual<=4 and executing<=4
                assert all(release[r['i']]<=r['arrived']<=spans[r['i']][0] for r in rows)
                per_source=max(concurrent(spans[:-late]),concurrent(spans[-late:]))
                t=[(r['end']-release[r['i']])/1e6 for r in rows[-late:]]
                diagnostics.update(
                    main_p95_ms=p([(r['end']-at)/1e6 for r in rows[:-late]],95),
                    neighbor_wait_p95_ms=p([(a-at-offset)/1e6 for a,b in spans[-late:]],95),
                    neighbor_p50_ms=p(t,50),neighbor_p95_ms=p(t,95),neighbor_last_ms=max(t),
                    neighbor_release_ms=offset/1e6,
                    neighbor_arrival_delay_ms=max((r['arrived']-at-offset)/1e6 for r in rows[-late:]),
                    outstanding_at_release=sum(r['end']>at+offset for r in rows[:-late]),
                    arrived_at_release=sum(r['arrived']<=at+offset for r in rows[:-late]))
            else:
                per_source=max(concurrent(spans[i::8]) for i in range(min(n,8)))
            if mode=='perSource4':
                assert per_source<=4 and actual<=32
            if mode in ('shared4','flows4'):
                assert actual<=4
            if mode=='hook4':
                assert executing<=4
            diagnostics.update(step_limit=obs['stepLimit'],origins=obs['count'],origin_peak=per_source,
                               read_offered_peak=calling,read_inflight_peak=executing)
            if bridged:
                # Reconstruct both native service budgets from the protocol.
                # Independently sampled DSH tool and session spans must fit
                # inside the intervals between grant and release.
                g=d['guard']
                permits=defaultdict(list)
                for stamp,ident,what in g['events']:
                    permits[ident].append((stamp,what))
                assert set(permits)==set(range(1,len(permits)+1))
                assert len(permits)==n*sum(bool(g[k+'_cap']) for k in ('entry','files'))
                windows=defaultdict(list)
                for record in permits.values():
                    (a,k),(b,start),(e,stop)=record
                    assert k in ('entry','files') and start=='granted' and stop=='released'
                    assert at<=a<=b<e
                    windows[k].append((b,e))
                for k,intervals in [('entry',spans),('files',list(zip(marks[1::3],marks[2::3])))]:
                    limit=g[k+'_cap']
                    load=g[k]
                    if not limit:
                        assert not load and not windows[k]
                        continue
                    assert len(windows[k])==load['admitted']==n
                    assert concurrent(intervals)<=concurrent(windows[k])<=load['peak_running']<=limit
                    assert all(load[x]==0 for x in ['running','queued','queued_bytes','expired','cancelled','rejected'])
                    balances=[]
                    for a,b in intervals:
                        balances.extend(((a,-1),(b,1)))
                    for a,b in windows[k]:
                        balances.extend(((a,1),(b,-1)))
                    assert min(accumulate(x for _,x in sorted(balances,key=lambda t:(t[0],-t[1]))))>=0
    else:
        if kind=='ts':
            assert len(trace)==2*n
            spans=list(zip(map(int,trace[::2]),map(int,trace[1::2])))
        elif kind=='rust':
            spans=[(r['work'],r['finish']) for r in rows]
        else:
            spans=[(r['delivered'],r['finished']) for r in rows]
        for r,(a,b) in zip(rows,spans):
            assert r['delivered'] <= a < b <= r['finished']
        actual=concurrent(spans)
        # v1 read measured when the caller resumed, AFTER the permit was
        # returned. Its outstanding client calls can overlap at handoff. Keep
        # that number separate from the controller's actual peak above.
        outer_read = kind=='read' and not d.get('ipc_reply_inside_permit')
        assert actual <= (d['entry_cap'] or n)
        if late:
            main=concurrent(spans[:-late])
            second=concurrent(spans[-late:])
            assert max(main,second) <= (d['tool_cap'] or n)
            t=[(r['end']-release[r['i']])/1e6 for r in rows[-late:]]
            diagnostics.update(main_peak=main,neighbor_peak=second,
                main_p95_ms=p([(r['end']-at)/1e6 for r in rows[:-late]],95),
                neighbor_wait_p95_ms=p([(r['start']-release[r['i']])/1e6 for r in rows[-late:]],95),
                neighbor_p50_ms=p(t,50),neighbor_p95_ms=p(t,95),neighbor_last_ms=max(t),
                neighbor_release_ms=offset/1e6,
                outstanding_at_release=sum(r['end']>at+offset for r in rows[:-late]),
                arrived_at_release=sum(r['arrived']<=at+offset for r in rows[:-late]))
        elif not outer_read:
            assert actual <= (d['tool_cap'] or n)
        if kind=='ts':
            assert actual==1
        pre=fmean(r['start']-at for r in rows)
        inner=fmean(b-a for a,b in spans)
        post=fmean(r['end']-r['finished'] for r in rows)
        stage={'rust':'serde','ts':'JSON.parse','read':'read+ipc'}[kind]
        if outer_read:
            stage='read+ipc+client-resume'
    sample=[s for s in d['sample'] if at-10_000_000<=s[0]<=last]
    assert sample and all(s[1]>0 for s in sample)
    if n>=1000:
        assert sample[0][0]<at+50_000_000 and sample[-1][0]>last-50_000_000
    peak=max(sample,key=lambda s:s[1]+s[2])
    times=[(r['end']-release[r['i']])/1e6 for r in rows]
    elapsed=(last-at)/1e6
    cpu=(d['cpu_ns']+d['child_cpu_ns'])/1e6
    node_only=d['direct_node'] and not bridged
    node_cpu=(d['cpu_ns'] if node_only else d['child_cpu_ns'])/1e6
    entry=(d['guard']['entry'] if bridged else d.get('tool' if kind=='dsh' else 'entry')) or {}
    tool=(d['guard']['files'] if bridged else d.get('tool') if kind!='dsh' else None) or {}
    waiting=fmean(r['delivered']-r['submitted'] for r in rows)/1e6 if not d['direct_node'] else 0
    return dict(kind=kind,mode=mode,n=n,round=d['round'],correct=d['correct'],
        first_ms=min(times),mean_ms=fmean(times),p50_ms=p(times,50),p95_ms=p(times,95),
        p99_ms=p(times,99),last_ms=elapsed,within_1s=sum(t<=1000 for t in times),
        within_2s=sum(t<=2000 for t in times),per_s=n*1000/elapsed,
        tree_peak_mib=(peak[1]+peak[2])/1024,
        node_at_peak_mib=(peak[1] if node_only else peak[2])/1024,
        rust_at_peak_mib=(0 if node_only else peak[1])/1024,
        ready_mib=(sample[0][1]+sample[0][2])/1024,
        host_hwm_mib=d['hwm_kib']/1024, host_idle_mib=d.get('idle',{}).get('VmRSS',0)/1024,
        cpu_ms=cpu,node_cpu_ms=node_cpu,rust_cpu_ms=cpu-node_cpu,avg_cpu_pct=cpu*100/elapsed,
        threads=max(s[3]+s[4] for s in sample),before_threads=sample[0][3]+sample[0][4],
        tool_threads=len({r['tid'] for r in rows if r.get('tid')}),
        entry_queue=entry.get('peak_queued',0),entry_peak=entry.get('peak_running',0),
        tool_queue=tool.get('peak_queued',0),tool_peak=tool.get('peak_running',0),
        entry_bytes=entry.get('peak_bytes',0),tool_bytes=tool.get('peak_bytes',0),
        concurrent=actual,stage=stage,pre_ms=pre/1e6,inside_ms=inner/1e6,post_ms=post/1e6,
        before_provider_ms=waiting,arrived_last_ms=max(r.get('arrived',at)-at for r in rows)/1e6,
        sample_gap_ms=max((v[0]-u[0] for u,v in zip(sample,sample[1:])),default=0)/1e6,
        samples=len(sample),**diagnostics)


def emit(dest, rows):
    if rows:
        with dest.open('w', newline='') as f:
            writer=csv.DictWriter(f,fieldnames=list(dict.fromkeys(k for r in rows for k in r)))
            writer.writeheader()
            writer.writerows(rows)


def summarize(folder, partial=False, save=True):
    plan=json.loads((folder/'plan.json').read_text())
    records=defaultdict(dict)
    allrows=[]
    for kind,mode,n,tag,i in plan['schedule']:
        path=folder/'raw'/(tag+'.json.gz')
        if partial and not path.exists():
            continue
        try:
            with gzip.open(path) as f:
                d=json.load(f)
            assert [d[x] for x in ['plugin','mode','n','tag','round']]==[kind,mode,n,tag,i]
            row=stats(d)
            assert i not in records[n,mode]
            records[n,mode][i]=row
            allrows.append(row)
        except Exception:
            print('Failed:',path)
            raise
    summary=[]
    for (n,mode),trials in sorted(records.items()):
        t=list(trials.values())
        assert len({r['stage'] for r in t}) == 1
        summary.append(dict(kind=t[0]['kind'],n=n,mode=mode,runs=len(t),stage=t[0]['stage'],
            **{key:median(r[key] for r in t) for key in t[0] if key not in ['mode','kind','stage','n','round']}))
    paired=[]
    for (n,mode),trials in sorted(records.items()):
        for base in ('native','node4','open','direct','legacy','tool4','entry4',
                     'stock','flowsOpen','shared4','mix-global','mix-host','mix-fair',
                     'both4','rustRead4','rustEntry4','hook4','jsLateFifo','jsLateFair','rustLateFifo'):
            if base==mode or (n,base) not in records:
                continue
            both=sorted(set(trials).intersection(records[n,base]))
            if not both: continue
            for key in ['p50_ms','p95_ms','p99_ms','last_ms','cpu_ms','tree_peak_mib','first_ms','mean_ms',
                        'neighbor_p95_ms','neighbor_last_ms']:
                if key not in trials[both[0]] or key not in records[n,base][both[0]]: continue
                delta=[(1-trials[i][key]/records[n,base][i][key])*100 for i in both]
                paired.append(dict(n=n,baseline=base,mode=mode,metric=key,pairs=len(both),
                    decreases=sum(x>0 for x in delta),median_decrease_pct=median(delta),
                    worst_pct=min(delta),best_pct=max(delta)))
    if save:
        emit(folder/'trials.csv',allrows)
        emit(folder/'medians.csv',summary)
        emit(folder/'paired.csv',paired)
    return summary


if __name__=='__main__':
    ap=argparse.ArgumentParser()
    ap.add_argument('folders',nargs='+',type=Path)
    ap.add_argument('--partial',action='store_true')
    args=ap.parse_args()
    for folder in args.folders:
        print(folder,'n mode rounds p50 p95 p99 last <=1s treeMiB cpuMs spanPeak')
        for row in summarize(folder,args.partial,not args.partial):
            print(row['n'],row['mode'],row['runs'],*(round(row[k],2) for k in
                  ('p50_ms','p95_ms','p99_ms','last_ms','within_1s','tree_peak_mib','cpu_ms','concurrent')))
