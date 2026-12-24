#!/usr/bin/env python3
"""Experiment 1, one unmodified process tree per trial. Linux only."""
from pathlib import Path
import argparse
import gzip
import hashlib
import json
import os
import platform
import random
import signal
import subprocess
import time
import selectors
from contextlib import contextmanager

HERE = Path(__file__).resolve().parent
KERNEL = HERE.parents[2]
SOURCE = KERNEL.parent / "agentcore-instance-check"
INPUT = SOURCE / "trace/sample.json"
SHA = '0839cadbd46e7adb8c4b737712c186f135c39dd35b943a9e3f92c7d076cd3232'
CGR = Path('/sys/fs/cgroup') / Path('/proc/self/cgroup').read_text().strip().split('::')[-1].lstrip('/')
DIRECT = ('stock','step4','perSource4','shared4','hook4')
GATED = ('rustRead4','rustEntry4','rustBoth4','rust16Read4')
LATE = ('jsLateFifo','jsLateFair','rustLateFifo','rustLateFair')
MIX = {'mix-host':(0,0,8), 'mix-target':(0,4,8), 'mix-global':(4,0,8),
       'mix-fair':(4,0,8), 'mix-both':(4,4,8)}

# Native JS controls use exactly the same session driver as its worker form.
# For AIOS controls both the negotiated window and the per-target IPC window
# are kept at 2048. Each arm changes only the selected service schedules.
def arms(kind, mode):
    if mode in MIX:
        assert kind == 'read'
        return MIX[mode]
    if mode in ('open','direct','flowsOpen'):
        return (0, 0, 2048)
    if mode == 'flows4':
        return (4, 0, 2048)
    if mode == 'legacy':
        return (0, 0, 1)
    if mode == 'ipc4':
        return (0, 0, 4)
    if mode == 'tokio4':
        assert kind in ('read','rust','ts')
        return (4, 4, 2048)
    if mode == 'serial4':
        return (4, 1, 2048)
    for label in ('entry', 'tool', 'both'):
        if mode.startswith(label):
            cap = int(mode.removeprefix(label))
            assert 0 < cap <= 2048
            return (cap if label != 'tool' else 0, cap if label != 'entry' else 0, 2048)
    raise ValueError((kind, mode))


def variants(group):
    common = ['open', 'tool4', 'entry4', 'both4']
    return {
        'dsh': ['native', 'node4', 'open', 'entry4'],
        'rust': ['direct'] + common,
        'ts': common + ['legacy'],
        'read': common + ['legacy'],
        'sweep': ['entry1','entry4','entry16','entry64','entry256'],
        'origins': [*DIRECT, 'flowsOpen','flows4'],
        'native': [*DIRECT,*GATED],
        'fairness': list(LATE),
        'tokio': ['both4','tokio4'],
        'neighbors': list(MIX),
    }[group]


def status(pid):
    if not pid:
        return 0, 0
    with open(f'/proc/{pid}/status') as f:
        fields = {l.split(':')[0]: int(l.split()[1]) for l in f
                  if l.startswith(('Threads:', 'VmRSS:'))}
    return fields['VmRSS'], fields['Threads']


def memory_events():
    p = CGR / 'memory.events'
    return p.read_text() if p.exists() else None


@contextmanager
def supervise(argv, log, env):
    with log.open("x") as err:
        proc = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=err, env=env,
                                cwd=SOURCE, start_new_session=True, text=True)
        try:
            yield proc
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()


def run_one(args, env, k, mode, n, tag, i):
    raw = args.out / 'raw'
    path = raw / (tag + '.json')
    base = mode == 'native' or mode.startswith('node') or mode in DIRECT or mode in GATED or mode in LATE
    guard_host = mode in GATED or mode in LATE[2:]
    if base:
        assert k == 'dsh'
        width = mode.removeprefix('node')
        cmd = [env['AIOS_NODE'], str(HERE / 'dsh-sessions.mjs'), env['AIOS_DSH_ROOT'],
               env['EXP_READ'], str(n), width, str(path)]
        if guard_host:
            cmd = [env['BIN'], 'guard', *cmd]
    else:
        cmd = [env['BIN'], k, str(n), *map(str, arms(k,mode)), mode, str(path)]
    t0 = time.monotonic()
    memory = memory_events()
    log = args.out / 'logs' / (tag + '.log')
    with supervise(cmd, log, env) as proc:
        with selectors.DefaultSelector() as sel:
            sel.register(proc.stdout, selectors.EVENT_READ)
            if not sel.select(75):
                raise RuntimeError('setup timeout ' + tag)
        start = proc.stdout.readline().split()
        if len(start) != 3 or start[0]!='READY' or int(start[1])!=proc.pid:
            raise RuntimeError((cmd, start, log.read_text()[-1700:]))
        child = int(start[2])
        assert bool(child) == ((not base and k != 'rust') or guard_host)
        samples = []
        while proc.poll() is None:
            if time.monotonic() - t0 > 180:
                raise RuntimeError('watchdog timeout ' + tag)
            try:
                stamp = time.monotonic_ns()
                parent_rss, pt = status(proc.pid)
                node_rss, nt = status(child)
                samples.append([stamp, parent_rss, node_rss, pt, nt])
            except (KeyError, ProcessLookupError, FileNotFoundError):
                pass  # process exiting; never invent an RSS of zero
            time.sleep(.005)
        rc = proc.wait()
        if rc:
            raise RuntimeError((tag, rc, log.read_text()[-1900:]))
    assert not child or not Path(f'/proc/{child}').exists(), ('worker not reaped',child)
    data = json.loads(path.read_bytes())
    assert n == data['n'] == data['correct'], tag
    data.update(tag=tag, sample=samples, plugin=k, mode=mode, round=i, direct_node=base,
                memory_before=memory, memory_after=memory_events())
    aux = path.with_suffix('.json.' + k)
    if k in ('ts','dsh'):
        data['native_record'] = json.loads(aux.read_bytes())
    if guard_host:
        guard = path.with_suffix('.json.guard')
        data['guard'] = json.loads(guard.read_bytes())
        data['child_cpu_ns'] = data['cpu_ns']
        data['cpu_ns'] = data['guard']['cpu_ns']
    with gzip.open(path.with_suffix('.json.gz'), 'xt', compresslevel=2) as f:
        json.dump(data,f,separators=(',',':'))
    # Never delete pre-existing files. Only pack files produced by this trial.
    path.unlink()
    if k in ('ts','dsh'):
        aux.unlink()
    if guard_host:
        guard.unlink()
    t = sorted((r['end']-data['at'])/1e6 for r in data['rows'])
    print(tag, f"{data['correct']}/{n}", "P50/P95/last",
          *(round(t[max(0,(n*p+99)//100-1)],2) for p in (50,95,100)),flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('out', type=Path)
    parser.add_argument('--kind', choices=['rust','ts','dsh','read'],required=True)
    parser.add_argument('--group',choices=['rust','ts','dsh','read','sweep','origins','neighbors','native','tokio','fairness'])
    parser.add_argument('--modes', nargs='+')
    parser.add_argument('--rounds',type=int,default=10)
    parser.add_argument('--counts',type=int,nargs='+',default=[1,1000])
    parser.add_argument('--seed',type=int,default=4101)
    args = parser.parse_args()
    assert len(INPUT.read_bytes())==1_450_279 and hashlib.sha256(INPUT.read_bytes()).hexdigest()==SHA
    assert min(args.counts)>=1 and max(args.counts)<=2000 and args.rounds >= 1
    assert args.group != 'neighbors' or (args.kind == 'read' and min(args.counts)>20)
    assert args.group not in ('origins','native') or args.kind == 'dsh'
    assert args.group!='fairness' or (args.kind=='dsh' and min(args.counts)>20)
    args.out=args.out.resolve()
    args.out.mkdir(parents=True)
    for folder in ('logs','raw'):
        (args.out/folder).mkdir()
    env = os.environ.copy()
    for key in ('BIN','AIOS_NODE','AIOS_DSH_ROOT'):
        env[key] = str(Path(env[key]).absolute())
    sample = args.out / 'index.txt'
    sample.write_text(''.join(f'trace-line-{i:05d}\n' for i in range(2000)))
    env['EXP_READ'] = str(sample)
    modes = args.modes or variants(args.group or args.kind)
    schedule=[]
    rng = random.Random(args.seed)
    for i in range(args.rounds):
        for n in args.counts:
            if i%2==0:
                order = list(modes)
                rng.shuffle(order)
            # Pair adjacent rounds in reverse order. Maintain separate orders by N.
            if i%2==0:
                if n==args.counts[0]:
                    pairs = {}
                pairs[n] = order
            else:
                order = list(reversed(pairs[n]))
            for mode in order:
                tag=f'{i:02d}-{n}-{mode}'
                schedule.append([args.kind,mode,n,tag,i])
    files=[Path(env['BIN']),INPUT,SOURCE/'src/lib.rs',SOURCE/'src/bin/stages.rs',Path(env['AIOS_NODE']),
           HERE/'dsh-sessions.mjs',HERE/'dsh-origins.mjs',HERE/'native-mix.mjs',HERE/'trace-stats.mts',HERE/'dsh/package-lock.json',
           KERNEL/'agent/adapters/dsh-runtime.mjs',KERNEL/'agent/adapters/peer.mjs',
           KERNEL/'agent/adapters/dsh-admission.mjs',sample]
    evidence = dict(inputs={str(f):hashlib.sha256(f.read_bytes()).hexdigest() for f in files},
        kernel=platform.release(),cpu=sorted(os.sched_getaffinity(0)),
        ram=Path('/proc/meminfo').read_text().splitlines()[0],
        node=subprocess.check_output([env['AIOS_NODE'],'-v'],text=True).strip(),
        clock_ticks=os.sysconf('SC_CLK_TCK'),start=time.time(),schedule=schedule)
    (args.out/'plan.json').write_text(json.dumps(evidence,indent=2))
    for case in schedule:
        run_one(args,env,*case)


if __name__ == '__main__':
    main()
