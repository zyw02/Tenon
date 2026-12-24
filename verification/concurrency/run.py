"""Run local release probes with closed-loop answer validation. Standard library only."""
import argparse
import asyncio
from collections import Counter
import csv
import gzip
import hashlib
import json
import math
import os
from pathlib import Path
import re
import resource
import tempfile
import time


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def data(i):
    title = f"版本 {i:04} 服务升级通知" + "。" * (i % 7)
    body = (f"编号 {i:04}。" + ["北京", "南京", "深圳", "上海"][i % 4]
            + "区域服务将在周末进行例行升级，请在操作前保存文档。"
            + "维护期间请勿重复提交。 " * (i % 5 + 1) + "请留意恢复通知。" * (i // 100 % 3 + 1))
    return title, body


def prompt(i):
    title, body = data(i)
    return f"工单{i:04} 请分别统计标题和正文的字符数与单词数，核对正文是否在100字符内。\n标题 {title}\n正文 {body}"


def answer(i):
    title, body = data(i)
    return (f"工单{i:04} 标题{len(title)}字符、{len(title.split())}词，"
            f"正文{len(body)}字符、{len(body.split())}词。"
            + ("符合要求。" if len(body) <= 100 else "正文超限。"))


class Replay:
    """Use two actual tool results before generating an answer."""
    def __init__(self, delay):
        self.delay = delay
        self.trace = {}
        self.errors = []
        self.active = self.peak = 0

    def response(self, body):
        messages = body["messages"]
        sent = next(m["content"] for m in messages if m["role"] == "user")
        i = int(sent[2:6])
        assert sent == prompt(i)
        assert "aios_text_metrics" in [s["function"]["name"] for s in body["tools"]]
        results = [m for m in messages if m["role"] == "tool"]
        j = len(results)
        assert j < 3 and (i, j) not in self.trace
        for index, message in enumerate(results):
            assert message["tool_call_id"] == f"check-{i}-{index}"
            value = json.loads(message["content"])
            if not body.get("stream"):
                assert not value["failed"]
                value = value["data"]
            text = data(i)[index]
            assert value == {"words": len(text.split()), "characters": len(text)}
        if j == 2:
            action = {"content": answer(i)}
        else:
            tool = {"type": "function", "id": f"check-{i}-{j}",
                    "function": {"name": "aios_text_metrics", "arguments": encode({"text": data(i)[j]})}}
            if body.get("stream"):
                tool["index"] = 0
            action = {"tool_calls": [tool]}
        payload = {"role": "assistant", **action}
        if body.get("stream"):
            raw = encode({"choices": [{"index": 0, "delta": payload}]})
            return (i, j), "text/event-stream", f"data: {raw}\n\ndata: [DONE]\n\n".encode()
        reason = "stop" if j == 2 else "tool_calls"
        return (i, j), "application/json", encode({"choices": [{"message": payload, "finish_reason": reason}]}).encode()

    async def handler(self, reader, writer):
        try:
            while True:
                headers = await reader.readuntil(b"\r\n\r\n")
                start = time.monotonic_ns()
                assert headers.startswith(b"POST /v1/chat/completions ")
                size = int(re.search(rb"content-length:\s*(\d+)", headers.lower())[1])
                key, mime, reply = self.response(json.loads(await reader.readexactly(size)))
                self.active += 1
                self.peak = max(self.peak, self.active)
                self.trace[key] = [start, 0]
                await asyncio.sleep(self.delay / 1000)
                self.trace[key][1] = time.monotonic_ns()
                self.active -= 1
                writer.write((f"HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\n"
                              f"Content-Length: {len(reply)}\r\nConnection: keep-alive\r\n\r\n").encode() + reply)
                await writer.drain()
        except (asyncio.IncompleteReadError, ConnectionResetError):
            pass
        except Exception as error:
            self.errors.append(repr(error))
        finally:
            writer.close()


def percentile(values, p):
    return round(sorted(values)[math.ceil(len(values) * p / 100) - 1], 3) if values else None


def cpu():
    info = resource.getrusage(resource.RUSAGE_CHILDREN)
    return info.ru_utime + info.ru_stime


async def process(binary, *args, tokio_workers=None, driver="rust"):
    before = cpu()
    launched = time.monotonic()
    env = {k: v for k, v in os.environ.items()
           if k not in {"AIOS_MODEL_API_KEY", "TOKIO_WORKER_THREADS"}}
    if tokio_workers is not None:
        env["TOKIO_WORKER_THREADS"] = str(tokio_workers)
    worker_count = 2 if driver == "rust" else 3
    if args[0] == "ecosystem":
        env["AIOS_PROBE_LOOP"] = driver
    child = await asyncio.create_subprocess_exec(
        binary, *map(str, args), stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
        env=env)
    samples = []
    async def monitor():
        path = Path(f"/proc/{child.pid}/status")
        workers = set()
        while child.returncode is None:
            try:
                status = path.read_text()
            except (FileNotFoundError, ProcessLookupError):
                break
            values = re.findall(r"^(Threads|VmRSS|VmHWM):\s+(\d+)", status, re.M)
            if values:
                sample = {k: int(v) for k, v in values}
                if args[0] == "ecosystem":
                    # Direct Node workers only. Distinguish summed RSS from
                    # unique physical memory; short-lived grandchildren (the
                    # hook commands) are counted in CPU time, not in RSS.
                    try:
                        if len(workers) < worker_count:
                            for children in (path.parent / "task").glob("*/children"):
                                workers.update(children.read_text().split())
                        if len(workers) == worker_count:
                            group = [Path(f"/proc/{pid}/status").read_text() for pid in workers]
                            for key in ("VmRSS", "Threads"):
                                sample["group_" + key] = sample.get(key, 0) + sum(
                                    int(re.search(rf"^{key}:\s+(\d+)", state, re.M)[1])
                                    for state in group if key + ":" in state)
                    except (FileNotFoundError, ProcessLookupError):
                        pass
                samples.append((time.monotonic() - launched, sample))
            await asyncio.sleep(.005)

    task = asyncio.create_task(monitor())
    try:
        durable = args[0] in {"agent", "ecosystem"} and len(args) == 5
        out, err = await asyncio.wait_for(child.communicate(), timeout=1220 if durable else 200)
        duration = time.monotonic() - launched
    finally:
        if child.returncode is None:
            child.kill()
            await child.wait()
        await task
    used = cpu() - before
    if child.returncode:
        raise RuntimeError(f"{args} {err.decode()[-3000:]}")
    result = json.loads(out)
    result["binary_sha256"] = hashlib.sha256(binary.read_bytes()).hexdigest()
    result["input_sha256"] = (hashlib.sha256(Path(args[3]).read_bytes()).hexdigest()
                              if args[0] in {"agent", "ecosystem"} else None)
    result["samples_os"] = samples
    result["cpu_ms"] = round(used * 1000, 3)
    result["cpu_pct"] = round(used / duration * 100, 2)
    result["process_ms"] = round(duration * 1000, 3)
    result["threads"] = max([result["idle"]["threads"]] + [s.get("Threads", 0) for _, s in samples])
    result["rss_kib"] = max([result["after"]["hwm"]] + [s.get("VmHWM", 0) for _, s in samples])
    return result


def summary(result):
    n = result["n"]
    samples = result["samples"]
    assert len(samples) == n and {s["id"] for s in samples} == set(range(n))
    ok = [s for s in samples if s["status"] == "ok"]
    stats = result.get("trace_stats")
    if stats:
        assert all(json.loads(s["detail"]) == {
            "request": s["id"], "tasks": 1000, "steps": 4043, "tools": 5604, "failed": 239
        } for s in ok)
    else:
        assert all(s["detail"] == answer(s["id"]) for s in ok)
    assert len({s["turn"] for s in samples}) == n
    started = [s["issued"] / 1000 for s in samples]
    elapsed = [s["end"] / 1000 for s in ok]
    last = result["end_us"] / 1000
    failures = Counter(s["detail"] for s in samples if s["status"] != "ok")
    load = result["load"] or {}
    if load:
        assert load["active"] == load["pending"] == 0
        assert load["admitted"] + load["refused"] == n
        assert load["max_running"] <= 64 and load["max_waiting"] <= 4096
    return {"ok": len(ok), "error": n - len(ok), "errors": encode(failures),
            **(result.get("io") or {}),
            "id0_ms": next((s["end"] / 1000 for s in ok if s["id"] == 0), None),
            "under1s": sum(t <= 1000 for t in elapsed),
            "p50_ms": percentile(elapsed, 50), "p95_ms": percentile(elapsed, 95),
            "p99_ms": percentile(elapsed, 99), "last_ok_ms": max(elapsed, default=None),
            "total_ms": last, "ok_s": round(len(ok) * 1000 / last, 3),
            "issue_max_ms": max(started), "first_end_ms": min(s["end"] for s in samples) / 1000,
            "follow": sum(s["polls"] for s in samples), "tasks_peak": load.get("max_running"),
            "queue_peak": load.get("max_waiting"), "bytes_peak": load.get("max_bytes"),
            "queue_left": load.get("pending"), "model_peak": result["model_peak"],
            "http": len(result["trace"]), "tools": (1 if stats else 2) * len(ok),
            "tool_peak": stats["peak"] if stats else None, "poll_ms": result["poll_ms"],
            "last_submit_ms": max(s["submitted"] for s in samples) / 1000,
            "idle_kib": result["idle"]["rss"], "armed_kib": result["armed"]["rss"],
            **{k: result[k] for k in ("cpu_ms", "cpu_pct", "threads", "rss_kib", "process_ms")}}


async def agent(binary, mode, n, delay, durable, trace, *, tokio_workers=None):
    replay = Replay(delay)
    with tempfile.TemporaryDirectory() as tmp:
        tasks = Path(tmp) / "requests.json"
        if trace is not None:
            digest = hashlib.sha256(trace.read_bytes()).hexdigest()
            assert digest == "0839cadbd46e7adb8c4b737712c186f135c39dd35b943a9e3f92c7d076cd3232"
            tasks.write_text(encode([f"trace_stats {i}" for i in range(n)]))
            result = await process(binary, "agent", mode, "trace:" + str(trace.resolve()), tasks,
                                   tokio_workers=tokio_workers)
            assert result["trace_stats"]["bytes"] == 1450279
            result.update(trace_sha256=digest, model_peak=None, trace=[])
            return result
        tasks.write_text(encode([prompt(i) for i in range(n)]))
        server = await asyncio.start_server(replay.handler, "127.0.0.1", 0, backlog=2048)
        async with server:
            url = f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}/v1/chat/completions"
            ledger = [str(Path(tmp) / "ledger")] if durable else []
            result = await process(binary, "agent", mode, url, tasks, *ledger,
                                   tokio_workers=tokio_workers)
        if durable:
            directory = Path(ledger[0])
            stored = json.loads((directory / "ledger-v1.json").read_text())
            assert not (directory / "ledger-v1.next").exists()
            assert len(stored["sessions"]) == len(stored["turns"]) == n
            for s in result["samples"]:
                i, turn = s["id"], s["turn"]
                session = stored["sessions"][f"user-{i}"]
                assert session["active"] is None and session["requests"] == {f"req-{i}": turn}
                status = stored["turns"][str(turn)]["status"]
                assert status == {"state": "completed" if s["status"] == "ok" else "failed",
                                  "detail": s["detail"]}
        assert not replay.errors, replay.errors[:5]
        assert {(s["id"], j) for s in result["samples"] if s["status"] == "ok"
                for j in range(3)} == replay.trace.keys(), result["samples"][:2]
        result["trace"] = [[i, j, t, e] for (i, j), (t, e) in replay.trace.items()]
        result["model_peak"] = replay.peak
        return result


def save(out, tag, result, row, name):
    with gzip.open(out / f"{tag}.json.gz", "wt") as f:
        json.dump(result, f, ensure_ascii=False)
    with (out / f"{name}.csv").open("a") as f:
        writer = csv.DictWriter(f, fieldnames=list(row.keys()))
        if f.tell() == 0:
            writer.writeheader()
        writer.writerow(row)
    print(encode(row), flush=True)


async def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--off", type=Path, help="new binary without scheduling support")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--modes", default="before,window,pool,notify")
    parser.add_argument("--sizes", default="1,64,1000,2000")
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--delay", type=int, default=250)
    parser.add_argument("--durable", action="store_true")
    cases = parser.add_mutually_exclusive_group()
    cases.add_argument("--mechanisms", action="store_true", help="run jobs and flow fairness in isolation")
    cases.add_argument("--scale", action="store_true", help="compare three policies on the same scheduled host")
    cases.add_argument("--trace", type=Path, help="CPU workload using the archived 1,450,279-byte trace")
    options = parser.parse_args()
    if not __debug__:
        parser.error("validation requires Python assertions")
    if any(m.startswith("off") for m in options.modes.split(",")) and not options.off:
        parser.error("--off is required when comparing the off build")
    if not set(options.modes.split(",")) <= {"before", "window", "off", "off_window", "off_window4",
                                              "passive", "pool", "notify",
                                              "window4", "pool4", "notify4"}:
        parser.error("unknown mode")
    if options.durable and (options.trace or options.mechanisms or options.scale):
        parser.error("--durable applies to HTTP replay only")
    if options.rounds < 1 or options.delay < 0 or any(not 1 <= int(n) <= 10000 for n in options.sizes.split(",")):
        parser.error("invalid run parameters")
    options.out.mkdir(exist_ok=False, parents=True)
    for run in range(options.rounds):
        for n in map(int, options.sizes.split(",")):
            if options.scale:
                assert 16 < n <= 4096
                modes = ["serial", "elastic", "shared"]
                shift = run % len(modes)
                for mode in modes[shift:] + modes[:shift]:
                    result = await process(options.after, "scale", mode, n)
                    durations = [us / 1000 for us in result["samples"]]
                    assert len(durations) == sum(result["by_slot"]) == n
                    row = {"round": run, "mode": mode, "n": n,
                           "p50_ms": percentile(durations, 50), "p95_ms": percentile(durations, 95),
                           "p99_ms": percentile(durations, 99), "last_ms": max(durations),
                           "ok_s": round(n * 1000 / max(durations), 3),
                           **{k: result[k] for k in ("width", "peak", "ready", "queued", "back_to",
                                                     "expand_us", "shrink_us", "cpu_ms", "cpu_pct",
                                                     "threads", "rss_kib")}}
                    save(options.out, f"{run}-scale-{mode}-{n}", result, row, "scale")
                continue
            if options.mechanisms:
                assert 16 < n <= 4096
                for case in ["jobs", "fair"]:
                    order = [("before", options.before), ("pool", options.after)]
                    if case == "fair":
                        order.append(("replicas", options.after))
                    shift = run % len(order)
                    for mode, binary in order[shift:] + order[:shift]:
                        result = await process(binary, case, mode, n)
                        durations = [us / 1000 for _, _, us in result["samples"]]
                        minority = [us / 1000 for _, small, us in result["samples"] if small]
                        assert len(durations) == result["events"] == n
                        row = {"round": run, "case": case, "mode": mode, "n": n,
                               "p50_ms": percentile(durations, 50), "p95_ms": percentile(durations, 95),
                               "p99_ms": percentile(durations, 99), "last_ms": max(durations),
                               "ok_s": round(n * 1000 / max(durations), 3),
                               "minority_p95_ms": percentile(minority, 95),
                               "peak": result["peak"], "events": result["events"],
                               **{k: result[k] for k in ("cpu_ms", "cpu_pct", "threads", "rss_kib")}}
                        save(options.out, f"{run}-{case}-{mode}-{n}", result, row, "mechanisms")
                continue
            modes = options.modes.split(",")
            shift = run % len(modes)
            for mode in modes[shift:] + modes[:shift]:
                binary = options.before if mode in {"before", "window", "window4"} else options.after
                if mode.startswith("off"):
                    binary = options.off
                result = await agent(binary, mode.removeprefix("off_"), n, options.delay,
                                     options.durable, options.trace)
                row = {"round": run, "mode": mode, "n": n, "delay": None if options.trace else options.delay,
                       "durable": options.durable,
                       **summary(result)}
                if mode.endswith("4") and result["load"]:
                    assert row["tasks_peak"] <= 4
                save(options.out, f"{run}-{mode}-{n}", result, row, "sessions")


if __name__ == "__main__":
    asyncio.run(main())
