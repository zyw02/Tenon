"""Run real code upgrades through the public CLI with a local model fixture."""
import argparse
from contextlib import contextmanager
from hashlib import sha256
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep
from types import SimpleNamespace

from native_agent import AGENT, ChatFixture, agent, build_config, completed, follow, request, submit, write


def wait(check):
    deadline = monotonic() + 8
    while not check():
        assert monotonic() < deadline, "timed out waiting for code transition"
        sleep(0.02)


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


def publish(root, graph, *extra):
    write(root / "graph.json", graph)
    subprocess.run([sys.executable, AGENT / "tools/publish_code.py", root / "graph.json",
                    root / "release.json", *extra], check=True)


def replace(path, data):
    candidate = path.with_name(path.name + ".new")
    candidate.write_text(data, encoding="utf-8")
    os.replace(candidate, path)


def build(args, root, version):
    target = args.agent.parent.parent
    subprocess.run(["cargo", "build", "--quiet", "--locked", "--offline",
                    "--manifest-path", AGENT / "Cargo.toml", "--features", "provider-http",
                    "--example", "reloadable_tool", "--target-dir", target],
                   env={**os.environ, "AIOS_TOOL_VERSION": version}, check=True)
    shutil.copy2(target / "debug/examples/reloadable_tool", root / "new-tool")
    os.replace(root / "new-tool", root / "tool")


def revision(process):
    return request(process, "inspect")["revision"]


def update(process, *, rollback=False, error=False, expected=None):
    return request(process, "rollback_code" if rollback else "reload_code",
                   expected_revision=revision(process) if expected is None else expected, error=error)


def call(process, key, text="live echo"):
    result = json.loads(completed(process, key, text))
    assert not result["failed"], result
    return result["data"].split()


@contextmanager
def running(args, root, server, **options):
    config = build_config(root, server.server_port, SimpleNamespace(dsh_root=None))
    config.update(options)
    cache = root / "cache"
    cache.mkdir()
    config.setdefault("code_update", {})["cache"] = str(cache)
    path = root / "agent.json"
    write(path, config)
    with agent(args.agent, path) as process:
        yield process
    assert process.returncode == 0, process.returncode
    assert not list(cache.iterdir()), list(cache.iterdir())


def rust_upgrade(args, root, server):
    build(args, root, "v1")
    budget = (root / "tool").stat().st_size * 7 // 2
    with running(args, root, server, code_update={"max_cache_bytes": budget}) as process:
        host = process.pid
        assert "unsupported" in update(process, error=True)
        worker = {"id": "counter", "program": str(root / "tool"), "args": [str(root)],
                  "reload": "program", "capabilities": ["tool"], "timeout_ms": 45000}
        installed = request(process, "install_worker", worker=worker)
        layout = {"driver": "rust", "tools": ["counter"]}
        request(process, "assemble", layout=layout, expected_revision=revision(process))
        before = request(process, "inspect")
        old = call(process, "first")
        assert old[0] == "v1" and old[2] == "1"
        assert request(process, "inspect_code")["active"] == {"counter": digest(root / "tool")}
        (root / "hold-v1").touch()
        ticket = submit(process, "old-in-flight", "live echo")
        wait(lambda: (root / "entered").exists() and (root / "entered").stat().st_size)
        program = Path((root / "entered").read_text())
        assert program.is_relative_to(root / "cache")
        try:
            build(args, root, "v2")
            assert "expected" in update(process, expected=before["revision"] - 1, error=True)
            assert request(process, "inspect") == before
            v2_hash = digest(root / "tool")
            new = update(process)
            assert new == {"revision": before["revision"] + 1, "changed": ["counter"]}, new
            assert update(process) == {"revision": new["revision"], "changed": []}
            assert request(process, "inspect")["components"][installed["component"]] == new["revision"]
            other = request(process, "submit", session="parallel", key="second", input="live echo")
            concurrent = json.loads(follow(process, other)["detail"])["data"].split()
            assert concurrent[0] == "v2" and concurrent[1] != old[1], concurrent
            build(args, root, "v3")
            assert update(process)["changed"] == ["counter"]
            assert request(process, "inspect_code")["previous"] == {"counter": v2_hash}
            assert program.is_file() and not (root / f"stopped-{old[1]}").exists()
            # Three images are necessary here. A fourth must not evict any
            # of the current, rollback or still-executing versions.
            build(args, root, "v4")
            pinned = request(process, "inspect_code")
            assert "budget" in update(process, error=True)
            status = request(process, "inspect_code")
            assert status["cache_bytes"] == pinned["cache_bytes"] <= budget
            assert status["active"] == pinned["active"] and status["previous"] == pinned["previous"]
            assert status["revision"] == pinned["revision"]
        finally:
            (root / "release").touch()
        inflight = follow(process, ticket)
        assert inflight["state"] == "completed", inflight
        assert json.loads(inflight["detail"])["data"].split() == [*old[:2], "2"]
        wait(lambda: not program.exists() and (root / f"stopped-{old[1]}").exists())
        assert request(process, "inspect_code")["cache_bytes"] < pinned["cache_bytes"]
        third = call(process, "third")
        assert third[0] == "v3"
        assert process.pid == host and process.poll() is None
        after = request(process, "inspect")
        assert before["components"]["agent-durable-ledger"] == after["components"]["agent-durable-ledger"]
        assert "3 prior responses" in completed(process, "check-ledger", "inspect history")
        (root / "tool").write_bytes(b"unstartable build")
        assert update(process, error=True)
        assert request(process, "inspect") == after
        assert call(process, "still-third")[:2] == third[:2]
        (root / "tool").unlink()
        assert update(process, rollback=True)["changed"] == ["counter"]
        reverted = call(process, "reverted")
        assert reverted[0] == "v2" and reverted[1] != concurrent[1] and reverted[2] == "1"
        assert "no prior" in update(process, rollback=True, error=True)
        request(process, "activate", profile="native")
        assert request(process, "inspect_code")["active"] == {}
        wait(lambda: not list((root / "cache").iterdir()))
        request(process, "uninstall", id="counter")
    print("PASS live Rust compilation, same ID, two upgrades during a call, retirement, failed start and rollback")


def python_worker(root, name, role):
    return {"id": name, "program": sys.executable,
            "args": ["-B", str(root / (name + ".py")), role, str(root / "events")],
            "reload": {"argument": 1}, "capabilities": ["around_tool" if role == "hook" else "tool"]}


def shared_release(args, root, server):
    code = (AGENT / "tests/fixtures/versioned_worker.py").read_text()
    for name in ("alpha", "omega"):
        (root / f"{name}.py").write_text(code)
    (root / "other.py").write_text(code.replace("from shared import version", "version = 'other'"))
    (root / "shared.py").write_text("from library.version import version\n")
    (root / "library").mkdir()
    tag = root / "library/version.py"
    graph = {"alpha.py": ["shared.py"], "omega.py": ["shared.py"], "shared.py": ["library/version.py"],
             "library/version.py": [], "other.py": []}

    def release(name):
        replace(tag, f"version = '{name}'\n")
        publish(root, graph)

    release("blue")
    workers = [python_worker(root, name, role) for name, role in
               [("alpha", "echo"), ("omega", "hook"), ("other", "market_echo")]]
    layout = {"driver": "rust", "tools": ["alpha", "other"], "hooks": ["omega"]}
    external = root / "fixed"
    replace(external, "host-v1")
    with running(args, root, server, code_update={"manifest": str(root / "release.json"),
                                                 "externals": [str(external)]},
                 workers=workers, profiles={"native": layout}) as process:
        old = call(process, "before")
        assert old[::2] == ["blue", "blue"], old
        isolated = call(process, "before-other", "market echo")
        before = request(process, "inspect")
        replace(external, "host-v2")
        assert "restart_required" in update(process, error=True)
        assert request(process, "inspect_code")["restart_required"] == [str(external)]
        assert request(process, "inspect") == before
        replace(external, "host-v1")
        assert update(process)["changed"] == []
        assert request(process, "inspect_code")["restart_required"] == []
        # The shared dependency is two import edges away. Mismatched bytes may
        # not enter even if a publisher replaces a file mid-release.
        release("pink")
        replace(tag, "version = 'torn'\n")
        assert "SHA-256 mismatch" in update(process, error=True)
        assert request(process, "inspect") == before
        assert call(process, "after-torn") == old
        release("broken")
        assert "capability set" in update(process, error=True)
        assert request(process, "inspect") == before
        assert call(process, "after-broken") == old
        assert request(process, "inspect_code")["previous"] is None
        wait(lambda: len(list((root / "cache").iterdir())) == 3)
        assert "hook broken" in (root / "events").read_text()
        release("gold")
        change = update(process)
        assert change["changed"] == ["alpha", "omega"], change
        after = request(process, "inspect")
        assert after["revision"] == before["revision"] + 1
        for name in ("alpha", "omega"):
            assert after["components"][name] == after["revision"]
        assert after["components"]["other"] == before["components"]["other"]
        result = call(process, "after")
        assert result[::2] == ["gold", "gold"] and result[1] != old[1] and result[3] != old[3]
        assert call(process, "after-other", "market echo")[2:] == isolated[2:]
        assert update(process)["changed"] == []
        # Tampering with the retained image must fail rollback without consuming it.
        previous = next(path for path in (root / "cache").glob("*/library/version.py")
                        if "blue" in path.read_text() and (path.parents[1] / "alpha.py").exists())
        previous.chmod(0o600)
        previous.write_text("version = 'bad'\n")
        assert "integrity" in update(process, rollback=True, error=True)
        assert request(process, "inspect") == after and call(process, "same") == result
        previous.write_text("version = 'blue'\n")
        tag.unlink()
        (root / "release.json").unlink()
        assert update(process, rollback=True)["changed"] == ["alpha", "omega"]
        assert call(process, "back")[::2] == ["blue", "blue"]
        assert call(process, "back-other", "market echo")[2:] == isolated[2:]
    print("PASS shared transitive import, atomic group failure, untouched peer, verified group rollback")


def watch_release(args, root, server):
    source = root / "echo.py"
    code = (AGENT / "tests/fixtures/versioned_worker.py").read_text()

    def change(tag):
        replace(source, code.replace("from shared import version", f"version = '{tag}'"))

    change("one")
    worker = python_worker(root, "echo", "echo")
    with running(args, root, server, code_update={"watch_ms": 75}, workers=[worker],
                 profiles={"native": {"driver": "rust", "tools": ["echo"]}}) as process:
        first = call(process, "first")
        assert first[0] == "one"
        start = revision(process)
        # Same length and timestamp. A metadata-only watcher would miss it.
        stat = source.stat()
        change("two")
        os.utime(source, ns=(stat.st_atime_ns, stat.st_mtime_ns))
        wait(lambda: revision(process) == start + 1)
        second = call(process, "second")
        assert second[0] == "two" and second[1] != first[1]
        update(process, rollback=True)
        sleep(0.35)
        assert revision(process) == start + 2 and call(process, "reverted")[0] == "one"
        assert update(process)["changed"] == ["echo"]
        change("bad")
        wait(lambda: request(process, "inspect_code")["last_error"])
        sleep(0.3)
        events = (root / "events").read_text().splitlines()
        assert sum("echo bad" in line and "describe" in line for line in events) == 1, events
        assert call(process, "preserved")[0] == "two"
        change("new")
        wait(lambda: revision(process) == start + 4)
        assert call(process, "new")[0] == "new"
        assert request(process, "inspect_code")["last_error"] is None
        change("slow")
        wait(lambda: (root / "starting").exists())
        try:
            assert call(process, "while-starting")[0] == "new"
            assert revision(process) == start + 4
        finally:
            (root / "ready").touch()
        wait(lambda: revision(process) == start + 5)
        assert call(process, "after-startup")[0] == "slow"
        request(process, "assemble", layout={"driver": "rust"}, expected_revision=revision(process))
        assert "no prior" in update(process, rollback=True, error=True)
        wait(lambda: not list((root / "cache").iterdir()))
    print("PASS automatic changes, no retry storm, rollback hold, live service during startup and detach")


def recover_crash(args, root, server):
    source = root / "echo.py"
    code = (AGENT / "tests/fixtures/versioned_worker.py").read_text()
    replace(source, code.replace("from shared import version", "version = 'stable'"))
    worker = python_worker(root, "echo", "echo")
    with running(args, root, server, workers=[worker],
                 profiles={"native": {"driver": "rust", "tools": ["echo"]}}) as process:
        assert call(process, "first")[0] == "stable"
        replace(source, code.replace("from shared import version", "version = 'crash'"))
        approved = update(process)
        submit(process, "fail-in-production", "live echo")
        wait(lambda: revision(process) > approved["revision"])
        status = request(process, "inspect_code")
        assert status["withdrawn"] == {"echo": digest(source)} and status["active"] == {}, status
        assert "expected" in update(process, rollback=True, expected=approved["revision"], error=True)
        source.unlink()
        assert update(process, rollback=True)["changed"] == ["echo"]
        assert call(process, "after-recovery")[0] == "stable"
        assert request(process, "inspect_code")["withdrawn"] == {}
    print("PASS manual rollback from a runtime crash after a successful activation")


def mixed_release(args, root, server):
    package = root / "market-echo"
    package.mkdir()
    write(root / "plugin.json", {"id": "market-echo", "root": package.name, "config": {}})
    write(package / "package.json", {"name": "market-echo", "version": "1.0.0", "type": "module",
                                    "openclaw": {"extensions": ["./index.js"]}})
    write(package / "openclaw.plugin.json", {"id": "market-echo", "contracts": {"tools": ["market_echo"]},
          "configSchema": {"type": "object", "additionalProperties": False}})
    replace(package / "index.js", """
import { version } from './stamp.mjs';
export default {
  id: 'market-echo',
  register(api) {
    api.registerTool({
      name: 'market_echo', description: 'Report the active package',
      parameters: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] },
      async execute(id, args) {
        return { content: [{ type: 'text', text: 'tool-' + version + ' ' + args.text }] };
      },
    }, { workspaceAccess: false });
    api.on('before_tool_call', ({ params }) => ({ params: { text: 'hook-' + version + ' ' + params.text } }));
  },
};
""")
    hook = """
import { version } from './market-echo/stamp.mjs';
export function apply(ctx) {
  ctx.on('tools/execute', async (exec, next) => {
    const result = await next();
    return { ...result, value: 'dsh-' + version + ' ' + result.value };
  });
}
"""
    replace(root / "dsh.mjs", hook)
    replace(root / "cc.mjs", """
import { version } from './market-echo/stamp.mjs';
import { readFileSync } from 'node:fs';
const request = JSON.parse(readFileSync(0, 'utf8'));
if (request.hook_event_name !== 'PreToolUse') throw Error('invalid event');
console.log(JSON.stringify({ hookSpecificOutput: { hookEventName: 'PreToolUse',
    updatedInput: { text: 'cc-' + version } } }));
""")
    stamp = "market-echo/stamp.mjs"
    graph = {"plugin.json": ["market-echo/index.js", "market-echo/package.json", "market-echo/openclaw.plugin.json"],
             "market-echo/index.js": [stamp], "market-echo/package.json": [], "market-echo/openclaw.plugin.json": [],
             "cc.mjs": [stamp], "dsh.mjs": [stamp], stamp: []}

    def release(tag):
        replace(root / stamp, f"export const version = '{tag}';\n")
        if args.esbuild:
            subprocess.run([args.esbuild, "market-echo/index.js", "cc.mjs", "dsh.mjs",
                            "--bundle", "--platform=node", "--format=esm", "--outdir=analysis",
                            "--metafile=inputs.json", "--log-level=error"], cwd=root, check=True)
            metadata = {path: imports for path, imports in graph.items() if path.endswith(".json")}
            publish(root, metadata, "--esbuild-metafile", root / "inputs.json")
        else:
            publish(root, graph)

    release("v1")
    workers = [
        {"id": "oc", "program": args.node, "reload": {"argument": 2}, "capabilities": ["tool", "before_tool"],
         "args": [str(AGENT / "adapters/openclaw-package.mjs"), str(Path(args.openclaw_core).parents[2]),
                  str(root / "plugin.json")],
         "env": [["OPENCLAW_STATE_DIR", str(root / "oc-state")],
                 ["OPENCLAW_CONFIG_PATH", str(root / "openclaw.json")], ["HOME", str(root)]]},
        {"id": "cc", "program": args.node, "reload": {"argument": 3}, "capabilities": ["before_tool"],
         "args": [str(AGENT / "adapters/claude-command.mjs"), "^market_echo$", args.node, str(root / "cc.mjs")]},
    ]
    dsh = {"program": args.node, "root": args.dsh_root, "adapter": str(AGENT / "adapters/dsh-runtime.mjs"),
           "plugins": []}
    with running(args, root, server, code_update={"manifest": str(root / "release.json")},
                 workers=workers, dsh=dsh) as process:
        request(process, "install_dsh_plugin", plugin={
            "id": "dsh", "module": str(root / "dsh.mjs"), "reloadable": True, "capabilities": ["around_tool"]})
        layout = {"driver": "rust", "tools": ["oc"], "hooks": ["cc", "oc", "dsh"]}
        request(process, "assemble", expected_revision=revision(process), layout=layout)
        before = request(process, "inspect")

        def check(key, tag):
            observed = call(process, key, "market echo")
            assert observed == [f"{part}-{tag}" for part in ("dsh", "tool", "hook", "cc")], observed

        check("before", "v1")
        replace(root / "dsh.mjs", "throw Error('reject this module');")
        release("broken")
        assert "reject this module" in update(process, error=True)
        assert request(process, "inspect") == before
        check("after-failure", "v1")
        replace(root / "dsh.mjs", hook)
        release("v2")
        result = update(process)
        assert set(result["changed"]) == {"oc", "cc", "dsh"} and result["revision"] == before["revision"] + 1
        check("swapped", "v2")
        after = request(process, "inspect")["components"]
        assert after["dsh-runtime"] != before["components"]["dsh-runtime"]
        assert after["agent-durable-ledger"] == before["components"]["agent-durable-ledger"]
        (root / stamp).unlink()
        update(process, rollback=True)
        check("rolled-back", "v1")
    print("PASS real OpenClaw package, Claude PreToolUse command and DSH Cordis Hook change together")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", type=Path, required=True)
    parser.add_argument("--node")
    parser.add_argument("--dsh-root")
    parser.add_argument("--openclaw-core")
    parser.add_argument("--esbuild", help="infer JS imports during the mixed test")
    args = parser.parse_args()
    args.agent = args.agent.resolve(strict=True)
    tests = [rust_upgrade, shared_release, watch_release, recover_crash]
    mixed = [args.node, args.dsh_root, args.openclaw_core]
    if any(mixed) or args.esbuild:
        if not all(mixed):
            parser.error("mixed tests need --node, --dsh-root and --openclaw-core")
        tests.append(mixed_release)
    with ThreadingHTTPServer(("127.0.0.1", 0), ChatFixture) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            for test in tests:
                server.requests = []
                with TemporaryDirectory(prefix="aios-reload-") as directory:
                    test(args, Path(directory), server)
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
