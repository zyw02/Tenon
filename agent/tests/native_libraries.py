"""Exercise GNU/Linux native plugin code and mapping lifetimes through the Agent CLI."""
import argparse
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
from statistics import median
from time import sleep
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread

from hot_update import digest, python_worker, replace, revision, running, update, wait
from native_agent import AGENT, ChatFixture, agent, build_config, completed, follow, request, submit, write


def build(root, version, plugin="counter", *, nodelete=False):
    sdk = root / "libsdk.rlib"
    if not sdk.exists():
        subprocess.run(["rustc", "--edition=2024", "--crate-type=rlib", "--crate-name=plugin_native_abi",
                        AGENT.parent / "native/sdk/src/lib.rs", "-o", sdk], check=True)
    new = root / "candidate.so"
    subprocess.run(["rustc", "--edition=2024", "--crate-type=cdylib", "--extern",
                    f"plugin_native_abi={sdk}", "-Cstrip=symbols",
                    *(["-Clink-arg=-Wl,-z,nodelete"] if nodelete else []),
                    AGENT / "tests/fixtures/native_library.rs", "-o", new],
                   env={**os.environ, "TEST_VERSION": version, "TEST_PLUGIN": plugin}, check=True)
    new.chmod(0o500)
    new.replace(root / f"{plugin}.so")


def state(process):
    return request(process, "inspect_code")["native"]


def mapped(process):
    # Independent of the host's own registry. Check *all* segments.
    return {int(row.split()[4]) for row in Path(f"/proc/{process.pid}/maps").read_bytes().splitlines()
            if b"/memfd:aios-native-" in row}


def open_images(process):
    # Read the open descriptors independently as a stuck file can outlive a mapping.
    live = set()
    for fd in Path(f"/proc/{process.pid}/fd").iterdir():
        try:
            if "/memfd:aios-native-" in os.readlink(fd):
                live.add(fd.stat().st_ino)
        except FileNotFoundError:
            pass
    return live


def processes(process):
    children = []
    for path in Path(f"/proc/{process.pid}/task").glob("*/children"):
        try:
            children.extend(path.read_bytes().split())
        except FileNotFoundError:
            pass
    return children


def settled(process, count, *, workers=0):
    wait(lambda: len(state(process)["images"]) == count)
    report = state(process)
    live = report["images"]
    assert all(not i["quarantine"] and not i["retiring"] for i in live), live
    assert len(live) == count and len({i["inode"] for i in live}) == count
    assert mapped(process) == {i["inode"] for i in live}, (report, mapped(process))
    wait(lambda: open_images(process) == {i["inode"] for i in live})
    assert report["image_bytes"] == sum(i["bytes"] for i in live)
    wait(lambda: len(processes(process)) == workers)
    return live


def layout(p, policy=False, *, error=False):
    return request(p, "assemble", expected_revision=revision(p), error=error,
                   layout={"driver": "rust", "tools": ["counter"],
                           "hooks": ["policy", "counter"] if policy else ["counter"]})


def descriptor(root, plugin="counter"):
    caps = ["guard_tool"] if plugin == "policy" else ["tool", "after_tool"]
    return {"id": plugin, "capabilities": caps, "config": str(root)}


def packaged_example(args, root, server):
    library = root / "counter.so"
    shutil.copyfile(args.example, library)
    library.chmod(0o500)
    with running(args, root, server, native={"trusted_dir": str(root),
                 "plugins": [{"id": "counter", "capabilities": ["tool", "guard_tool"]}]}) as p:
        settled(p, 0)
        layout(p)
        assert settled(p, 1)[0]["sha256"] == digest(library)
        first = echo(p, "example")
        assert not first["failed"] and first["data"]["calls"] == 1, first
        assert echo(p, "example-again")["data"]["calls"] == 2
        build(root, "v1", "rewrite")
        request(p, "install_native", plugin={"id": "rewrite", "capabilities": ["before_tool"],
                                             "config": str(root)})
        request(p, "assemble", expected_revision=revision(p), layout={
            "driver": "rust", "tools": ["counter"], "hooks": ["rewrite", "counter"]})
        settled(p, 2)
        assert echo(p, "rewritten") == {"failed": True, "data": "blocked by counter"}
        layout(p)
        settled(p, 1)
        assert echo(p, "unmodified")["data"]["calls"] == 3
        request(p, "activate", profile="native")
        settled(p, 0)
        layout(p)
        assert echo(p, "example-fresh") == first
    print("PASS SDK example, rewritten arguments reach guard, independent detach and fresh restart", flush=True)


def echo(p, key):
    return json.loads(completed(p, key, "live echo"))


def versions(args, root, server):
    build(root, "v1")
    build(root, "first", "policy")
    with running(args, root, server, native={"trusted_dir": str(root), "max_live_per_id": 3,
                                            "plugins": [descriptor(root, "policy")]}) as p:
        host = p.pid
        request(p, "install_native", plugin=descriptor(root))
        settled(p, 0)
        layout(p, True)
        first = settled(p, 2)
        policy = next(i for i in first if i["id"] == "policy")
        v1 = next(i for i in first if i["id"] == "counter")
        assert echo(p, "initial") == {"failed": False, "data": "v1:1"}
        (root / "deny").touch()
        denied = echo(p, "guard")
        assert denied["failed"] and denied["data"] == "native guard blocked", denied
        (root / "deny").unlink()
        (root / "hold").touch()
        ticket = submit(p, "pinned", "live echo")
        wait(lambda: (root / "entered").is_file())
        try:
            build(root, "v2")
            before = revision(p)
            assert "expected" in update(p, expected=before - 1, error=True)
            assert update(p)["changed"] == ["counter"]
            live = settled(p, 3)
            assert v1 in live and policy in live
            other = request(p, "submit", session="parallel", key="second", input="live echo")
            assert json.loads(follow(p, other)["detail"])["data"] == "v2:1"
            assert update(p, rollback=True)["changed"] == ["counter"]
            both = settled(p, 3)
            assert policy in both and v1 in both
            assert sum(i["sha256"] == v1["sha256"] for i in both) == 2
            another = request(p, "submit", session="parallel", key="third", input="live echo")
            assert json.loads(follow(p, another)["detail"])["data"] == "v1:1"
        finally:
            (root / "release").touch()
        old = follow(p, ticket)
        assert old["state"] == "completed" and json.loads(old["detail"])["data"] == "v1:2", old
        assert v1 not in settled(p, 2)
        assert echo(p, "restored")["data"] == "v1:2"
        print("PASS tools, guard and post-hook, concurrent rollback with separate copies of v1", flush=True)
        current = request(p, "inspect")
        current_maps = mapped(p)
        for bad in ("broken", "bad-claims", "nodelete"):
            build(root, bad, nodelete=bad == "nodelete")
            assert update(p, error=True)
            assert current == request(p, "inspect")
            assert current_maps == mapped(p)
        (root / "invalid").write_bytes(b"not a library")
        (root / "invalid").replace(root / "counter.so")
        assert update(p, error=True)
        assert current == request(p, "inspect") and current_maps == mapped(p)
        assert echo(p, "healthy")["data"] == "v1:3"
        print("PASS invalid library, startup and capability mismatch keep old bindings", flush=True)
        seen = {v1["sha256"]}
        old_count = state(p)["unmapped"]
        for n in range(2, args.versions + 1):
            build(root, f"v{n}")
            assert update(p)["changed"] == ["counter"]
            assert update(p)["changed"] == []
            live = settled(p, 2)
            assert policy in live
            assert echo(p, f"live{n}")["data"] == f"v{n}:1"
            seen.add(digest(root / "counter.so"))
        assert p.pid == host and p.poll() is None and len(seen) == args.versions
        assert state(p)["unmapped"] == old_count + args.versions - 1
        print(f"PASS {len(seen)} real Rust builds, two active libraries, stable PID, no child", flush=True)
        layout(p, False)
        assert policy["inode"] not in mapped_after_settle(p, 1)
        assert echo(p, "without-guard")["data"] == f"v{args.versions}:2"
        request(p, "activate", profile="native")
        settled(p, 0)
        request(p, "uninstall", id="counter")
        request(p, "uninstall", id="policy")
        wait(lambda: not list((root / "cache").iterdir()))
        print("PASS independent removal, zero native mappings and zero snapshots after removal", flush=True)


def mapped_after_settle(process, count):
    return {i["inode"] for i in settled(process, count)}


def shared_commit(args, root, server):
    code = (AGENT / "tests/fixtures/versioned_worker.py").read_text()
    worker = python_worker(root, "external", "echo")
    source = root / "external.py"
    replace(source, code.replace("from shared import version", "version = 'one'"))
    build(root, "allow", "policy")
    with running(args, root, server, workers=[worker], native={"trusted_dir": str(root),
                 "plugins": [descriptor(root, "policy")]}, profiles={"native": {
                     "driver": "rust", "tools": ["external"], "hooks": ["policy"]}}) as p:
        first = settled(p, 1, workers=1)[0]
        initial = echo(p, "first")
        assert initial["data"].startswith("one "), initial
        old = request(p, "inspect")
        replace(source, code.replace("from shared import version", "version = 'two'"))
        build(root, "broken", "policy")
        assert update(p, error=True)
        assert request(p, "inspect") == old and echo(p, "preserved") == initial
        assert settled(p, 1, workers=1) == [first]
        build(root, "reject", "policy")
        assert set(update(p)["changed"]) == {"external", "policy"}
        assert first["inode"] != settled(p, 1, workers=1)[0]["inode"]
        assert echo(p, "denied") == {"failed": True, "data": "native guard blocked"}
        active = request(p, "inspect")["components"]["external"]
        request(p, "assemble", expected_revision=revision(p),
                layout={"driver": "rust", "tools": ["external"]})
        settled(p, 0, workers=1)
        assert request(p, "inspect")["components"]["external"] == active
        assert echo(p, "second")["data"].startswith("two ")
    print("PASS native guard and separate worker commit together, detach independently", flush=True)


def ecosystem(args, root, server):
    build(root, "allow", "policy")
    config = build_config(root, server.server_port, args)
    config["native"] = {"trusted_dir": str(root)}
    path = root / "agent.json"
    write(path, config)
    with agent(args.agent, path) as p:
        request(p, "install_native", plugin=descriptor(root, "policy"))
        request(p, "assemble", expected_revision=revision(p), layout={
            "driver": "openclaw", "tools": ["dsh-workspace"], "hooks": ["claude-code", "policy"]})
        def call(key):
            return json.loads(completed(p, key, "workspace"))

        expected = {"data": {"source": "DSH", "checked": "Claude Code"}, "failed": False}
        assert call("allowed") == expected
        original = mapped(p)
        assert len(original) == 1
        stable = ("openclaw", "dsh-workspace", "dsh-runtime", "claude-code", "agent-durable-ledger")
        before = request(p, "inspect")["components"]
        children = set(processes(p))
        build(root, "reject", "policy")
        assert update(p)["changed"] == ["policy"]
        wait(lambda: len(mapped(p)) == 1 and not original.intersection(mapped(p)))
        during = request(p, "inspect")["components"]
        assert all(before[k] == during[k] for k in stable), (before, during)
        assert children and set(processes(p)) == children
        refused = call("blocked")
        assert refused["failed"] and "native guard blocked" in str(refused), refused
        request(p, "activate", profile="openclaw")
        wait(lambda: not mapped(p) and not open_images(p))
        request(p, "uninstall", id="policy")
        assert call("released") == expected
        after = request(p, "inspect")["components"]
        assert all(before[k] == after[k] for k in stable), (before, after)
        assert children and set(processes(p)) == children
    print("PASS OpenClaw Loop, DSH tool and Claude Code hooks survive native guard replacement and unload", flush=True)


def quarantine(args, root, server):
    build(root, "unclean")
    with running(args, root, server, native={"trusted_dir": str(root)}) as p:
        request(p, "install_native", plugin=descriptor(root))
        layout(p)
        first = settled(p, 1)[0]
        request(p, "activate", profile="native")
        wait(lambda: state(p)["images"][0]["quarantine"])
        reason = "deliberate stop failure"
        assert reason in state(p)["images"][0]["quarantine"]
        assert request(p, "inspect_code")["restart_required"] == [str(root / "counter.so")]
        assert "restart_required" in request(p, "uninstall", id="counter", error=True)
        assert "quarantined" in layout(p, error=True)
        assert mapped(p) == {first["inode"]} and not state(p)["unmapped"]
        assert json.loads(completed(p, "unaffected", "metrics"))["data"]["words"] == 2
        print(f"PASS {reason}: no false unload, no reactivation, unrelated service available", flush=True)


def slow_finalizer(args, root, server):
    build(root, "slow-finalizer")
    with running(args, root, server, native={"trusted_dir": str(root), "lifecycle_timeout_ms": 250}) as p:
        request(p, "install_native", plugin=descriptor(root))
        layout(p)
        first = settled(p, 1)[0]
        request(p, "activate", profile="native")
        wait(lambda: not (images := state(p)["images"]) or images[0]["quarantine"])
        report = state(p)
        assert len(report["images"]) == 1, report
        assert "dlclose timed out" in report["images"][0]["quarantine"], report
        # The dynamic linker can finish late. The host must never retry a
        # close or silently clear the recorded failure and its budget.
        wait(lambda: first["inode"] not in mapped(p))
        assert state(p) == report and not report["unmapped"]
        assert open_images(p) == {first["inode"]}
        assert "restart_required" in request(p, "uninstall", id="counter", error=True)
        print("PASS late system finalization cannot clear quarantine or report unload success", flush=True)


def permissions(args, root, server):
    with running(args, root, server) as p:
        assert "unsupported" in request(p, "install_native", plugin=descriptor(root), error=True)
    (root / "cache").rmdir()
    with running(args, root, server, native={"trusted_dir": str(root)}) as p:
        assert "unsupported" in request(p, "install_native", plugin={
            "id": "loop", "capabilities": ["loop"]}, error=True)
        for plugin in [{"id": "../counter", "capabilities": ["tool"]},
                       {**descriptor(root), "path": "/tmp/bad.so"}]:
            assert request(p, "install_native", plugin=plugin, error=True)
        request(p, "install_native", plugin=descriptor(root))
        (root / "counter.so").symlink_to(root / "agent.json")
        assert "symlink" in layout(p, error=True)
        (root / "counter.so").unlink()
        build(root, "v1")
        (root / "counter.so").chmod(0o666)
        assert "writable" in layout(p, error=True)
        (root / "counter.so").chmod(0o500)
        (root / "counter.so").replace(root / "wrong.so")
        request(p, "install_native", plugin=descriptor(root, "wrong"))
        assert "identity" in request(p, "assemble", layout={"driver":"rust","tools":["wrong"]},
                                     expected_revision=revision(p), error=True)
        settled(p, 0)
    print("PASS opt-in, fixed directory, path and capability checks", flush=True)


def sample(process):
    proc = Path(f"/proc/{process.pid}")
    threads = len(list((proc / "task").iterdir()))
    pss = next(int(l.split()[1]) for l in (proc / "smaps_rollup").read_text().splitlines()
               if l.startswith("Pss:"))
    return pss, threads


def watch_under_pressure(args, root, server):
    build(root, "v1")
    with running(args, root, server, code_update={"watch_ms": 50},
                 native={"trusted_dir": str(root), "max_live_per_id": 2}) as p:
        request(p, "install_native", plugin=descriptor(root))
        layout(p)
        (root / "hold").touch()
        ticket = submit(p, "slow", "live echo")
        wait(lambda: (root / "entered").is_file())
        try:
            build(root, "v2")
            second = digest(root / "counter.so")
            wait(lambda: request(p, "inspect_code")["active"]["counter"] == second)
            settled(p, 2)
            build(root, "v3")
            third = digest(root / "counter.so")
            wait(lambda: "budget" in str(request(p, "inspect_code")["last_error"]))
            assert request(p, "inspect_code")["active"]["counter"] == second
            settled(p, 2)
        finally:
            (root / "release").touch()
        assert json.loads(follow(p, ticket)["detail"])["data"] == "v1:1"
        wait(lambda: request(p, "inspect_code")["active"]["counter"] == third)
        settled(p, 1)
        assert echo(p, "new")["data"] == "v3:1"
        update(p, rollback=True)
        settled(p, 1)
        sleep(0.2)
        assert request(p, "inspect_code")["active"]["counter"] == second
        assert echo(p, "undo")["data"] == "v2:1"
        print("PASS watch resumes after native capacity returns and respects rollback", flush=True)


def cycles(args, root, server):
    ids = [f"sample{n}" for n in range(8)]
    for plugin in ids:
        build(root, "sample", plugin)
    with running(args, root, server, native={"trusted_dir": str(root)}) as p:
        for plugin in ids:
            request(p, "install_native", plugin=descriptor(root, plugin))
        settled(p, 0)
        baseline, threads = sample(p)
        active, idle = [], []
        for index in range(args.cycles):
            request(p, "assemble", layout={"driver":"rust", "tools":ids}, expected_revision=revision(p))
            settled(p, len(ids))
            memory, busy_threads = sample(p)
            active.append(memory)
            assert busy_threads == threads + len(ids), (threads, busy_threads)
            request(p, "activate", profile="native")
            settled(p, 0)
            wait(lambda: sample(p)[1] == threads)
            idle.append(sample(p)[0])
            assert state(p)["unmapped"] == (index + 1) * len(ids)
        print(f"PASS {len(ids)} libraries x {args.cycles} cycles, no child, no leftover mapping, fd or thread. "
              f"PSS KiB baseline={baseline} active_median={median(active)} "
              f"idle_first={idle[0]} idle_middle={idle[len(idle)//2]} idle_last={idle[-1]}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", type=Path, required=True)
    parser.add_argument("--example", type=Path, help="path to the Cargo-built libnative_tool.so")
    parser.add_argument("--versions", type=int, default=12)
    parser.add_argument("--cycles", type=int, default=8)
    parser.add_argument("--node")
    parser.add_argument("--dsh-root")
    parser.add_argument("--openclaw-core")
    args = parser.parse_args()
    args.agent = args.agent.resolve(strict=True)
    assert args.versions >= 5 and args.cycles > 0
    tests = [versions, shared_commit, quarantine, slow_finalizer, permissions, watch_under_pressure, cycles]
    if args.example:
        tests.insert(0, packaged_example)
    if args.node or args.dsh_root or args.openclaw_core:
        if not (args.node and args.dsh_root and args.openclaw_core):
            parser.error("use --node, --dsh-root and --openclaw-core together")
        tests.append(ecosystem)
    with ThreadingHTTPServer(("127.0.0.1", 0), ChatFixture) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            for test in tests:
                server.requests = []
                with TemporaryDirectory(prefix="aios-native-") as directory:
                    test(args, Path(directory).resolve(), server)
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
