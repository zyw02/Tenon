"""Compare live update and orderly restart on the real Linux AIOS Agent CLI.

No model API keys or external inference. All writes are private to the run.
"""
from contextlib import contextmanager
from http.server import ThreadingHTTPServer
from pathlib import Path
from statistics import median
from types import SimpleNamespace
from time import monotonic_ns as now, sleep
import argparse
import json
import math
import os
import random
import signal
import shutil
import subprocess
import sys
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[2]
BINS = Path(os.environ.get("HP_BINDIR", ROOT / "target/hotplug-evidence/bin")).resolve()
sys.path.insert(0, str(ROOT / "agent/tests"))
from native_agent import AGENT, ChatFixture, build_config, request, write
from native_libraries import mapped, open_images

PLUGIN = {"id": "counter", "capabilities": ["tool", "guard_tool"]}
MS = 1_000_000


def ms(start):
    return round((now() - start) / MS, 4)


def describe(rows):
    s = sorted(rows)
    return {"n": len(s), "p50": round(median(s), 4),
            "p95": s[math.ceil(.95 * len(s)) - 1], "max": s[-1]}


def bare_env():
    allowed = ("PATH", "LANG", "LC_ALL", "TMPDIR", "TZ", "LD_LIBRARY_PATH")
    return {k: os.environ[k] for k in allowed if k in os.environ}


def children(p):
    ids = set()
    for f in Path(f"/proc/{p.pid}/task").glob("*/children"):
        try:
            ids.update(map(int, f.read_text().split()))
        except FileNotFoundError:
            pass
    return ids


def snapshot(p):
    kids = children(p)
    pss = rss = threads = 0
    for pid in {p.pid, *kids}:
        path = Path(f"/proc/{pid}")
        for line in (path / "smaps_rollup").read_text().splitlines():
            if line.startswith("Pss:"):
                pss += int(line.split()[1])
            if line.startswith("Rss:"):
                rss += int(line.split()[1])
        threads += len(list((path / "task").iterdir()))
    return {"pss_kib": pss, "rss_kib": rss, "threads": threads, "children": len(kids)}


def finish(p, *, hard=False):
    # No sleep-poll loop in the timing path. Popen.wait(timeout=...) quantizes short exits.
    def watchdog():
        if p.returncode is None:
            try:
                os.kill(p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
    guard = threading.Timer(15, watchdog)
    guard.daemon = True
    guard.start()
    t = now()
    try:
        if hard:
            p.kill()
        else:
            p.stdin.close()
        p.wait()
        elapsed = ms(t)
        assert p.returncode == (-9 if hard else 0), p.returncode
    finally:
        guard.cancel()
        if not p.stdin.closed:
            p.stdin.close()
        p.stdout.close()
    return elapsed


def call(p, key, text, session="test"):
    return request(p, "submit", key=key, input=text, session=session)


def follow(p, ticket, *, state="completed"):
    t = now()
    while ms(t) < 15000:
        got = request(p, "follow", ticket=ticket)
        if got["state"] != "pending":
            assert got["state"] == state, got
            return got.get("detail")
        sleep(.00025)
    raise TimeoutError(ticket)


def echo(p, case, version, *, key="probe", session="test"):
    text = "metrics" if case in ("builtin", "linked", "js") else "live echo"
    ticket = call(p, key, text, session)
    reply = json.loads(follow(p, ticket))
    assert not reply["failed"], reply
    data = reply["data"]
    if case == "builtin":
        assert data == {"characters": 8, "words": 2}, data
    elif case == "linked":
        assert data == {"characters": 8, "words": 2, "utf8_bytes": 12}, data
    elif case == "worker":
        assert data.split()[0] == version, data
    elif case == "js":
        assert data == version, data
    else:
        assert data["version"] == version and data["calls"] == 1, data
    return ticket


class Gate(ChatFixture):
    def do_POST(self):
        if getattr(self.server, "arm", False):
            self.server.arm = False
            self.server.entered.set()
            self.server.release.wait(15)
        return super().do_POST()


@contextmanager
def fixture():
    with ThreadingHTTPServer(("127.0.0.1", 0), Gate) as server:
        server.requests = []
        server.release = threading.Event()
        server.entered = threading.Event()
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.release.set()
            server.shutdown()
            thread.join()


class Host:
    def __init__(self, root, server, case, *, size=0, watch=None, fast=False):
        self.root, self.case, self.server = root, case, server
        self.p = None
        self.base = root / "ledger"
        self.base.mkdir()
        self.seed = 0
        if size:
            self.seed = seed_ledger(self.base, size)
        self.profile = root / "config.json"
        self.v2profile = root / "config2.json"
        self.cache = root / "cache"
        self.cache.mkdir()
        self.bin = BINS / (("plain" if case in ("builtin", "linked", "static-add") else "agent") + ("-fast" if fast else ""))
        self.env = dict(bare_env(), HOME=str(root), DSH_HOME=str(root / "dsh-home"),
                        OPENCLAW_STATE_DIR=str(root / "oc-state"),
                        OPENCLAW_CONFIG_PATH=str(root / "openclaw.json"))
        args = SimpleNamespace(dsh_root=None)
        if case == "mixed":
            args = SimpleNamespace(dsh_root=os.environ["AIOS_DSH_ROOT"], node=os.environ["AIOS_NODE"],
                                   openclaw_core=os.environ["AIOS_OPENCLAW_CORE"])
        self.config = config = build_config(root, server.server_port, args)
        config["code_update"] = {"cache": str(self.cache)}
        if watch:
            config["code_update"]["watch_ms"] = watch
        self.new = {"driver": "rust", "tools": ["counter"], "hooks": ["counter"]}
        if case in ("builtin", "linked"):
            self.new = {"driver": "rust", "tools": ["native-text-metrics"]}
        elif case == "worker":
            self.new.pop("hooks")
            config["workers"] = [{"id": "counter", "program": str(root / "counter"),
                                   "args": [], "capabilities": ["tool"], "reload": "program"}]
        elif case == "js":
            config["dsh"] = {
                "root": os.environ["AIOS_DSH_ROOT"], "program": os.environ["AIOS_NODE"],
                "adapter": str(AGENT / "adapters/dsh-runtime.mjs"),
                "plugins": [{"id": "guard", "module": str(root / "guard.mjs"),
                             "reloadable": True, "capabilities": ["around_tool"]}]}
            self.new = {"driver": "rust", "tools": ["native-text-metrics"], "hooks": ["guard"]}
        elif case != "static-add":
            config["native"] = {"trusted_dir": str(root), "plugins": [PLUGIN]}
            if case == "mixed":
                self.new = {"driver": "openclaw", "tools": ["dsh-workspace", "counter"],
                            "hooks": ["claude-code", "counter"]}
        config["profiles"] = {"native": self.new}
        write(self.v2profile, config)
        if case in ("install", "builtin", "activate", "static-add"):
            config["profiles"]["native"] = {"driver": "rust", "tools": []}
            if case == "install":
                config["native"]["plugins"] = []
        write(self.profile, config)
        self.publish("v1")

    def publish(self, version):
        tmp = self.root / "next"
        if self.case in ("builtin", "linked", "static-add"):
            return
        if self.case == "worker":
            shutil.copyfile(BINS / (version + "-worker"), tmp)
            dest = "counter"
        elif self.case == "js":
            tmp.write_text('export function apply(ctx) { ctx.on("tools/execute", async (e,next) => {'
                           'const ret=await next(); return {...ret,value:"' + version + '"}; }); }\n')
            dest = "guard.mjs"
        else:
            shutil.copyfile(BINS / (version + ".so"), tmp)
            dest = "counter.so"
        tmp.chmod(0o500)
        os.replace(tmp, self.root / dest)

    def start(self, *, new=False):
        assert self.p is None
        start = now()
        config = self.v2profile if new else self.profile
        binary = self.bin.with_name(self.bin.name + "-v2") if self.case == "linked" and new else self.bin
        if self.case == "static-add" and new:
            binary = self.bin.with_name(self.bin.name + "-add")
        self.p = p = subprocess.Popen([binary, config], env=self.env, text=True,
                                     cwd=self.root, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        view = request(p, "inspect")
        return ms(start), view

    def stop(self, *, hard=False):
        p, self.p = self.p, None
        return finish(p, hard=hard)

    def live(self, view):
        started = now()
        if self.case in ("install", "builtin", "activate"):
            if self.case == "install":
                request(self.p, "install_native", plugin=PLUGIN)
            request(self.p, "assemble", expected_revision=view["revision"], layout=self.new)
        else:
            result = request(self.p, "reload_code", expected_revision=view["revision"])
            assert result["changed"] == (["guard"] if self.case == "js" else ["counter"]), result
        commit = ms(started)
        current = request(self.p, "inspect")
        ready = ms(started)
        assert current["revision"] == view["revision"] + 1
        for name in ("agent-durable-ledger", "agent-context"):
            assert view["components"][name] == current["components"][name]
        return commit, ready

    def close(self):
        if self.p:
            if self.p.poll() is None:
                self.stop()
            else:
                self.p.stdin.close()
                self.p.stdout.close()


@contextmanager
def instance(server, case, **kw):
    with tempfile.TemporaryDirectory(prefix="agent-release-") as tmp:
        host = Host(Path(tmp), server, case, **kw)
        try:
            yield host
        finally:
            host.close()
            server.requests.clear()

def seed_ledger(base, size):
    """Synthetic closed tickets, 1 KiB payloads in each direction. No pending work."""
    state = {"sessions": {}, "turns": {}, "next_turn": size}
    for n in range(1, size + 1):
        sid = f"history-{n}"
        prompt = "p" * 1024
        answer = "a" * 1024
        state["sessions"][sid] = {
            "epoch": 0, "active": None, "requests": {"done": n},
            "history": [{"kind": "user", "value": prompt}, {"kind": "assistant", "value": answer}]}
        state["turns"][str(n)] = {
            "ticket": {"session": sid, "epoch": 0, "turn": n},
            "input": prompt, "status": {"state": "completed", "detail": answer}}
    path = base / "ledger-v1.json"
    path.write_text(json.dumps(state, separators=(",", ":")))
    return path.stat().st_size


def await_reclaim(p, case, old_kids, old_maps):
    t = now()
    while ms(t) < 4000:
        if case in ("worker", "js"):
            kids = children(p)
            if not kids.intersection(old_kids) and len(kids) == 1:
                return ms(t)
        elif case in ("native", "mixed"):
            current = mapped(p)
            if not old_maps.intersection(current) and len(current) == 1 and current == open_images(p):
                assert children(p) == old_kids
                return ms(t)
        else:
            return 0
        sleep(.001)
    raise TimeoutError((case, old_kids, children(p), old_maps, mapped(p)))


def sample(server, case, mode, size=0, *, use_probe=True):
    # CLI inspect readiness excludes any model call. Verify a real completed
    # ticket separately with a local deterministic HTTP model after the switch.
    with instance(server, case, size=size, fast=(mode == "fast")) as h:
        first, before = h.start()
        p = h.p
        old_pid = p.pid
        old_kids, old_maps = children(p), mapped(p)
        initial = snapshot(p)
        h.publish("v2")
        no_op = now()
        assert request(p, "inspect")["revision"] == before["revision"]
        control = ms(no_op)
        row = dict(start_ms=first, baseline=initial, ledger_bytes=h.seed, inspect_ms=control)
        if mode == "live":
            commit, ready = h.live(before)
            assert old_pid == h.p.pid
            row.update(commit_ms=commit, ready_ms=ready)
        else:
            stop = h.stop()
            start, view = h.start(new=True)
            assert h.p.pid != old_pid and view["revision"] == 1
            row.update(exit_ms=stop, restart_start_ms=start, ready_ms=round(stop + start, 4))
        if use_probe:
            start = now()
            echo(h.p, case, "v2")
            row["probe_ms"] = ms(start)
            row["through_reply_ms"] = round(row["ready_ms"] + row["probe_ms"], 4)
        if size:
            assert follow(h.p, {"turn": size, "epoch": 0, "session": f"history-{size}"}) == "a"*1024
        if mode == "live":
            row["settle_after_probe_ms"] = await_reclaim(h.p, case, old_kids, old_maps)
        if case == "mixed":
            # In addition to the Echo probe, execute a real DSH workspace tool
            # through the OpenClaw loop and the Claude Code command Hook.
            data = json.loads(follow(h.p, call(h.p, "verify", "workspace", "second")))
            assert data == {"data": {"source": "DSH", "checked": "Claude Code"}, "failed": False}, data
        row["settled"] = snapshot(h.p)
        h.stop()
        assert not list(h.cache.iterdir())
        return row


def collect(server, case, size, repeats, use_probe=True):
    modes = ["stock","fast"] if case in ("linked","static-add") else ["stock","fast","live"]
    rows = {m: [] for m in modes}
    rng = random.Random(220871)
    for i in range(repeats + 1):
        rng.shuffle(modes)
        for m in modes:
            item = sample(server, case, m, size, use_probe=use_probe)
            if i:
                rows[m].append(item)
    return dict(case=case, history=size, probe=use_probe, data=rows,
                summary={m: {key: describe([r[key] for r in items])
                              for key in items[0] if key.endswith("_ms")} |
                         {part+"_pss_kib": describe([r[part]["pss_kib"] for r in items])
                          for part in ("baseline","settled")}
                         for m, items in rows.items()})

def gates(server, path, residual=250):
    """Hold the old ticket in the model, then switch before invoking the tool."""
    with instance(server, "native", fast=path=="drain") as h:
        _, view = h.start()
        old = h.p
        maps = mapped(old)
        server.entered.clear()
        server.release.clear()
        server.arm = True
        ticket = call(old, "hold", "live echo")
        assert server.entered.wait(5)
        h.publish("v2")
        result = dict(method=path, residual_ms=residual)
        barrier = threading.Timer(residual/1000, server.release.set)
        barrier.start()
        start = now()
        try:
            if path == "live":
                h.live(view)
                result["ready_ms"] = ms(start)
                assert len(mapped(old)) == 2
                result["new_ticket"] = echo(old, "native", "v2", session="independent")
                result["new_answer_ms"] = ms(start)
                assert not server.release.is_set()
                result["coexisting"] = snapshot(old)
            if path in ("live","drain"):
                old_reply = json.loads(follow(old, ticket))
                result["old_answer_ms"] = ms(start)
                assert old_reply["data"]["version"] == "v1", old_reply
                result["old_result"] = "completed-v1"
                if path == "live":
                    await_reclaim(old,"native",set(),maps)
                    result["both_done_and_retired_ms"] = ms(start)
                    result["after_release"] = snapshot(old)
                else:
                    h.stop()
                    h.start(new=True)
                    result["ready_ms"] = ms(start)
                    assert json.loads(follow(h.p,ticket)) == old_reply
                    result["new_ticket"] = echo(h.p, "native", "v2", session="independent")
                    result["new_answer_ms"] = ms(start)
            if path == "hard":
                h.stop(hard=True)
                h.start(new=True)
                result["ready_ms"] = ms(start)
                follow(h.p,ticket,state="interrupted")
                assert ticket == call(h.p,"hold","live echo")
                follow(h.p,ticket,state="interrupted")
                result["old_result"] = "interrupted-no-auto-retry"
                result["new_ticket"] = echo(h.p,"native","v2",session="independent")
                result["new_answer_ms"] = ms(start)
        finally:
            server.release.set()
            barrier.cancel()
            barrier.join()
        return result


def failures(server):
    checks = {}
    with instance(server, "native") as h:
        _, before = h.start()
        original = h.p.pid
        h.publish("v2")
        (h.root / "counter.so").chmod(0o600)
        (h.root / "counter.so").write_bytes(b"bad artifact")
        t = now()
        reason = request(h.p,"reload_code",expected_revision=before["revision"],error=True)
        checks["hot_reject_ms"] = ms(t)
        assert reason and request(h.p,"inspect") == before
        echo(h.p,"native","v1")
        checks["old_service_kept"] = True
        # The second process must not write to this live ledger.
        h.publish("v1")
        attempt = subprocess.run([h.bin,h.profile],input=b"",env=h.env,cwd=h.root,
                                 capture_output=True,timeout=5)
        assert attempt.returncode != 0, attempt
        assert any(w in attempt.stderr.lower() for w in (b"locked",b"temporarily unavailable",b"would block")), attempt
        checks["concurrent_owner_denied"] = True
        h.publish("v2")
        h.live(before)
        code = request(h.p,"inspect_code")
        assert "counter" in code["previous"] and h.p.pid == original
        h.stop()
        h.start(new=True)
        code = request(h.p,"inspect_code")
        assert not code.get("previous"), code
        checks["rollback_history_lost_on_restart"] = True
        # A corrupt version prevents boot, unlike a rejected candidate.
        h.stop()
        (h.root / "counter.so").chmod(0o600)
        (h.root / "counter.so").write_bytes(b"bad artifact")
        attempt = subprocess.run([h.bin,h.v2profile],input=b"",env=h.env,cwd=h.root,
                                 capture_output=True,timeout=5)
        assert attempt.returncode != 0
        h.publish("v1")
        h.start(new=True)
        echo(h.p,"native","v1",key="recovered")
        checks["invalid_restart_needs_file_restore"] = True
    with instance(server, "install") as h:
        _, v = h.start()
        h.publish("v2")
        h.live(v)
        ticket = echo(h.p,"native","v2")
        h.stop()
        _, current = h.start()
        assert "counter" not in current["components"]
        assert "unknown" in request(h.p,"assemble",expected_revision=current["revision"],
                                    layout=h.new,error=True), current
        assert json.loads(follow(h.p,ticket))["data"]["version"] == "v2"
        checks["completed_retained"] = checks["volatile_install_lost_on_restart"] = True
    return checks


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dir", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=31)
    parser.add_argument("--heavy", type=int, default=21)
    parser.add_argument("--case", nargs="+", default=["builtin","linked","static-add","activate","install",
                        "native","worker","js","mixed","history","gates","failures"])
    args = parser.parse_args()
    out = args.dir
    out.mkdir(exist_ok=True,parents=True)
    def save(name, data):
        (out / f"{name}.json").write_text(json.dumps(data, indent=2)+"\n")
        if "summary" in data:
            print(name,{m:s["ready_ms"] for m,s in data["summary"].items()},flush=True)
        else:
            print(name,"OK",flush=True)
    with fixture() as server:
        for case in args.case:
            if case == "history":
                for n in (256,4096):
                    save("history-"+str(n),collect(server,"native",n,args.heavy,use_probe=False))
            elif case == "failures":
                save(case,failures(server))
            elif case == "gates":
                save(case,{"rows":[gates(server,mode) for _ in range(7)
                                   for mode in ("live","drain","hard")]})
            else:
                count = args.heavy if case in ("mixed","js") else args.rounds
                save(case,collect(server,case,0,count))


if __name__=="__main__":
    main()
