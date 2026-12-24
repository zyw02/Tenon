"""One host process per comparison arm. The HTTP peer and /proc observer stay outside it."""

import argparse
import asyncio
import csv
import gzip
import hashlib
import json
import math
import os
import re
import tempfile
import time
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
ARMS = (
    "off",
    "auto",
    "pool",
    "both",
    "front-off",
    "front-on",
    "front-pool-off",
    "front-pool-on",
    "mount-off",
    "mount-on",
    "mount-catalog",
    "mount-tool",
    "mount-both",
    "notice",
)


def encoded(o):
    return json.dumps(o, ensure_ascii=False, separators=(",", ":"))


def time_us():
    return time.monotonic_ns() // 1000


def item(i, part):
    if not part:
        return f"区域 {i:06} 业务变更通知" + "。" * (i % 11)
    return (
        f"编号 {i:06}。"
        + ("南京", "广州", "北京", "上海")[i % 4]
        + "的服务即将升级，请在操作前保存文档。"
        + "维护期间请勿重复提交。 " * (i % 9 + 1)
    )


def file_line(n):
    return f"ticket {n:03} region {n % 8} priority {n % 5}"


def prompt(i, kind):
    if kind == "dsh":
        return f"请求{i:06} 读取值班记录中第 {i % 64 + 1} 和 {i % 64 + 65} 行的内容，按序返回。"
    return f"请求{i:06} 核对通知标题和正文的字符数及词数。\n标题 {item(i, 0)}\n正文 {item(i, 1)}"


def expected(i, kind):
    if kind == "dsh":
        return f"{i} {file_line(i % 64 + 1)} / {file_line(i % 64 + 65)}"
    return f"{i} " + " / ".join(
        f"{len(item(i, j))}字符 {len(item(i, j).split())}词" for j in (0, 1)
    )


class Model:
    """Validate the tool arguments, IDs and actual tool outputs on the wire."""

    def __init__(self, plan, fixture, kind, ms, hold, cap):
        self.kind, self.ms, self.hold, self.cap = kind, ms, hold, cap
        self.fixture = str(fixture)
        self.inputs = [s for w in plan["waves"] for s in w["inputs"]]
        self.trace = [[] for _ in self.inputs]
        self.errors = []
        self.active = self.peak = self.denied = 0
        self.release = None

    def response(self, body):
        assert body["model"] == "fixture" and not body.get("stream")
        messages = body["messages"]
        users = [m["content"] for m in messages if m["role"] == "user"]
        assert len(users) == 1
        i = int(users[0][2:8])
        assert users[0] == self.inputs[i]
        results = [m for m in messages if m["role"] == "tool"]
        j = len(results)
        assert 0 <= j <= 2 and len(self.trace[i]) == j, (i, j, len(self.trace[i]))
        name = "read" if self.kind == "dsh" else "aios_text_metrics"
        assert name in [t["function"]["name"] for t in body["tools"]]
        for p, m in enumerate(results):
            assert m["tool_call_id"] == f"req-{i}-{p}"
            result = json.loads(m["content"])
            if result.get("failed"):
                return (
                    i,
                    j,
                    {
                        "role": "assistant",
                        "content": "tool_failure " + encoded(result)[:320],
                    },
                )
            value = result["data"]
            if self.kind == "dsh":
                assert value["lines"][0]["text"] == file_line(i % 64 + 1 + p * 64), str(
                    value
                )[:180]
            else:
                text = item(i, p)
                assert value == {"words": len(text.split()), "characters": len(text)}
        if j == 2:
            return i, j, {"role": "assistant", "content": expected(i, self.kind)}
        arguments = (
            {"file_path": self.fixture, "offset": i % 64 + 1 + 64 * j, "limit": 1}
            if self.kind == "dsh"
            else {"text": item(i, j)}
        )
        tool = {
            "type": "function",
            "id": f"req-{i}-{j}",
            "function": {"name": name, "arguments": encoded(arguments)},
        }
        return i, j, {"role": "assistant", "tool_calls": [tool]}

    async def serve(self, reader, writer):
        try:
            while True:
                hdr = await reader.readuntil(b"\r\n\r\n")
                t = time_us()
                assert hdr.startswith(b"POST /v1/chat/completions ")
                size = int(re.search(rb"content-length:\s*(\d+)", hdr.lower())[1])
                obj = json.loads(await reader.readexactly(size))
                i, _j, data = self.response(obj)
                limited = bool(self.cap and self.active >= self.cap)
                rec = [t, None, 429 if limited else 200]
                self.trace[i].append(rec)
                if limited:
                    self.denied += 1
                    status = "429 Too Many Requests"
                    payload = b'{"error":{"message":"model limit"}}'
                else:
                    self.active += 1
                    self.peak = max(self.peak, self.active)
                    if self.release is None:
                        self.release = t + self.hold * 1000
                    try:
                        await asyncio.sleep(
                            max(self.ms / 1000, (self.release - time_us()) / 1_000_000)
                        )
                    finally:
                        self.active -= 1
                    status = "200 OK"
                    reason = "tool_calls" if "tool_calls" in data else "stop"
                    payload = encoded(
                        {"choices": [{"message": data, "finish_reason": reason}]}
                    ).encode()
                rec[1] = time_us()
                writer.write(
                    (
                        f"HTTP/1.1 {status}\r\nContent-Type: application/json\r\n"
                        f"Content-Length: {len(payload)}\r\nConnection: keep-alive\r\n\r\n"
                    ).encode()
                    + payload
                )
                await writer.drain()
        except (asyncio.IncompleteReadError, ConnectionResetError, BrokenPipeError):
            pass
        # Surface any failed validation in the initiating task after the
        # client disconnects. A failed fixture invalidates the entire run.
        except Exception as e:  # noqa: BLE001
            self.errors.append(repr(e))
        finally:
            writer.close()


def status(pid):
    try:
        info = Path(f"/proc/{pid}/status").read_text()
        rss = int(re.search(r"VmRSS:\s*(\d+)", info)[1])
        threads = int(re.search(r"Threads:\s*(\d+)", info)[1])
        return rss, threads
    except (FileNotFoundError, ProcessLookupError, TypeError):
        return 0, 0


async def watch_process(proc, worker):
    samples = []
    children = set()
    while proc.returncode is None:
        rss, threads = status(proc.pid)
        wrss = wth = wticks = 0
        if worker:
            try:
                if not children:
                    children.update(
                        Path(f"/proc/{proc.pid}/task/{proc.pid}/children")
                        .read_text()
                        .split()
                    )
                for child in children:
                    r, t = status(child)
                    wrss += r
                    wth += t
                    s = Path(f"/proc/{child}/stat").read_text().split()
                    wticks += int(s[13]) + int(s[14])
            except (FileNotFoundError, ProcessLookupError):
                pass
        samples.append([time_us(), rss, threads, wrss, wth, wticks])
        await asyncio.sleep(0.003)
    return samples


def q(a, f):
    return round(sorted(a)[math.ceil(len(a) * f) - 1], 4) if a else None


def summary(raw):
    rows = []
    for wave in raw["result"]["waves"]:
        jobs = wave["rows"]
        n = len(jobs)
        assert len({r["id"] for r in jobs}) == n
        first = wave["start"]
        last = max(r["end"] for r in jobs)
        delays = [(r["end"] - r["start"]) / 1e3 for r in jobs if r["status"] == "ok"]
        fail = [(r["end"] - r["start"]) / 1e3 for r in jobs if r["status"] != "ok"]
        issued = [(r["issued"] - r["start"]) / 1e3 for r in jobs]
        gate = [
            (r["entered"] - r["start"]) / 1e3
            for r in jobs
            if r["entered"] and r["status"] == "ok"
        ]
        submit = [(r["submitted"] - r["start"]) / 1e3 for r in jobs if r["submitted"]]
        req_ts = [
            (r["http"][0][0] - r["start"]) / 1e3
            for r in jobs
            if r["http"] and r["status"] == "ok"
        ]
        model_ms = [
            sum(b - a for a, b, status in r["http"]) / 1e3
            for r in jobs
            if r["status"] == "ok"
        ]
        host_tail = [
            (r["end"] - r["http"][-1][1]) / 1e3
            for r in jobs
            if r["http"] and r["status"] == "ok"
        ]
        errs = Counter(r["detail"][:130] for r in jobs if r["status"] != "ok")
        assert all(r["end"] >= r["start"] for r in jobs)
        assert len({r["turn"] for r in jobs if r["turn"] is not None}) == sum(
            r["turn"] is not None for r in jobs
        )
        samples = [s for s in raw["samples"] if first <= s[0] <= last]
        peak = max(
            [s[1] for s in samples] + [wave["after"]["rss"], wave["armed"]["rss"]]
        )
        threads = max(
            [s[2] for s in samples]
            + [wave["after"]["threads"], wave["armed"]["threads"]]
        )
        subtree = max([s[1] + s[3] for s in samples] + [peak])
        subthreads = max([s[2] + s[4] for s in samples] + [threads])
        worker_ms = (
            (
                max([s[5] for s in samples] + [0])
                - min([s[5] for s in samples], default=0)
            )
            * 1000
            / os.sysconf("SC_CLK_TCK")
        )
        cpu_ms = wave["cpu_us"] / 1000
        per = cpu_ms / len(delays) if delays else None
        elapsed = (last - first) / 1e3
        load = wave["load"]
        resident = int(raw["kind"] == "dsh")
        assert load["managed"] == resident and not load["waiting"] and not load["calls"]
        for k in ("entry", "tool", "model", "pool", "gateway"):
            if load[k]:
                baseline = (wave.get("baseline", {}).get(k) or {}).get("running", 0)
                assert load[k]["running"] == baseline and not load[k]["queued"]
        events = sorted(
            (t, c)
            for r in jobs
            for a, b, status in r["http"]
            if status == 200
            for (t, c) in [(a, 1), (b, -1)]
        )
        act = max_http = 0
        for _, d in events:
            act += d
            max_http = max(max_http, act)
        assert act == 0
        arrivals_end = max(r["start"] for r in jobs)
        done_early = sum(r["end"] <= arrivals_end and r["status"] == "ok" for r in jobs)
        count = len(delays)
        out = {
            "arm": raw["mode"],
            "kind": raw["kind"],
            "rep": raw["rep"],
            "case": raw["case"],
            "wave": wave["name"],
            "n": n,
            "ms": raw["ms"],
            "hold_ms": raw["hold"],
            "ok": count,
            "failed": len(fail),
            "wrong": sum(r["status"] == "wrong" for r in jobs),
            "pct": round(100 * count / n, 3),
            "elapsed_ms": round(elapsed, 4),
            "qps": round(count * 1000 / elapsed, 3),
            "p50": q(delays, 0.50),
            "p95": q(delays, 0.95),
            "p99": q(delays, 0.99),
            "max_ms": max(delays, default=None),
            "p95fail": q(fail, 0.95),
            "worst_ms": max(delays + fail),
            "issued_p95": q(issued, 0.95),
            "issued_max": max(issued),
            "gateway_p95": q(gate, 0.95),
            "submitted_max": max(submit, default=None),
            "before_model_p95": q(req_ts, 0.95),
            "http_ms_p95": q(model_ms, 0.95),
            "tail_p95": q(host_tail, 0.95),
            "within_1s": sum(t <= 1000 for t in delays),
            "within_2s": sum(t <= 2000 for t in delays),
            "within_3s": sum(t <= 3000 for t in delays),
            "cpu_ms": round(cpu_ms, 3),
            "cpu_pct": round(cpu_ms * 100 / elapsed, 3),
            "cpu_per": round(per, 4) if per else None,
            "idle_kib": raw["result"]["idle"]["rss"],
            "peak_kib": peak,
            "hwm_kib": wave["after"]["hwm"],
            "tree_kib": subtree,
            "threads": threads,
            "tree_threads": subthreads,
            "worker_ms": worker_ms,
            "managed": wave["peak"][0],
            "max_queue": wave["peak"][1],
            "pool_peak": (load["pool"] or {}).get("max_active"),
            "pool_backlog": (load["pool"] or {}).get("max_queue"),
            "front_backlog": (load["gateway"] or {}).get("max_queue"),
            "tool_running": (load["tool"] or {}).get("max_active"),
            "tool_reject": (load["tool"] or {}).get("rejected"),
            "http_peak": max_http,
            "http_requests": sum(len(r["http"]) for r in jobs),
            "count_polls": sum(r["polls"] for r in jobs),
            "after_kib": wave["after"]["rss"],
            "settled_ms": round((wave["drained"] - last) / 1000, 4),
            "arrivals_ms": round((arrivals_end - first) / 1000, 4),
            "waiting_at_end": n - sum(r["end"] <= arrivals_end for r in jobs),
            "steady_ok": done_early,
            "errors": encoded(errs),
        }
        rows.append(out)
    return rows


async def run_one(args, mode, spec, rep, name, out, fixture, directory):
    tag = f"{name}-{rep:02}-{mode}"
    dest = out / (tag + ".json.gz")
    if dest.exists():
        with gzip.open(dest, "rt") as f:
            return summary(json.load(f))
    kind = args.kind
    plan = {"mode": mode, "workload": kind, "waves": []}
    count = 0
    for label, n, step, pause in spec:
        plan["waves"].append(
            {
                "name": label,
                "inputs": [prompt(i, kind) for i in range(count, count + n)],
                "step_us": step,
                "pause_ms": pause,
            }
        )
        count += n
    if args.disk:
        plan["durable"] = str(directory / (tag + ".ledger"))
    peer = Model(plan, fixture, kind, args.delay, args.hold, args.model_cap)
    server = await asyncio.start_server(
        peer.serve, "127.0.0.1", 0, backlog=1024, limit=2**20
    )
    port = server.sockets[0].getsockname()[1]
    plan["endpoint"] = f"http://127.0.0.1:{port}/v1/chat/completions"
    planfile = directory / "input.json"
    planfile.write_text(encoded(plan))
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("AIOS_MODEL_API_KEY", "TOKIO_WORKER_THREADS")
    }
    env["AIOS_DSH_ADAPTER"] = str(HERE.parents[2] / "agent/adapters/dsh-runtime.mjs")
    async with server:
        child = await asyncio.create_subprocess_exec(
            str(args.exe),
            str(planfile),
            env=env,
            cwd=directory,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        observer = asyncio.create_task(watch_process(child, kind == "dsh"))
        try:
            stdout, stderr = await asyncio.wait_for(
                child.communicate(), timeout=args.timeout
            )
        finally:
            if child.returncode is None:
                child.kill()
                await child.wait()
            samples = await observer
    if child.returncode != 0 or peer.errors:
        (out / (tag + ".err")).write_bytes(
            stderr + b"\n" + encoded(peer.errors).encode()
        )
        raise RuntimeError(
            (tag, child.returncode, stderr.decode()[-800:], peer.errors[:2])
        )
    result = json.loads(stdout)
    assert (
        result["mode"] == mode
        and result["retired_pending"] == 0
        and len(result["waves"]) == len(spec)
    )
    for w in result["waves"]:
        for row in w["rows"]:
            i = row["id"]
            row["http"] = peer.trace[i]
            if row["status"] == "ok" and (
                row["detail"] != expected(i, kind) or len(peer.trace[i]) != 3
            ):
                row["status"] = (
                    "tool-error"
                    if row["detail"].startswith("tool_failure ")
                    else "wrong"
                )
    raw = {
        "mode": mode,
        "kind": kind,
        "ms": args.delay,
        "hold": args.hold,
        "cap": args.model_cap,
        "case": name,
        "rep": rep,
        "inputs_sha256": hashlib.sha256(encoded(plan["waves"]).encode()).hexdigest(),
        "peak": peer.peak,
        "http_429": peer.denied,
        "samples": samples,
        "result": result,
        "stderr": stderr.decode()[-1500:],
    }
    rows = summary(raw)
    with gzip.open(dest.with_suffix(".tmp"), "wt", compresslevel=2) as f:
        json.dump(raw, f, ensure_ascii=False)
    dest.with_suffix(".tmp").replace(dest)
    return rows


def specs(opt):
    for number in map(int, opt.sizes.split(",")):
        interval = round(1_000_000 / opt.rate) if opt.rate else 0
        wave = [("load", number, interval, 0)]
        if opt.recover:
            wave.extend([("probe", 1, 0, 0), ("recovery", 32, 0, 1250)])
        if opt.repeat_waves:
            wave = [
                (f"load{i}", number, interval, 0) for i in range(opt.repeat_waves)
            ] + [("probe", 1, 0, 0), ("recovery", 32, 0, 1250)]
        yield f"w{number}-r{opt.rate}", wave


async def main():
    p = argparse.ArgumentParser()
    p.add_argument("exe", type=Path)
    p.add_argument("out", type=Path)
    p.add_argument("--arms", default="off,auto,pool,both")
    p.add_argument("--sizes", default="1,64,65,1000")
    p.add_argument("--reps", type=int, default=1)
    p.add_argument("--delay", type=int, default=50)
    p.add_argument("--hold", type=int, default=0)
    p.add_argument("--kind", choices=("native", "dsh"), default="native")
    p.add_argument("--model-cap", type=int, default=0)
    p.add_argument("--rate", type=int, default=0)
    p.add_argument("--recover", action="store_true")
    p.add_argument("--repeat-waves", type=int, default=0)
    p.add_argument("--disk", action="store_true")
    p.add_argument("--timeout", type=int, default=240)
    args = p.parse_args()
    if not __debug__:
        p.error("run without -O so response checks are active")
    if (
        args.reps < 1
        or args.timeout < 1
        or min(args.rate, args.delay, args.hold, args.model_cap, args.repeat_waves) < 0
    ):
        p.error("invalid repetition count, timeout, delay or rate")
    if args.rate > 1_000_000 or any(
        not size.isdecimal()
        or not 0 < int(size)
        or int(size) * max(args.repeat_waves, 1) + 33 > 1_000_000
        for size in args.sizes.split(",")
    ):
        p.error("invalid rate, wave size or request ID too long")
    args.exe = args.exe.resolve()
    args.out = args.out.resolve()
    args.out.mkdir(parents=True, exist_ok=True)
    arms = args.arms.split(",")
    if len(arms) != len(set(arms)) or not all(m in ARMS for m in arms):
        p.error("unknown or duplicate control")
    if args.disk and args.kind != "native":
        p.error("the durable storage comparison uses the native tool")
    if any(m.startswith("mount-") for m in arms) and args.kind != "dsh":
        p.error("mount controls require --kind dsh")
    metadata = {
        **vars(args),
        "exe": str(args.exe),
        "out": str(args.out),
        "sha256": hashlib.sha256(args.exe.read_bytes()).hexdigest(),
    }
    meta = args.out / "config.json"
    if meta.exists():
        assert json.loads(meta.read_text()) == metadata
    else:
        meta.write_text(encoded(metadata))
    with (
        tempfile.TemporaryDirectory(prefix="aios-ab-") as scratch,
        (args.out / "samples.csv").open("w") as fp,
    ):
        root = Path(scratch)
        fixture = root / "shift.txt"
        fixture.write_text("".join(file_line(i) + "\n" for i in range(1, 129)))
        writer = None
        for index, (name, spec) in enumerate(specs(args)):
            for rep in range(1, args.reps + 1):
                shift = (index + rep - 1) % len(arms)
                order = arms[shift:] + arms[:shift]
                if ((index + rep - 1) // len(arms)) % 2:
                    order.reverse()
                for mode in order:
                    for row in await run_one(
                        args, mode, spec, rep, name, args.out, fixture, root
                    ):
                        if not writer:
                            writer = csv.DictWriter(fp, fieldnames=row)
                            writer.writeheader()
                        writer.writerow(row)
                        fp.flush()
                        print(
                            f"{mode} {name} #{rep} {row['wave']} {row['ok']}/{row['n']} "
                            f"p95={row['p95']} end={row['elapsed_ms']} cpu={row['cpu_ms']} "
                            f"http={row['http_peak']} q={row['pool_backlog']}/{row['front_backlog']} "
                            f"rss={row['tree_kib']} errors={row['errors'][:100]}",
                            flush=True,
                        )


if __name__ == "__main__":
    asyncio.run(main())
