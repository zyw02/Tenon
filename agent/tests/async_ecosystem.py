"""Exercise the public Agent with Rust, DSH and Claude Code adapters.
A deterministic localhost Chat Completions server replaces only the LLM.
"""
import argparse
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event, Thread
from time import monotonic, sleep

from async_http import idle, send
from native_agent import AGENT, agent, build_config, follow, request, write

ADAPTER = AGENT / "adapters"
METRICS = "aios_text_metrics"


def channel(width, **plugins):
    return dict(max_in_flight=width, queue_capacity=128, queue_bytes=1048576,
                plugin_limits=plugins)


def config(root, port, args, driver="rust", width=4):
    base = build_config(root, port, argparse.Namespace(dsh_root=None))
    base.update(async_runtime=dict(workers=1, max_in_flight=8),
                blocking_pool=dict(workers=1, queue_capacity=128, queue_bytes=1048576))
    base["profiles"]["native"] = dict(
        driver=driver, tools=["files", "native-text-metrics"], hooks=["claude", "deadline"])
    base["dsh"] = dict(program=args.node, root=args.dsh_root, adapter=str(ADAPTER / "dsh-runtime.mjs"),
                       channel=channel(width, files=width, deadline=width), plugins=[
        dict(id="files", module="@deepseek-ai/dsh-tool-fs", capabilities=["tool"],
             config=dict(read=True, write=False, readImage=False, edit=False, applyPatch=False),
             expose_tools=["read"], dependencies=[
                 dict(module="@deepseek-ai/dsh-" + name, config={})
                 for name in ("fs-local", "working-directory")]),
        dict(id="deadline", module="@deepseek-ai/dsh-tool-call-timeout-policy",
             capabilities=["around_tool"]),
    ])
    # Exercise actual stdin/stdout command hooks, including denial and rewriting.
    hook = root / "pre.sh"
    hook.write_text(r'''
read -r payload || :
case "$payload" in
  *deny-*) echo "blocked by PreToolUse" >&2; exit 2;;
  *ask-*) echo '{"hookSpecificOutput":{"permissionDecision":"ask"}}';;
  *replace-*) printf '%s\n' '{"hookSpecificOutput":{"updatedInput":{"file_path":"%s"}}}';;
  *) :;;
esac
'''.replace("read -r payload", "IFS= read -r payload")
                    .replace('"%s"', json.dumps(str(root / "replacement.txt"))), encoding="utf-8")
    (root / "replacement.txt").write_text("rewritten by hook\n")
    base["workers"] = [dict(id="claude", program=args.node, capabilities=["before_tool"],
                            args=[str(ADAPTER / "claude-command.mjs"), "^read$", "/bin/sh", str(hook)],
                            channel=channel(width))]
    if driver != "rust":
        module = (args.loop_root or args.dsh_root) if driver == "dsh" else args.openclaw_core
        base["workers"].append(dict(id=driver, program=args.node, capabilities=["loop"],
                                    args=[str(ADAPTER / (driver + "-loop.mjs")), module],
                                    channel=channel(width)))
    return base


def completion(body, root):
    messages = body["messages"]
    name = next(m["content"] for m in messages if m["role"] == "user")
    if body["tools"][0]["function"]["name"] == "probe":
        return probe_response(name, messages)
    assert {t["function"]["name"] for t in body["tools"]} == {"read", METRICS}
    results = [json.loads(m["content"]) for m in messages if m["role"] == "tool"]
    if not results:
        function, arguments = "read", {"file_path": str(root / (name + ".txt"))}
    elif len(results) == 1:
        data = results[0]
        if name.startswith(("ask-", "deny-")):
            expected = "approval provider unavailable" if name.startswith("ask-") else "blocked by PreToolUse"
            assert data["failed"] and expected in data["data"], data
            return {"content": "denied:" + name}
        expected = "rewritten by hook" if name.startswith("replace-") else "scope=" + name + ";"
        assert not data["failed"] and expected in json.dumps(data["data"]), (name, data)
        function, arguments = METRICS, {"text": name + " one"}
    else:
        assert len(results) == 2 and results[1] == {
            "data": {"characters": len(name) + 4, "words": 2}, "failed": False}, results
        return {"content": "ok:" + name}
    return {"tool_calls": [{"id": "id" + str(len(results)), "type": "function",
                            "function": {"name": function, "arguments": json.dumps(arguments)}}]}


def probe_response(name, messages):
    results = [json.loads(m["content"]) for m in messages if m["role"] == "tool"]
    if not results:
        return {"tool_calls": [{"id": "call", "type": "function",
                                "function": {"name": "probe", "arguments": json.dumps({"marker": name})}}]}
    assert len(results) == 1
    result = results[0]
    if name == "no-tool":
        assert result["failed"] and result["data"] == "guard denied", result
    elif name == "frozen":
        assert result["failed"] and "changed after an approval" in result["data"], result
    elif name == "timeout":
        assert result["failed"] and result["code"] == "TOOL_TIMEOUT", result
    elif name in ("recovered", "fallback"):
        assert result == {"data": name, "failed": False}, result
    else:
        assert result == {"data": "after:" + name, "failed": False}, result
        assert "result:" + name in json.dumps(messages), messages
    if name == "retry" and "check again" not in json.dumps(messages):
        return {"content": "first"}
    return {"content": "checked:" + name}


class Reply(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        name = next(m["content"] for m in body["messages"] if m["role"] == "user")
        if name in self.server.holds:
            entered, release = self.server.holds[name]
            entered.set()
            assert release.wait(12)
        try:
            reply = completion(body, self.server.root)
        except Exception as error:
            self.server.errors.append((name, repr(error)))
            reply = {"content": "mismatch:" + name}
        reason = "tool_calls" if "tool_calls" in reply else "stop"
        output = json.dumps({"choices": [{"message": reply, "finish_reason": reason}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(output)))
        self.end_headers()
        try:
            self.wfile.write(output)
        except (BrokenPipeError, ConnectionResetError):
            pass


def exercise(args, server, driver):
    root = server.root / driver
    root.mkdir()
    settings = config(root, server.server_port, args, driver)
    path = root / "agent.json"
    write(path, settings)
    server.holds = {name: (Event(), Event()) for name in ("hold-1", "hold-2")}
    names = ["ok-" + str(i) for i in range(8)] + ["replace-file", "deny-file", "ask-file"]
    for name in list(server.holds) + names:
        (server.root / (name + ".txt")).write_text("scope=" + name + ";\n")
    with agent(args.binary, path) as process:
        held = [send(process, name) for name in server.holds]
        try:
            for name, (entered, _) in server.holds.items():
                assert entered.wait(5), (name, request(process, "inspect_scheduling"),
                                         [request(process, "follow", ticket=t) for t in held])
            active = request(process, "inspect_scheduling")["execution"]
            assert active["active_async"] == 2 and active["peak_blocking"] == 0, active
            assert request(process, "cancel", ticket=held[0])
            assert follow(process, held[0])["state"] == "cancelled"
            jobs = [(name, send(process, name)) for name in names]
            for name, ticket in jobs:
                expected = ("denied:" if name.startswith(("deny-", "ask-")) else "ok:") + name
                result = follow(process, ticket)
                assert result == dict(state="completed", detail=expected), (name, result, server.errors)
        finally:
            for _, release in server.holds.values():
                release.set()
        assert follow(process, held[1]) == dict(state="completed", detail="ok:hold-2")
        stats = idle(process)["execution"]
        assert stats["peak_async"] > 1 and stats["blocking_threads"] == 0, stats
        assert not server.errors, server.errors
        print("PASS", driver, "loop, DSH read + deadline, Claude rewrite/ask/deny, Rust metrics, "
              "cancellation and transcript isolation", stats)


def serial(args, server):
    server.holds = {}
    for mode in ("default", "one", "mixed"):
        root = server.root / mode
        root.mkdir()
        settings = config(root, server.server_port, args, width=1)
        settings["blocking_pool"]["timeout_ms"] = 10000
        if mode == "default":
            settings["dsh"].pop("channel")
            settings["workers"][0].pop("channel")
        elif mode == "mixed":
            # Independent timeout hooks can all be waiting for one serial
            # file reader. That is backpressure, not a dependency cycle.
            settings["async_runtime"].update(workers=4, max_in_flight=40)
            settings["dsh"]["channel"] = channel(4, files=1, deadline=4)
            settings["workers"][0]["channel"] = channel(4)
        path = root / "agent.json"
        write(path, settings)
        with agent(args.binary, path) as process:
            jobs = {}
            for i in range(100 if mode == "mixed" else 32):
                name = "serial-" + str(i)
                (server.root / (name + ".txt")).write_text("scope=" + name + ";\n")
                jobs[name] = send(process, name)
            for name, ticket in jobs.items():
                result = follow(process, ticket)
                assert result == dict(state="completed", detail="ok:" + name), (name, result, server.errors)
            stats = idle(process)["execution"]
            assert stats["peak_async"] > 1 and stats["blocking_threads"] == 0, stats
    print("PASS implicit and explicit serial DSH mounts, concurrent wrappers with one serial tool")


def probes(args, server):
    server.holds = {}
    root = server.root / "probe"
    root.mkdir()
    settings = config(root, server.server_port, args)
    path = root / "agent.json"
    log = root / "calls"

    def worker(role):
        caps = ["tool", "cancellable_tool"]
        if role == "own":
            caps.extend(["before_prompt", "before_finish", "observe", "before_model", "around_model",
                         "before_tool", "guard_tool", "around_tool", "after_tool"])
        if role in ("freeze", "rewrite"):
            caps = ["before_tool"]
        if role == "settlement":
            caps = ["turn_end"]
        return dict(id=role, program=args.node, capabilities=caps,
                    args=[str(AGENT / "tests/async-turn-worker.mjs"), str(log), role])

    def check(name):
        result = follow(process, send(process, name))
        assert result == dict(state="completed", detail="checked:" + name), (name, result, server.errors)

    def records():
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    settings["workers"] = list(map(worker, ("own", "leaf", "freeze", "rewrite", "settlement")))
    settings["profiles"] = dict(
        native=dict(driver="rust", tools=["own"], hooks=["own"]),
        frozen=dict(driver="rust", tools=["leaf"], hooks=["freeze", "rewrite"]),
        delayed=dict(driver="rust", tools=["leaf"], hooks=["deadline"]),
        observed=dict(driver="rust", tools=["leaf"], hooks=["settlement"]),
    )
    write(path, settings)
    with agent(args.binary, path) as process:
        for name in ("no-prompt", "no-model"):
            failure = follow(process, send(process, name))
            assert failure == dict(state="failed", detail=name[3:] + " denied"), failure
        check("no-tool")
        check("retry")
        assert records().count(["execute", "retry"]) == 1, records()
        assert records().count(["finish", "retry"]) == 2, records()
        assert ["tool_finished", "retry"] in records()
        assert ["execute", "no-tool"] not in records()
        request(process, "activate", profile="frozen")
        check("frozen")
        assert all(row[0] != "execute" or row[1] == "retry" for row in records()), records()
        request(process, "activate", profile="delayed")
        check("timeout")
        check("recovered")
        deadline = monotonic() + 2
        while ["stopped", "timeout"] not in records():
            assert monotonic() < deadline, records()
            sleep(.01)
        assert ["aborted", "timeout"] in records(), records()
        # Cancel an actual remote tool, not just an HTTP request. Start a new
        # assembly before the old tool acknowledges cancellation.
        ticket = send(process, "abort")
        deadline = monotonic() + 2
        while ["execute", "abort"] not in records():
            assert monotonic() < deadline, records()
            sleep(.005)
        assert request(process, "cancel", ticket=ticket)
        assert follow(process, ticket)["state"] == "cancelled"
        request(process, "activate", profile="native")
        check("post-switch")
        assert ["aborted", "abort"] in records() and ["stopped", "abort"] in records(), records()
        assert records().count(["execute", "post-switch"]) == 1
        assert not server.errors, server.errors
        stats = idle(process)["execution"]
        assert stats["peak_async"] and stats["peak_blocking"] == 0, stats
        # A synchronous turn-end provider must still receive its notification.
        # Never drop it for the sake of selecting the async entry path.
        request(process, "activate", profile="observed")
        check("fallback")
        assert idle(process)["execution"]["peak_blocking"] == 1
        deadline = monotonic() + 3
        while ["terminal:completed", "fallback"] not in records():
            assert monotonic() < deadline, records()
            sleep(.01)
        assert records().count(["execute", "fallback"]) == 1
        assert not server.errors, server.errors
    print("PASS same-plugin continuation, one-shot grants, prompt/model/guard denial, "
          "frozen arguments, observation, post processing, finish feedback, DSH timeout, "
          "cancellation during tool execution, profile change and synchronous fallback")


class Server(ThreadingHTTPServer):
    request_queue_size = 32


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--node", default=os.environ.get("AIOS_NODE"))
    parser.add_argument("--dsh-root", default=os.environ.get("AIOS_DSH_ROOT"))
    parser.add_argument("--loop-root")
    parser.add_argument("--openclaw-core")
    parser.add_argument("--drivers", nargs="+", default=["rust"])
    parser.add_argument("--extra", action="store_true")
    args = parser.parse_args()
    with TemporaryDirectory() as directory, Server(("127.0.0.1", 0), Reply) as server:
        server.root, server.errors = Path(directory), []
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for driver in args.drivers:
                exercise(args, server, driver)
            if args.extra:
                serial(args, server)
                probes(args, server)
        finally:
            server.shutdown()
            thread.join()
