"""Compare two placements of the same SDK plugin; no external model or keys."""
from contextlib import contextmanager
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import random
import sys
import threading

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from restart import (BINS, await_reclaim, call, children, describe, echo, follow, instance,
                     mapped, ms, now, request, snapshot, write)


class Model(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        last = body["messages"][-1]
        if last["role"] == "tool":
            reply = {"content": last["content"]}
            reason = "stop"
        else:
            text = last["content"]
            assert text in ("blocked", "pinned", "live echo") or text.startswith("touch-"), text
            name = "echo"+text[6:] if text.startswith("touch-") else "echo"
            if text == "pinned":
                name = getattr(self.server, "pinned_tool", name)
                self.server.entered.set()
                assert self.server.release.wait(10)
            reply = {"tool_calls": [{"id": "invoke-echo", "type": "function",
                      "function": {"name": name, "arguments": json.dumps({"text": text})}}]}
            reason = "tool_calls"
        result = json.dumps({"choices": [{"message": reply, "finish_reason": reason}]}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(result)))
        self.send_header("Content-Type", "application/json")
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(result)

    def log_message(self, *_):
        pass


@contextmanager
def model():
    with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        server.entered = threading.Event()
        server.release = threading.Event()
        server.requests = []
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.release.set()
            server.shutdown()
            thread.join()


def blocked(process, key):
    result = json.loads(follow(process, call(process, key, "blocked", key)))
    assert result == {"failed": True, "data": "blocked by counter"}, result


def run(server, kind):
    server.entered.clear()
    server.release.clear()
    with instance(server, kind) as host:
        if kind == "worker":
            host.new["hooks"] = ["counter"]
            host.config["workers"][0]["capabilities"] = ["tool", "guard_tool"]
            write(host.profile, host.config)
        boot, view = host.start()
        proc = host.p
        original = proc.pid
        kids, maps = children(proc), mapped(proc)
        assert (len(kids), len(maps)) == ((1,0) if kind == "worker" else (0,1))
        row = {"boot_ms": boot, "initial": snapshot(proc)}
        blocked(proc, "before")
        echo(proc, "native", "v1", key="first")
        row["active"] = snapshot(proc)
        ticket = call(proc, "pinned-request", "pinned", "pinned-session")
        try:
            assert server.entered.wait(5)
            host.publish("v2")
            commit, ready = host.live(view)
            row.update(commit_ms=commit, ready_ms=ready)
            assert len(children(proc) if kind == "worker" else mapped(proc)) == 2
            row["overlap"] = snapshot(proc)
            t = now()
            echo(proc, "native", "v2", key="new", session="independent")
            row["probe_ms"] = ms(t)
            blocked(proc, "after")
            assert not server.release.is_set()
        finally:
            server.release.set()
        old = json.loads(follow(proc,ticket))
        assert old == {"failed":False,"data":{"version":"v1","calls":2}}, old
        row["reclaim_after_old_ms"] = await_reclaim(proc,kind,kids,maps)
        row["settled"] = snapshot(proc)
        kids, maps = children(proc), mapped(proc)
        rev = request(proc,"inspect")["revision"]
        result = request(proc,"rollback_code",expected_revision=rev)
        assert result["changed"] == ["counter"]
        echo(proc,"native","v1",key="rollback",session="next")
        await_reclaim(proc,kind,kids,maps)
        assert proc.pid == original
        host.stop()
        assert not list(host.cache.iterdir())
        return row


def summarize(rows):
    dimensions = ("boot_ms","commit_ms","ready_ms","probe_ms","reclaim_after_old_ms")
    phases = ("initial", "active", "overlap", "settled")
    stats = {}
    for kind, trials in rows.items():
        detail = {key:describe([r[key] for r in trials]) for key in dimensions}
        for phase in phases:
            for field in ("pss_kib","threads","children"):
                detail[phase+"_"+field] = describe([r[phase][field] for r in trials])
        detail["extra_pss_kib"] = describe([r["overlap"]["pss_kib"] - r["active"]["pss_kib"]
                                             for r in trials])
        stats[kind] = detail
    return stats


def main():
    rounds = int(os.environ.get("PL_ROUNDS","41"))
    assert __debug__ and rounds > 0
    modes = ["native","worker"]
    data = {m:[] for m in modes}
    rng = random.Random(12374)
    with model() as server:
        for i in range(rounds+1):
            rng.shuffle(modes)
            for m in modes:
                result = run(server, m)
                if i:
                    data[m].append(result)
    report = {"n":rounds, "summary":summarize(data), "data":data}
    report["binaries"] = {path.name:{"size":path.stat().st_size,
                             "sha256":sha256(path.read_bytes()).hexdigest()}
                          for path in sorted(BINS.iterdir())}
    out = Path(os.environ["PL_WORK"]) / ("paired.json" if rounds == 41 else "smoke.json")
    out.write_text(json.dumps(report,separators=(",",":"))+"\n")
    for name, results in report["summary"].items():
        print(name,{k:v["p50"] for k,v in results.items()})


if __name__=="__main__":
    main()
