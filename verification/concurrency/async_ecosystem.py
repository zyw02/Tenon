"""Run paired, closed-loop mixed Agent turns against the same input files.

The model is local replay. Rust text metrics, the DSH file reader and timeout
hook, the Claude Code PreToolUse command adapter, and the JS processes are real.
"""
import argparse
import asyncio
import csv
import gzip
import hashlib
import json
import os
import tempfile
from pathlib import Path

from run import Replay, answer, data, encode, process, summary


def prompt(i):
    return f"工单{i:04} 请读取对应工单文件，分别统计标题与正文的字符数与单词数，核对正文是否在 100 字符内。"


class Mixed(Replay):
    def __init__(self, delay, directory):
        super().__init__(delay)
        self.directory = directory

    def response(self, body):
        messages = body["messages"]
        sent = next(m["content"] for m in messages if m["role"] == "user")
        i = int(sent[2:6])
        assert sent == prompt(i)
        assert {s["function"]["name"] for s in body["tools"]} == {"aios_text_metrics", "read"}
        results = [m for m in messages if m["role"] == "tool"]
        j = len(results)
        assert j < 3 and (i, j) not in self.trace
        # A synchronous overload can be reported as a failed tool result
        # instead of a failed turn. Never replay a successful answer for it.
        if results and json.loads(results[-1]["content"])["failed"]:
            error = json.loads(results[-1]["content"])["data"]
            reply = {"choices": [{"message": {"role": "assistant",
                     "content": f"tool failure: {error}"}, "finish_reason": "stop"}]}
            return (i, j), "application/json", encode(reply).encode()
        title, document = data(i)
        if not j:
            name = "read"
            args = {"file_path": str(self.directory / f"{i}.txt")}
        else:
            read = json.loads(results[0]["content"])
            assert results[0]["tool_call_id"] == f"check-{i}-0" and not read["failed"], read
            lines = [line["text"] for line in read["data"]["lines"]]
            assert lines == [title, document], lines
            name = "aios_text_metrics"
            args = {"text": lines[1]}
        if j == 2:
            value = json.loads(results[1]["content"])
            assert results[1]["tool_call_id"] == f"check-{i}-1" and not value["failed"], value
            assert value["data"] == {"words": len(document.split()), "characters": len(document)}
            content, reason = {"content": answer(i)}, "stop"
        else:
            content = {"tool_calls": [{"type": "function", "id": f"check-{i}-{j}",
                                       "function": {"name": name, "arguments": encode(args)}}]}
            reason = "tool_calls"
        reply = {"choices": [{"message": {"role": "assistant", **content}, "finish_reason": reason}]}
        return (i, j), "application/json", encode(reply).encode()


def evaluate(result):
    stress = result["case"]["mode"] == "sync64"
    checked = result["samples"]
    if stress:
        checked = [dict(s, status="tool failure")
                   if s["status"] == "ok" and s["detail"].startswith("tool failure: ") else s
                   for s in checked]
    row = dict(**result["case"], n=result["n"], **summary(dict(result, samples=checked)))
    n = result["n"]
    load = result["load"]
    if n > 4096:
        assert result["recovery"] == answer(n)
        assert sorted(j for i, j, t0, t1 in result["recovery_trace"]
                      if i == n and t1 >= t0 > 0) == [0, 1, 2]
    else:
        assert not result.get("recovery") and not result.get("recovery_trace")
    row["recovered"] = True if n > 4096 else None
    for metric in ("VmRSS", "Threads"):
        row["group_" + metric] = max(sample.get("group_" + metric, 0)
                                     for _, sample in result["samples_os"])
    assert row["group_VmRSS"] > 0
    seen = {(i, j) for i, j, _, _ in result["trace"]}
    assert len(seen) == len(result["trace"]) and all(0 <= i < n and j in range(3) for i, j in seen)
    for sample in checked:
        stages = {j for j in range(3) if (sample["id"], j) in seen}
        if sample["status"] == "ok":
            assert stages == {0, 1, 2}
        elif stress:
            assert stages == set(range(len(stages))) and "busy" in sample["detail"]
        else:
            assert not stages
    assert all(0 <= s["observed"] <= s["issued"] <= s["submitted"] <= s["end"]
               for s in result["samples"])
    assert result["end_us"] == max(s["end"] for s in result["samples"])
    assert all(end >= start > 0 for _, _, start, end in result["trace"])
    if stress:
        assert load["refused"] == 0
    elif n <= 4096:
        assert row["ok"] == n, row
    else:
        assert row["error"] == load["refused"] > 0
        assert all("queue_full" in err for err in json.loads(row["errors"]))
    assert not load["cancelled"] and not load["expired"]
    assert load["model"]["calls"] == len(seen)
    for key in ("executor", "plugin", "files"):
        assert 2 * row["ok"] <= load[key]["calls"] <= 2 * load["admitted"]
        if not stress:
            assert load[key]["calls"] == 2 * row["ok"]
    row["tools"] = load["executor"]["calls"]
    row["loop_peak"] = load["driver"]["peak"]
    assert load["driver"]["calls"] >= row["ok"]
    assert row["loop_peak"] <= (64 if row["driver"] == "rust" else 16)
    if not stress:
        assert load["driver"]["calls"] == row["ok"]
        assert all(load[key]["rejected"] == 0 for key in
                   ("driver", "files", "claude", "deadline", "model", "executor", "plugin"))
    for key in ("files", "claude", "deadline"):
        row[key + "_calls"] = load[key]["calls"]
        row[key + "_refused"] = load[key]["rejected"]
        row[key + "_peak"] = load[key]["peak"]
        assert 1 <= load[key]["peak"] <= (8 if key == "files" else 16)
    # Legacy code also visits unsubscribed hook methods. Measure, don't
    # interpret these slot acquisitions as actual JS callbacks.
    row.update(peak_async=load["peak_async"], peak_blocking=load["peak_blocking"],
               binary_sha256=result["binary_sha256"], input_sha256=result["input_sha256"])
    if row["peak_async"]:
        assert row["peak_blocking"] == 0
        assert row["claude_calls"] == row["deadline_calls"] == 2 * row["ok"]
    else:
        assert row["peak_blocking"] > 0
    # Both builds can have an async runtime. Distinguish an actual
    # implementation comparison from the legacy blocking baseline.
    async_capable = row["variant"] == "after" or row.get("both_async", False)
    assert bool(row["peak_async"]) == (async_capable and row["mode"].startswith("io"))
    return row


async def run_case(args, directory, variant, mode, delay, n, repeat):
    replay = Mixed(delay, directory)
    server = await asyncio.start_server(replay.handler, "127.0.0.1", 0, backlog=2048)
    async with server, asyncio.timeout(1220):
        url = f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}/v1/chat/completions"
        binary = args.before if variant == "before" else args.after
        with tempfile.TemporaryDirectory() as ledger:
            db = [str(Path(ledger) / "ledger")] if args.durable else []
            result = await process(binary, "ecosystem", mode, url, directory / "tasks.json", *db,
                                   tokio_workers=args.threads, driver=args.driver)
            if db:
                durable = json.loads((Path(db[0]) / "ledger-v1.json").read_text())
                assert len(durable["turns"]) == len(durable["sessions"]) == n + (n > 4096)
                for sample in result["samples"]:
                    assert durable["turns"][str(sample["turn"])]["status"] == {
                        "state": "completed" if sample["status"] == "ok" else "failed",
                        "detail": sample["detail"]}
    assert not replay.errors, replay.errors[:2]
    result.update(case=dict(variant=variant, mode=mode, delay=delay, repeat=repeat,
                            threads_io=args.threads, durable=args.durable, driver=args.driver),
                  model_peak=replay.peak,
                  trace=[[i, j, start, end] for (i, j), (start, end) in replay.trace.items() if i != n],
                  recovery_trace=[[i,j,t0,t1] for (i,j),(t0,t1) in replay.trace.items() if i == n])
    if args.both_async:
        result["case"]["both_async"] = True
    path = args.out / f"{variant}-{mode}-{delay}-{n}-{repeat}.json.gz"
    with gzip.open(path, "wt", compresslevel=2) as out:
        json.dump(result, out, ensure_ascii=False)
    print(path.name, "peak tasks", result["load"]["max_running"], "failed",
          [s["detail"] for s in result["samples"] if s["status"] != "ok"][:1], flush=True)
    row = evaluate(result)
    return row


async def run(args):
    args.out.mkdir(parents=True, exist_ok=True)
    if args.verify:
        paths = sorted(args.out.glob("*.json.gz"))
        versions = json.loads((args.out / "versions.json").read_text())
        with (args.out / "results.csv").open() as stream:
            rows = list(csv.DictReader(stream))
        assert paths and len(paths) == len(rows)
        stored = {f"{r['variant']}-{r['mode']}-{r['delay']}-{r['n']}-{r['repeat']}.json.gz": r for r in rows}
        inputs = {}
        for path in paths:
            with gzip.open(path, "rt") as stream:
                row = evaluate(json.load(stream))
            assert row["binary_sha256"] == versions[row["variant"]]
            assert row["input_sha256"] == inputs.setdefault(row["n"], row["input_sha256"])
            assert stored[path.name] == {k: str(v) if v is not None else "" for k,v in row.items()}
        print("Verified", len(paths), "runs")
        return
    if not args.after or (not args.before and not (args.after_only or args.same_binary)):
        raise SystemExit("supply --after and a baseline --before for paired runs")
    if any(args.out.iterdir()):
        raise SystemExit("choose a new output directory to preserve earlier samples")
    if (args.rounds < 1 or args.threads < 1 or any(n < 1 or n > 9999 for n in args.sessions)
            or len(set(args.sessions)) != len(args.sessions) or any(d < 0 for d in args.delays)
            or len(set(args.delays)) != len(args.delays)):
        raise SystemExit("invalid or repeated run parameters")
    variants = [("before", "io64"), ("after", "io64")]
    if args.controls:
        variants.extend([("after", "io4"), ("before", "sync64"), ("after", "sync64")])
    if args.same_binary:
        variants = [("after", "sync4"), ("after", "io64")]
    if args.after_only:
        variants = [("after", "io64")]
    if args.driver != "rust" and not (args.after_only or args.same_binary or args.both_async):
        raise SystemExit("older JS Loop adapters do not negotiate multiplexing: use --same-binary")
    versions = {name: json.loads((Path(os.environ["AIOS_DSH_ROOT"]) / "node_modules" /
                "@deepseek-ai" / name / "package.json").read_text())["version"]
                for name in ("dsh-tool-fs", "dsh-tool-call-timeout-policy", "cordis")}
    versions.update({k: hashlib.sha256(p.read_bytes()).hexdigest()
                     for k, p in (("before", args.before), ("after", args.after)) if p})
    if not (args.same_binary or args.after_only) and versions["before"] == versions["after"]:
        raise SystemExit("identical binaries: use --same-binary for a local sync/async comparison")
    (args.out / "versions.json").write_text(encode(versions))
    with (args.out / "results.csv").open("w") as output:
        writer = None
        for n in args.sessions:
            with tempfile.TemporaryDirectory() as tmp:
                directory = Path(tmp)
                for i in range(n + (n > 4096)):
                    (directory / f"{i}.txt").write_text("\n".join(data(i)), encoding="utf-8")
                if n > 4096:
                    (directory / "tasks.recovery").write_text(prompt(n), encoding="utf-8")
                (directory / "tasks.json").write_text(encode([prompt(i) for i in range(n)]))
                for delay in args.delays:
                    for repeat in range(args.rounds):
                        sequence = variants if repeat % 2 == 0 else reversed(variants)
                        for variant, mode in sequence:
                            row = await run_case(args, directory, variant, mode, delay, n, repeat)
                            if writer is None:
                                writer = csv.DictWriter(output, fieldnames=list(row))
                                writer.writeheader()
                            writer.writerow(row)
                            output.flush()
                            print(row["ok"], "ok P95", row["p95_ms"], "ms, last",
                                  row["total_ms"], "ms", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("before", "after", "out"):
        parser.add_argument("--" + name, type=Path, required=name == "out")
    parser.add_argument("--sessions", type=int, nargs="+", default=[1, 1000])
    parser.add_argument("--delays", type=int, nargs="+", default=[25])
    parser.add_argument("--rounds", type=int, default=2)
    parser.add_argument("--threads", type=int, default=2)
    parser.add_argument("--driver", choices=("rust", "dsh", "openclaw"), default="rust")
    parser.add_argument("--durable", action="store_true")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--controls", action="store_true")
    modes.add_argument("--same-binary", action="store_true")
    modes.add_argument("--after-only", action="store_true")
    modes.add_argument("--both-async", action="store_true",
                       help="compare two async-capable builds with the same driver and limits")
    parser.add_argument("--verify", action="store_true")
    asyncio.run(run(parser.parse_args()))
