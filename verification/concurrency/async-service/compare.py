"""Run the native async service comparison on loopback, not through an Agent."""
import argparse
import asyncio
import csv
import gzip
import json
from pathlib import Path
import resource
import sys
from collections import defaultdict
from statistics import median

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from run import process, percentile


async def one(exe, n, limit, delay):
    seen = set()
    failed = []
    active = peak = 0

    async def serve(reader, writer):
        nonlocal active, peak
        try:
            key = int.from_bytes(await reader.readexactly(8), 'big')
            assert key < n and key not in seen
            seen.add(key)
            active += 1
            peak = max(active, peak)
            try:
                await asyncio.sleep(delay)
                writer.write((100000 + key).to_bytes(8, 'big'))
                await writer.drain()
            finally:
                active -= 1
        except Exception as exc:
            failed.append(str(exc))
        finally:
            writer.close()
            await writer.wait_closed()

    server = await asyncio.start_server(serve, "127.0.0.1", 0, backlog=4096)
    async with server:
        addr = "127.0.0.1:" + str(server.sockets[0].getsockname()[1])
        result = await process(exe, "io", n, limit, addr)
    ids = result["samples"]
    assert len(ids) == n and seen == set(range(n)) == {i for i, _ in ids}
    assert not failed and not active and 0 < peak <= result["peak"] <= limit
    result.update(peer_peak=peak, delay_ms=int(delay*1000))
    return result


async def main():
    p = argparse.ArgumentParser()
    p.add_argument("work", type=Path)
    p.add_argument("out", type=Path)
    p.add_argument("--rounds", type=int, default=5)
    args = p.parse_args()
    if not __debug__ or args.rounds < 1:
        p.error("use Python assertions and a positive number of rounds")
    cap = resource.getrlimit(resource.RLIMIT_NOFILE)[0]
    assert cap == resource.RLIM_INFINITY or cap >= 2100, "need file descriptors for 2000 sockets"
    results = defaultdict(list)
    sources = {k.split('/')[0]:v for v, k in (s.split() for s in
               (args.out/'binaries.sha256').read_text().splitlines())}
    with (args.out/"batches.csv").open("x") as batches:
        writer = csv.writer(batches)
        fields = ["last_ms","p95_ms","p99_ms","peak","peer_peak","queued","threads","rss_kib","cpu_pct"]
        writer.writerow(["round","build","n","limit",*fields])
        for run in range(args.rounds):
            for n,limits in [(1,[1]),(1000,[64,256,1000]),(2000,[64,256,1000,2000])]:
                for limit in limits[run%len(limits):] + limits[:run%len(limits)]:
                    for mode in (["old","new"] if run%2==0 else ["new","old"]):
                        record = await one(args.work/mode/'probe', n, limit, .25)
                        assert record["binary_sha256"] == sources[mode]
                        with gzip.open(args.out/f"{run}-{mode}-{n}-{limit}.json.gz","wt") as f:
                            json.dump(record,f)
                        ms = [t/1000 for _,t in record["samples"]]
                        row = [max(ms),percentile(ms,95),percentile(ms,99),
                               *(record[k] for k in fields[3:])]
                        writer.writerow([run,mode,n,limit,*row])
                        results[mode,n,limit].append(row)
                        batches.flush()
            print("complete round",run+1,flush=True)
    with (args.out/"median.csv").open("x") as f:
        writer = csv.writer(f)
        writer.writerow(["build","n","limit",*fields])
        for key,rows in sorted(results.items(),key=lambda pair: (pair[0][1:],pair[0][0])):
            assert len(rows)==args.rounds
            writer.writerow([*key,*(median(col) if col[0] is not None else None for col in zip(*rows))])


if __name__=="__main__":
    asyncio.run(main())
