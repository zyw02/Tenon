"""Probe an actual OpenClaw Gateway using its standard CLI RPC client."""
import argparse
from contextlib import contextmanager
from hashlib import sha256
import json
from pathlib import Path
import secrets
import shutil
import socket
from socketserver import StreamRequestHandler, UnixStreamServer
import subprocess
import tempfile
import time
from threading import Thread
import urllib.request

AGENT = Path(__file__).resolve().parents[1]


def write(path, value):
    path.write_text(json.dumps(value), encoding="utf-8")


def loopback_port():
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        return reservation.getsockname()[1]


@contextmanager
def relay_frames(ingress, request):
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(10)
        connection.connect(str(ingress))
        connection.sendall(json.dumps(request).encode() + b"\n")
        with connection.makefile("r", encoding="utf-8") as reply:
            yield lambda: json.loads(reply.readline())


def prepare_gateway(args, root):
    plugin, workspace, dispatch = (root / name for name in ("plugin", "workspace", "dispatch"))
    for path in (plugin, workspace, dispatch):
        path.mkdir(mode=0o700)
    shutil.copyfile(AGENT / "adapters/openclaw-gateway-plugin.mjs", plugin / "index.mjs")
    shutil.copy(AGENT / "adapters/openclaw-gateway-lifecycle.mjs", plugin)
    write(plugin / "package.json", {
        "name": "aios-cli", "version": "0.0.1", "type": "module",
        "openclaw": {"extensions": ["./index.mjs"]},
    })
    write(plugin / "openclaw.plugin.json", {
        "id": "aios-cli", "activation": {"onStartup": True}, "cliBackends": ["aios-cli"],
        "setup": {"cliBackends": ["aios-cli"], "requiresRuntime": False},
        "configSchema": {"type": "object", "additionalProperties": False, "properties": {}},
    })
    token = secrets.token_hex(32)
    port = loopback_port()
    config, ingress = root / "openclaw.json", root / "entry.sock"
    ledger = root / "ledger"
    write(config, {
        "gateway": {"mode": "local", "port": port, "bind": "loopback",
                    "auth": {"mode": "token", "token": token}, "controlUi": {"enabled": False}},
        "agents": {"defaults": {"workspace": str(workspace), "model": "aios-cli/fixed", "skipBootstrap": True}},
        "cron": {"enabled": False},
        "plugins": {"allow": ["aios-cli"], "load": {"paths": [str(plugin)]},
                    "entries": {"aios-cli": {"enabled": True, "hooks": {"allowPromptInjection": True, "allowConversationAccess": True}}}},
    })
    core = args.cli.parent / "dist/plugin-sdk/agent-core.js"
    env = {
        "HOME": str(root), "PATH": "/usr/local/bin:/usr/bin:/bin",
        "AIOS_NODE": str(args.node), "AIOS_OPENCLAW_CLI": str(args.cli),
        "AIOS_OPENCLAW_CORE": str(core),
        "AIOS_GATEWAY_LEDGER": str(ledger),
        "AIOS_GATEWAY_DIRECTORY": str(workspace), "AIOS_GATEWAY_SOCKET": str(ingress),
        "AIOS_DISPATCH_DIRECTORY": str(dispatch),
        "AIOS_OPENCLAW_CLI_ADAPTER": str(AGENT / "adapters/openclaw-cli.mjs"),
        "OPENCLAW_CONFIG_PATH": str(config), "OPENCLAW_STATE_DIR": str(root / "state"),
        "OPENCLAW_GATEWAY_TOKEN": token,
    }
    if args.dsh_root:
        env["AIOS_DSH_ROOT"] = str(args.dsh_root)
    return workspace, ingress, ledger, port, env


def ready(process, url):
    deadline = time.monotonic() + 40
    while process.poll() is None and time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=0.5) as response:
                if response.status == 200:
                    return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"The local service did not become ready: {url}")


def gateway_rpc(args, workspace, env):
    def rpc(method, payload, final=False):
        cmd = [args.node, args.cli, "gateway", "call", method, "--json", "--timeout", "30000",
               "--params", json.dumps(payload)]
        result = subprocess.run(cmd + (["--expect-final"] if final else []), env=env,
                                cwd=workspace, capture_output=True, text=True, timeout=40)
        if result.returncode:
            raise RuntimeError(result.stdout + result.stderr)
        return json.loads(result.stdout)
    return rpc


def prepare_observer(root):
    package = root / "observer"
    package.mkdir()
    write(package / "package.json", {
        "name": "gateway-observer", "version": "1.0.0", "type": "module",
        "openclaw": {"extensions": ["./index.mjs"]},
    })
    write(package / "openclaw.plugin.json", {"id": "gateway-observer", "configSchema": {
        "type": "object", "additionalProperties": False,
    }})
    (package / "index.mjs").write_text("""
import assert from "node:assert/strict";
import { appendFileSync } from "node:fs";

const { AIOS_GATEWAY_OBSERVER_LABEL: label, AIOS_GATEWAY_OBSERVER_LOG: logPath } = process.env;
const log = (...row) => appendFileSync(logPath, JSON.stringify([label, ...row]) + "\\n");
export default { id: "gateway-observer", register(api) {
  let signal;
  api.on("gateway_start", ({ port }, ctx) => {
    assert.equal(ctx.port, port);
    signal = ctx.abortSignal;
    assert.equal(signal.aborted, false);
    log("start", port);
    signal.addEventListener("abort", () => log("drain", port), { once: true });
  });
  api.on("gateway_stop", ({ reason }, ctx) => {
    assert.equal(signal.aborted, true);
    log("stop", ctx.port, reason);
  });
  api.on("run_stopped", (event, ctx) => {
    assert.deepEqual(ctx, event.sessions.length === 1 ? event.sessions[0] : {});
    log("run_stopped", event);
  });
} };
""", encoding="utf-8")
    descriptor, events = root / "observer.json", root / "gateway-events.jsonl"
    write(descriptor, {"id": "gateway-observer", "root": package.name})
    return events, {
        "AIOS_GATEWAY_OBSERVER_DESCRIPTOR": str(descriptor),
        "AIOS_GATEWAY_OBSERVER_STATE": str(root / "observer-state"),
        "AIOS_GATEWAY_OBSERVER_LOG": str(events),
    }


def probe(args, root):
    workspace, ingress, ledger, port, env = prepare_gateway(args, root)
    events, observer_env = prepare_observer(root)
    env.update(observer_env)
    release = root / "release-gateway-turn"
    env["AIOS_GATEWAY_TEST_RELEASE"] = str(release)
    log_path = root / "host.log"
    with log_path.open("w") as log:
        host = subprocess.Popen([args.host], env=env, cwd=root,
                                stdin=subprocess.PIPE, stdout=log, stderr=subprocess.STDOUT, text=True)
    rpc = gateway_rpc(args, workspace, env)
    product_key = "agent:main:aios-test"

    def command(message, receipt):
        host.stdin.write(message + "\n")
        host.stdin.flush()
        deadline = time.monotonic() + 12
        while receipt not in log_path.read_text():
            if host.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError(f"Host did not acknowledge {message}")
            time.sleep(0.05)

    def observed(label, count):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            rows = [json.loads(line) for line in events.read_text().splitlines()] if events.exists() else []
            own = [row[1:] for row in rows if row[0] == label]
            if len(own) >= count:
                return own
            time.sleep(0.02)
        raise AssertionError((label, count, rows))

    def turn(task, history_count=None):
        outcome = rpc("agent", {"sessionKey": product_key, "idempotencyKey": f"request-{task}",
                                "message": task}, final=True)
        assert outcome["status"] == "ok", outcome
        headline = outcome["result"]["payloads"][0]["text"].splitlines()[0]
        assert headline.endswith(" " + task), headline
        if history_count is not None:
            assert headline.startswith(f"Rust kernel [{history_count}] "), headline
        return headline

    def product_history():
        return rpc("chat.history", {"sessionKey": product_key})

    def canonical_history(session):
        state = json.loads((ledger / "ledger-v1.json").read_text())
        record = state["sessions"][session]
        assert record["active"] is None, record
        return [item["value"].splitlines()[0] for item in record["history"]
                if item["kind"] == "assistant"]

    def ingress_request(connection, session, text):
        connection.settimeout(5)
        connection.connect(str(ingress))
        connection.sendall(json.dumps({"session": session, "key": text, "text": text}).encode() + b"\n")

    try:
        ready(host, f"http://127.0.0.1:{port}/readyz")
        assert observed("initial-observer", 1) == [["start", port]]
        first = turn("first", 0)
        original = product_history()["sessionId"]
        canonical = original + "/" + product_key
        local = "Rust kernel [1] shared-from-local"
        command(f"local {canonical} shared-from-local", local)
        visible = [first]
        authoritative = [first, local]

        if args.dsh_root:
            command("swap-dsh", "AIOS Loop switched to DSH")
            second = turn("via-dsh", len(authoritative))
            visible.append(second)
            authoritative.append(second)
        command("swap", "AIOS Loop switched to OpenClaw")
        third = turn("via-openclaw", len(authoritative))
        visible.append(third)
        authoritative.append(third)

        history = product_history()
        assert history["sessionId"] == original, history
        transcript = json.dumps(history)
        assert all(answer in transcript for answer in visible), history
        assert "shared-from-local" not in transcript, history
        assert canonical_history(canonical) == authoritative
        print("PASS Gateway live alongside local ingress and switched Loops over one Rust transcript")
        assert observed("initial-observer", 1) == [["start", port]]
        command("replace-observer", "Gateway observer replaced")
        assert observed("initial-observer", 3) == [
            ["start", port], ["drain", port], ["stop", port, "plugin replacement"]]
        assert observed("replacement-observer", 1) == [["start", port]]

        receipt = rpc("sessions.reset", {"key": product_key, "expectedSessionId": original})
        assert receipt["ok"], receipt
        product_reset_id = receipt["entry"]["sessionId"]
        before_followup = product_history()
        reset = turn("after-product-reset")
        fresh = product_history()["sessionId"]
        assert first not in json.dumps(before_followup), before_followup
        state = json.loads((ledger / "ledger-v1.json").read_text())
        used_session = next(session for session in state["sessions"] if reset in canonical_history(session))
        if used_session == canonical:
            assert canonical_history(canonical) == authoritative + [reset]
            authoritative.append(reset)
        else:
            assert canonical_history(used_session) == [reset]
            assert canonical_history(canonical) == authoritative
        print(f"PASS Gateway reset cleared the product view; Rust reset was not called "
              f"(native ID changed={product_reset_id != original}, same Rust session={used_session == canonical})")

        command(f"reset {used_session}", "Rust session reset to epoch 1")
        after_reset = turn("after-rust-reset", 0)
        product = product_history()
        assert product["sessionId"] == fresh
        assert reset in json.dumps(product) and after_reset in json.dumps(product)
        assert canonical_history(used_session) == [after_reset]
        if used_session == canonical:
            authoritative = [after_reset]
        print("PASS Rust reset replaces model history; OpenClaw preserves its own delivery transcript")

        command("swap-rust", "AIOS Loop switched to Rust")
        request = {"operation": "start", "session": "gateway-control", "key": "admission",
                   "text": "hold gateway turn"}
        with relay_frames(ingress, request) as run_reply:
            opened = run_reply()
            steer = {"operation": "steer", "run": opened["run"], "key": "added-input", "text": "continue"}
            with relay_frames(ingress, {**steer, "run": "forged"}) as invalid:
                assert invalid() == {"error": "unknown Gateway run"}
            with relay_frames(ingress, steer) as first, relay_frames(ingress, steer) as retry:
                accepted = {"accepted": True, "sequence": 1}
                assert first() == retry() == accepted
                with relay_frames(ingress, {**steer, "text": "different input"}) as conflict:
                    assert conflict() == {"error": "steering key reused with different input"}
                release.touch()
                assert first() == retry() == {"state": "committed"}
            completion = run_reply()
            assert completion == {"state": "completed", "detail": "Rust kernel [1] continue"}, completion
        release.unlink()
        with relay_frames(ingress, steer) as stale:
            assert stale() == {"error": "unknown Gateway run"}
        record = json.loads((ledger / "ledger-v1.json").read_text())["sessions"]["gateway-control"]
        inputs = [row["value"] for row in record["history"] if row["kind"] == "user"]
        assert inputs == ["hold gateway turn", "continue"], record
        print("PASS Gateway relay appends idempotent input to the exact live Rust turn")

        with socket.socket(socket.AF_UNIX) as held, socket.socket(socket.AF_UNIX) as independent:
            ingress_request(held, "held-session", "hold gateway turn")
            ingress_request(independent, "independent", "a second connection")
            with independent.makefile("r", encoding="utf-8") as reply:
                assert json.loads(reply.readline())["answer"] == "Rust kernel [0] a second connection"
            snapshot = json.loads((ledger / "ledger-v1.json").read_text())
            assert snapshot["sessions"]["held-session"]["active"] is not None
            with relay_frames(ingress, {
                "operation": "start", "session": "held-session",
                "key": "hold gateway turn", "text": "hold gateway turn",
            }) as claimed:
                assert claimed() == {"error": "request key belongs to another entry point"}
            command("detach", "Gateway detached")
            with held.makefile("r", encoding="utf-8") as reply:
                assert json.loads(reply.readline())["error"] == "observation ended before completion"
            release.touch()
        shutdown = observed("replacement-observer", 3)
        assert shutdown[:2] == [["start", port], ["drain", port]], shutdown
        assert shutdown[2][:2] == ["stop", port] and shutdown[2][2] not in (
            "plugin replacement", "Gateway detached", "Gateway connection closed"), shutdown
        print("PASS native Gateway start, drain and stop reach the selected plugin across live replacement")
        after_detach = f"Rust kernel [{len(authoritative)}] continued-after-detach"
        command(f"local {canonical} continued-after-detach", after_detach)
        assert canonical_history(canonical) == authoritative + [after_detach]
        host.communicate(input="\n", timeout=10)
        assert host.returncode == 0
        assert not ingress.exists()
        with socket.socket() as connection:
            assert connection.connect_ex(("127.0.0.1", port)) != 0
        print("PASS detaching the Gateway leaves the Rust session and active Loop available locally")
    except BaseException:
        print(log_path.read_text()[-9000:])
        raise
    finally:
        release.touch()
        if host.poll() is None:
            try:
                host.communicate(input="\n", timeout=10)
            except subprocess.TimeoutExpired:
                host.kill()
                host.wait()


def probe_agentcore(args, root):
    workspace, ingress, _, gateway_port, env = prepare_gateway(args, root)
    core_port = loopback_port()
    token = secrets.token_hex(24)

    def core_http(path, payload=None, headers=None):
        extra = headers or {}
        request = urllib.request.Request(f"http://127.0.0.1:{core_port}{path}",
            data=None if payload is None else json.dumps(payload).encode(),
            headers={"Authorization": "Bearer " + token, "Content-Type": "application/json", **extra})
        with urllib.request.urlopen(request, timeout=10) as response:
            return json.load(response)

    selected = []

    class TurnBridge(StreamRequestHandler):
        def handle(self):
            ingress = json.loads(self.rfile.readline(65537))
            session = sha256(ingress["session"].encode()).hexdigest()
            out = core_http("/v1/turns", {"session_id": session, "input": ingress["text"]})
            selected.append((session, out["reply"]))
            self.wfile.write(json.dumps({"answer": out["reply"]}).encode() + b"\n")

    logs = root / "native.log"
    with logs.open("w") as log, UnixStreamServer(str(ingress), TurnBridge) as bridge:
        worker = Thread(target=bridge.serve_forever, daemon=True)
        worker.start()
        core = subprocess.Popen([args.agentcore, "serve", "--bind", f"127.0.0.1:{core_port}",
            "--api-key", token + ":probe", "--db", f"sqlite:{root / 'agentcore.db'}"], cwd=root,
            env={"PATH": env["PATH"], "HOME": env["HOME"]}, stdout=log, stderr=subprocess.STDOUT)
        gateway = None
        try:
            ready(core, f"http://127.0.0.1:{core_port}/healthz")
            gateway = subprocess.Popen([args.node, args.cli, "gateway"], cwd=root, env=env,
                                       stdout=log, stderr=subprocess.STDOUT)
            ready(gateway, f"http://127.0.0.1:{gateway_port}/readyz")
            rpc = gateway_rpc(args, workspace, env)
            key = "agent:main:delegated-core"
            for text in ("delegated-alpha", "delegated-beta"):
                result = rpc("agent", {"sessionKey": key, "idempotencyKey": text,
                                      "message": f"{text}: what time is it?"}, final=True)
                assert result["status"] == "ok", result
                assert result["result"]["payloads"][0]["text"] == selected[-1][1], result
                assert result["result"]["meta"]["toolSummary"]["calls"] == 0, result
            assert len(selected) == 2 and selected[0][0] == selected[1][0], selected
            session = selected[0][0]
            core_http("/v1/turns", {"session_id": session, "input": "direct-core-only"})
            events = core_http(f"/v1/sessions/{session}/events?limit=100")["events"]
            accepted = [event["payload"]["input"] for event in events if event["kind"] == "turn/start"]
            assert len(accepted) == 3 and all(text in row for text, row in zip(
                ("delegated-alpha", "delegated-beta", "direct-core-only"), accepted, strict=True)), accepted
            assert len([event for event in events if event["kind"] == "turn/end"]) == 3, events
            results = [event["payload"] for event in events if event["kind"] == "tool/result"]
            assert len(results) == 2 and all(row["name"] == "time" and row["ok"] for row in results), results
            visible = json.dumps(rpc("chat.history", {"sessionKey": key}))
            assert "delegated-alpha" in visible and "delegated-beta" in visible and "direct-core-only" not in visible
            print("PASS official Gateway delegates whole turns; AgentCore owns the log and its internal tool calls")

            foreign = "external_provider_probe"
            core_http("/v1/chat/completions", {"model": "agentcore", "messages": [
                {"role": "user", "content": "earlier message"},
                {"role": "assistant", "content": "EXTERNAL_ASSISTANT_HISTORY"},
                {"role": "user", "content": f"tool:{foreign} {{}}"},
            ], "tools": [{"type": "function", "function": {"name": foreign,
                       "parameters": {"type": "object"}}}]}, {"X-AgentCore-Session-Id": "provider-probe"})
            provider_events = core_http("/v1/sessions/gateway-provider-probe/events?limit=100")["events"]
            assert "EXTERNAL_ASSISTANT_HISTORY" not in json.dumps(provider_events)
            tool_outcome = next(row["payload"] for row in provider_events if row["kind"] == "tool/result")
            assert tool_outcome["name"] == foreign and tool_outcome["ok"] is False, tool_outcome
            assert sum(row["kind"] == "turn/end" for row in provider_events) == 1, provider_events
            print("PASS AgentCore model facade runs a nested turn with its own history and tool registry")
        except BaseException:
            print(logs.read_text()[-9000:])
            raise
        finally:
            for process in (gateway, core):
                if process is None or process.poll() is not None:
                    continue
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            bridge.shutdown()
            worker.join()


def probe_harness(args, root):
    workspace, ingress, ledger, port, env = prepare_gateway(args, root)
    events, observer_env = prepare_observer(root)
    env.update(observer_env)
    plugin = root / "plugin"
    shutil.copyfile(AGENT / "adapters/openclaw-gateway-harness.mjs", plugin / "harness.mjs")
    (plugin / "index.mjs").write_text("""
import { existsSync } from "node:fs";
import { join } from "node:path";
import harness from "./harness.mjs";

const suppress = join(process.env.OPENCLAW_STATE_DIR, "skip-aios-session-end");
export default { ...harness, register(api) {
  harness.register(new Proxy(api, {
    get(target, key) {
      if (key !== "on") return Reflect.get(target, key);
      return (name, handle, options) => target.on(name, name === "session_end"
        ? (...args) => existsSync(suppress) ? undefined : handle(...args)
        : handle, options);
    },
  }));
} };
""", encoding="utf-8")
    (plugin / "node_modules").mkdir()
    (plugin / "node_modules/openclaw").symlink_to(args.cli.parent)
    write(plugin / "package.json", {
        "name": "aios-relay", "version": "0.0.1", "type": "module",
        "openclaw": {"extensions": ["./index.mjs"]},
    })
    write(plugin / "openclaw.plugin.json", {
        "id": "aios-relay", "categories": ["agent-runtimes"],
        "activation": {"onStartup": True, "onAgentHarnesses": ["aios-relay"]},
        "configSchema": {"type": "object", "additionalProperties": False},
    })
    config_path = Path(env["OPENCLAW_CONFIG_PATH"])
    config = json.loads(config_path.read_text())
    config["plugins"].update(allow=["aios-relay"], entries={"aios-relay": {"enabled": True}})
    config["agents"]["defaults"]["model"] = "aios-relay/fixed"
    config["models"] = {"mode": "replace", "providers": {"aios-relay": {
        "baseUrl": "http://127.0.0.1:1/v1", "apiKey": "local-test",
        "api": "openai-completions", "agentRuntime": {"id": "aios-relay"},
        "models": [{"id": "fixed", "name": "Fixed Rust relay"}],
    }}}
    config["messages"] = {"queue": {"mode": "steer"}}
    write(config_path, config)
    release = root / "release-native-turn"
    env["AIOS_GATEWAY_TEST_RELEASE"] = str(release)
    log_path = root / "harness.log"

    def launch():
        with log_path.open("a") as log:
            return subprocess.Popen([args.host], env=env, cwd=root,
                                    stdin=subprocess.PIPE, stdout=log, stderr=subprocess.STDOUT, text=True)

    host = launch()
    rpc = gateway_rpc(args, workspace, env)
    session_key = "agent:main:live-harness"
    state_path = ledger / "ledger-v1.json"

    def wait_for_state(predicate):
        deadline = time.monotonic() + 10
        state = {}
        while host.poll() is None and time.monotonic() < deadline:
            if state_path.exists():
                state = json.loads(state_path.read_text())
                if predicate(state):
                    return state
            time.sleep(0.02)
        raise AssertionError(f"Rust ledger did not reach expected state: {state}")

    def send(text, identity):
        return rpc("chat.send", {"sessionKey": session_key, "idempotencyKey": identity, "message": text})

    def stop_events():
        rows = [json.loads(line) for line in events.read_text().splitlines()] if events.exists() else []
        return [event for _, name, *payload in rows if name == "run_stopped" for event in payload]

    def expect_stop(count):
        deadline = time.monotonic() + 8
        while len(stop_events()) < count:
            assert time.monotonic() < deadline, stop_events()
            time.sleep(0.02)
        assert len(stop_events()) == count, stop_events()
        return stop_events()[-1]

    def native_stop(source, keys, run_ids):
        frame = {"operation": "run_stopped", "source": source, "run_ids": run_ids,
                 "sessions": [{"agent_id": "main", "session_key": key} for key in keys]}
        with relay_frames(ingress, frame) as receive:
            return receive()

    def identity(session, turn, epoch=0):
        def digest(parts):
            return sha256(json.dumps(parts, ensure_ascii=False, separators=(",", ":")).encode()).hexdigest()
        agent = "aios-" + digest("agent")[:24]
        return {"agentId": agent, "sessionKey": f"agent:{agent}:aios:" + digest(["agent", session, epoch])}, (
            "aios:" + digest(["agent", session, epoch, turn]))

    def stop_from_same_connection(canonical):
        # In-band commands use the owner's connection authority.
        script = """
import { readFileSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";
const [sdk, port, path, canonical, sessionKey] = process.argv.slice(1);
const { GatewayClient } = await import(pathToFileURL(sdk));
const ready = Promise.withResolvers();
const timer = setTimeout(() => ready.reject(new Error("Gateway connection timed out")), 10000);
const client = new GatewayClient({
  url: "ws://127.0.0.1:" + port, token: process.env.OPENCLAW_GATEWAY_TOKEN,
  clientName: "cli", mode: "cli", scopes: ["operator.admin"], deviceIdentity: null,
  minProtocol: 4, maxProtocol: 4, onHelloOk: ready.resolve, onConnectError: ready.reject,
});
client.start();
try {
  await ready.promise;
  clearTimeout(timer);
  const idempotencyKey = "cancel-with-command";
  const sent = await client.request("chat.send", { sessionKey, idempotencyKey, message: "hold gateway turn" });
  if (sent.status !== "started") throw new Error("Gateway did not start the command test");
  const deadline = Date.now() + 8000;
  for (;;) {
    const session = JSON.parse(readFileSync(path, "utf8")).sessions[canonical];
    if (session.active && session.active === session.requests[idempotencyKey]) {
      const result = await client.request("chat.send", { sessionKey, idempotencyKey: "stop-command", message: "/stop" });
      console.log(JSON.stringify({ turn: session.active, result }));
      break;
    }
    if (Date.now() > deadline) throw new Error("Gateway run did not reach the Rust ledger");
    await delay(20);
  }
} finally {
  clearTimeout(timer);
  await client.stopAndWait();
}
"""
        sdk = args.cli.parent / "dist/plugin-sdk/gateway-runtime.js"
        completed = subprocess.run([args.node, "--input-type=module", "-e", script, sdk, str(port),
                                    state_path, canonical, session_key], env=env, cwd=workspace, text=True,
                                   capture_output=True, timeout=35)
        assert completed.returncode == 0, completed.stdout + completed.stderr
        return json.loads(completed.stdout.splitlines()[-1])

    try:
        ready(host, f"http://127.0.0.1:{port}/readyz")
        first = send("hold gateway turn", "start-native")
        assert first["status"] == "started", first
        admitted = wait_for_state(lambda state: any(
            session["active"] is not None for session in state["sessions"].values()))
        canonical, session = next(iter(admitted["sessions"].items()))
        turn = session["active"]
        assert canonical.endswith("/" + session_key), canonical
        updated = send("follow-up from Gateway", "steer-native")
        assert updated["status"] == "started", updated
        queued = wait_for_state(lambda state: len(state["turns"][str(turn)].get("steering", [])) == 1)
        assert queued["sessions"][canonical]["active"] == turn, queued
        release.touch()
        settled = wait_for_state(lambda state: state["sessions"][canonical]["active"] is None)
        history = settled["sessions"][canonical]["history"]
        assert [message["value"] for message in history if message["kind"] == "user"] == [
            "hold gateway turn", "follow-up from Gateway"], history
        assert history[-1] == {"kind": "assistant", "value": "Rust kernel [1] follow-up from Gateway"}, history
        for _ in range(3):
            product = rpc("chat.history", {"sessionKey": session_key})
            product_inputs = [json.dumps(row) for row in product["messages"] if row["role"] == "user"]
            if history[-1]["value"] in json.dumps(product) and any(
                "follow-up from Gateway" in row for row in product_inputs
            ):
                break
            time.sleep(0.1)
        assert history[-1]["value"] in json.dumps(product), product
        assert any("hold gateway turn" in row for row in product_inputs), product
        assert any("follow-up from Gateway" in row for row in product_inputs), product
        print("PASS official Gateway chat.send steers the active Rust turn and delivers its final answer")

        release.unlink()
        run_id = "cancel-native"
        assert send("hold gateway turn", run_id)["status"] == "started"
        admission = wait_for_state(lambda state: state["sessions"][canonical]["active"] is not None)
        cancelled_turn = admission["sessions"][canonical]["active"]
        assert native_stop("client", ["agent:main:wrong-session"], [run_id]) == {"observed": 0}
        assert json.loads(state_path.read_text())["sessions"][canonical]["active"] == cancelled_turn
        outcome = rpc("chat.abort", {"sessionKey": session_key, "runId": run_id})
        assert outcome["ok"] and outcome["aborted"], outcome
        cancelled = wait_for_state(lambda state: state["sessions"][canonical]["active"] is None)
        assert cancelled["turns"][str(cancelled_turn)]["status"] == {"state": "cancelled"}, cancelled
        assert cancelled["sessions"][canonical]["history"] == history, cancelled
        reported_session, reported_run = identity(canonical, cancelled_turn)
        assert expect_stop(1) == {"source": "client", "sessions": [reported_session], "runIds": [reported_run]}
        assert native_stop("client", [session_key], [run_id]) == {"observed": 0}
        print("PASS official Gateway chat.abort reports the matching Rust run once and cancels only that turn")

        command = stop_from_same_connection(canonical)
        command_turn, stopped = command["turn"], command["result"]
        assert stopped["aborted"], stopped
        command_cancelled = wait_for_state(lambda state: state["sessions"][canonical]["active"] is None)
        assert command_cancelled["turns"][str(command_turn)]["status"] == {"state": "cancelled"}
        command_session, command_run = identity(canonical, command_turn)
        assert expect_stop(2) == {"source": "channel", "sessions": [command_session], "runIds": [command_run]}
        print("PASS official Gateway /stop preserves the channel source for the Rust-bound plugin")

        # An explicit batch notification can arrive after the native attempt detaches.
        run_ids = ["batch-1", "batch-2"]
        keys = [f"agent:main:{key}" for key in run_ids]
        addresses = [f"fixture-{index}/{key}" for index, key in enumerate(keys)]
        expected_sessions, expected_runs = [], []
        for address, idempotency in zip(addresses, run_ids):
            with relay_frames(ingress, {"operation": "start", "session": address, "key": idempotency,
                                        "native_agent": "main", "text": "already settled"}) as receive:
                admitted = receive()
                assert receive()["state"] == "completed"
            mapped_session, mapped_run = identity(address, admitted["turn"])
            expected_sessions.append(mapped_session)
            expected_runs.append(mapped_run)
        assert native_stop("channel", keys, [*run_ids, "not-admitted"]) == {"observed": 2}
        assert expect_stop(3) == {"source": "channel", "sessions": expected_sessions, "runIds": expected_runs}
        assert native_stop("channel", keys, run_ids) == {"observed": 0}
        print("PASS batched Gateway stop observations retain source, skip unknown runs and survive detachment")

        # A transport cancellation can come from cleanup without an explicit stop.
        transport = {"operation": "start", "session": "transport-id/agent:main:transport",
                     "key": "transport-cancel", "native_agent": "main", "text": "hold gateway turn"}
        with relay_frames(ingress, transport) as receive:
            opened = receive()
            with relay_frames(ingress, {"operation": "cancel", "run": opened["run"]}) as result:
                assert result() == {"accepted": True}
            assert receive() == {"state": "cancelled"}

        if args.dsh_root:
            host.stdin.write("swap-dsh\n")
            host.stdin.flush()
            deadline = time.monotonic() + 10
            while "AIOS Loop switched to DSH" not in log_path.read_text():
                if host.poll() is not None or time.monotonic() >= deadline:
                    raise AssertionError("Rust host did not select the DSH Loop")
                time.sleep(0.05)
            assert send("hold gateway turn", "start-dsh")["status"] == "started"
            dsh_admitted = wait_for_state(lambda state: "start-dsh" in state["sessions"][canonical]["requests"])
            dsh_turn = dsh_admitted["sessions"][canonical]["active"]
            assert dsh_turn is not None and dsh_turn != cancelled_turn, dsh_admitted
            assert send("continue with DSH", "steer-dsh")["status"] == "started"
            wait_for_state(lambda state: len(state["turns"][str(dsh_turn)].get("steering", [])) == 1)
            release.touch()
            dsh_settled = wait_for_state(lambda state: state["sessions"][canonical]["active"] is None)
            dsh_history = dsh_settled["sessions"][canonical]["history"]
            assert dsh_history[:len(history)] == history, dsh_history
            assert dsh_history[-1]["kind"] == "assistant" and dsh_history[-1]["value"].endswith(
                " continue with DSH"), dsh_history
            print("PASS the same official Gateway steers a DSH Loop after replacing the Rust Loop")

        expected_id = canonical.rsplit("/", 1)[0]
        reset_request = {"key": session_key, "expectedSessionId": expected_id}
        release.unlink(missing_ok=True)
        with relay_frames(ingress, {"session": canonical, "key": "local-during-reset",
                                    "text": "hold gateway turn"}) as local:
            wait_for_state(lambda state: state["sessions"][canonical]["active"] is not None)
            try:
                rpc("sessions.reset", reset_request)
            except RuntimeError as error:
                assert "session is busy" in str(error), error
            else:
                raise AssertionError("Gateway reset changed a session with independent Rust work")
            still_active = json.loads(state_path.read_text())["sessions"][canonical]
            assert still_active["epoch"] == 0 and still_active["active"] is not None, still_active
            release.touch()
            assert "answer" in local()

        receipt = rpc("sessions.reset", reset_request)
        assert receipt["ok"] and receipt["entry"]["sessionId"] == expected_id, receipt
        reset = wait_for_state(lambda state: state["sessions"][canonical]["epoch"] == 1)
        assert reset["sessions"][canonical]["history"] == [], reset
        assert reset["sessions"][canonical]["requests"] == {}, reset
        assert "follow-up from Gateway" not in json.dumps(rpc("chat.history", {"sessionKey": session_key}))

        started = send("after unified reset", "after-reset")
        assert started["status"] == "started", started
        continued = wait_for_state(lambda state: bool(state["sessions"][canonical]["history"]))
        assert continued["sessions"][canonical]["history"][-1] == {
            "kind": "assistant", "value": "Rust kernel [0] after unified reset",
        }, continued
        print("PASS native Gateway reset moves the shared Rust session to a clean generation")

        # Lose the notification after OpenClaw commits, then restart both sides.
        skip_end = Path(env["OPENCLAW_STATE_DIR"]) / "skip-aios-session-end"
        skip_end.touch()
        assert rpc("sessions.reset", reset_request)["ok"]
        prepared = json.loads(state_path.read_text())["sessions"][canonical]
        assert prepared["epoch"] == 1 and prepared["gateway"]["reset"]["phase"] == {"state": "prepared"}, prepared
        with relay_frames(ingress, {"session": canonical, "key": "before-confirmation", "text": "unsafe"}) as blocked:
            assert blocked() == {"error": "Gateway session reset is unresolved"}
        host.communicate(input="\n", timeout=10)
        assert host.returncode == 0 and not ingress.exists()
        skip_end.unlink()
        host = launch()
        ready(host, f"http://127.0.0.1:{port}/readyz")
        assert send("after reset recovery", "recover-reset")["status"] == "started"
        recovered = wait_for_state(lambda state: state["sessions"][canonical]["epoch"] == 2
                                  and bool(state["sessions"][canonical]["history"]))
        assert recovered["sessions"][canonical]["history"][-1] == {
            "kind": "assistant", "value": "Rust kernel [0] after reset recovery",
        }, recovered
        assert len(stop_events()) == 3, stop_events()
        print("PASS after restart a committed OpenClaw reset is recovered from the native boundary")
    except BaseException:
        print(log_path.read_text()[-12000:])
        raise
    finally:
        release.touch()
        if host.poll() is None:
            try:
                host.communicate(input="\n", timeout=10)
            except subprocess.TimeoutExpired:
                host.kill()
                host.wait()


def main():
    parser = argparse.ArgumentParser()
    for name in ("node", "cli", "host"):
        parser.add_argument(name, type=lambda path: Path(path).resolve(strict=True))
    parser.add_argument("--dsh-root", type=lambda path: Path(path).resolve(strict=True))
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--agentcore", type=lambda path: Path(path).resolve(strict=True))
    mode.add_argument("--harness", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="aios-gw-") as scratch:
        if args.agentcore:
            probe_agentcore(args, Path(scratch))
        elif args.harness:
            probe_harness(args, Path(scratch))
        else:
            probe(args, Path(scratch))


if __name__ == "__main__":
    main()
