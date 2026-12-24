"""Observe command hooks in the installed Claude Code CLI, using a loopback model."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shlex
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread

from native_agent import AGENT, agent, follow, submit, write


class AnthropicFixture(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path.startswith("/v1/messages/count_tokens"):
            data = b'{"input_tokens":42}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(data)
            return
        if self.path == "/v1/chat/completions":
            self.chat_completion(body)
            return
        assert self.path.startswith("/v1/messages"), self.path
        self.server.requests.append(body)
        has_result = any(
            isinstance(row["content"], list)
            and any(item.get("type") == "tool_result" for item in row["content"])
            for row in body["messages"]
        )
        if has_result:
            block = {"type": "text", "text": "model received the result"}
            reason = "end_turn"
        else:
            block = {"type": "tool_use", "id": "toolu_aios_probe", "name": "Read",
                     "input": {"file_path": str(self.server.first_file)}}
            reason = "tool_use"

        message = {"id": f"msg_aios_{len(self.server.requests)}", "type": "message",
                   "role": "assistant", "model": body["model"], "content": [],
                   "stop_reason": None, "stop_sequence": None,
                   "usage": {"input_tokens": 50, "output_tokens": 0}}
        self.send_response(200)
        if not body.get("stream"):
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            message.update(content=[block], stop_reason=reason)
            self.wfile.write(json.dumps(message).encode())
            return

        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        delta = ({"type": "input_json_delta", "partial_json": json.dumps(block["input"])}
                 if reason == "tool_use" else {"type": "text_delta", "text": block["text"]})
        start = {**block, **({"input": {}} if reason == "tool_use" else {"text": ""})}
        events = [
            {"type": "message_start", "message": message},
            {"type": "content_block_start", "index": 0, "content_block": start},
            {"type": "content_block_delta", "index": 0, "delta": delta},
            {"type": "content_block_stop", "index": 0},
            {"type": "message_delta", "delta": {"stop_reason": reason, "stop_sequence": None},
             "usage": {"output_tokens": 20}},
            {"type": "message_stop"},
        ]
        for event in events:
            self.wfile.write(f'event: {event["type"]}\ndata: {json.dumps(event)}\n\n'.encode())
        self.wfile.flush()

    def chat_completion(self, body):
        self.server.aios_requests.append(body)
        has_result = any(row["role"] == "tool" for row in body["messages"])
        has_revision = any("AIOS_PROBE_CONTINUE_BEFORE_TERMINAL" in str(row.get("content"))
                           for row in body["messages"])
        if has_result:
            message = {"content": "revised answer" if has_revision else "model received the result"}
        else:
            message = {"tool_calls": [{"id": "toolu_aios_probe", "type": "function",
                         "function": {"name": "Read", "arguments": json.dumps({
                             "file_path": str(self.server.first_file),
                         })}}]}
        output = json.dumps({"choices": [{"message": message,
                                         "finish_reason": "stop" if has_result else "tool_calls"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(output)))
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(output)

    def log_message(self, *_args):
        pass


def run_shared_config(args, root, workspace, settings, trace, server, mode, driver):
    trace.unlink(missing_ok=True)
    server.aios_requests.clear()
    reader = root / "reader.py"
    reader.write_text("""
import json, sys
from pathlib import Path
workspace = Path(sys.argv[1])
for line in sys.stdin:
    frame = json.loads(line)
    method = frame.get("method")
    if frame.get("control"):
        continue
    if method == "describe":
        result = ["tool"]
    elif method == "tool.list":
        result = [{"name":"Read","description":"Read a probe document",
                   "input_schema":{"type":"object","required":["file_path"],
                                   "properties":{"file_path":{"type":"string"}}}}]
    elif method == "tool.execute":
        path = Path(frame["args"]["arguments"]["file_path"])
        assert path in {workspace / "original.txt", workspace / "rewritten.txt"}
        result = {"data":path.read_text(),"failed":False}
    elif method == "shutdown":
        print(json.dumps({"id":frame["id"],"v":1,"value":None}), flush=True)
        break
    else:
        raise ValueError(method)
    print(json.dumps({"id":frame["id"],"v":1,"value":result}), flush=True)
""", encoding="utf-8")
    config = root / f"aios-{mode}-{driver}.json"
    options = {
        "version": 1, "agent": "claude-reference", "state": str(root / f"ledger-{mode}-{driver}"),
        "model": {"endpoint": f"http://127.0.0.1:{server.server_port}/v1/chat/completions", "name": "fixture"},
        "initial_profile": "shared",
        "profiles": {"shared": {"driver": driver, "tools": ["reader"], "hooks": ["claude"]}},
        "workers": [
            {"id": "reader", "program": sys.executable, "args": [str(reader), str(workspace)],
             "capabilities": ["tool"]},
            {"id": "claude", "program": args.node,
             "args": [str(AGENT / "adapters/claude-settings.mjs"), str(settings), str(workspace)],
             "capabilities": ["before_prompt", "before_tool", "after_tool"]
             + (["before_finish"] if mode == "continue" else [])},
        ],
    }
    if driver != "rust":
        script, source = ("dsh-loop.mjs", args.dsh_root) if driver == "dsh" else ("openclaw-loop.mjs", args.openclaw_core)
        options["workers"].append({"id": driver, "program": args.node,
                                   "args": [str(AGENT / "adapters" / script), source],
                                   "capabilities": ["loop"]})
    mixed = mode == "continue" and driver == "dsh" and args.openclaw_hook_runner
    openclaw_trace = root / "openclaw-trace.jsonl"
    if mixed:
        plugin = root / "openclaw-layer.mjs"
        plugin.write_text(f"""
import {{ appendFileSync }} from "node:fs";
const record = (phase, event, context) => appendFileSync({json.dumps(str(openclaw_trace))},
    JSON.stringify({{ phase, event, context }}) + "\\n");
export default {{ id: "openclaw-layer", register(api) {{
  api.on("before_agent_run", (event, context) => {{
    record("before", event, context);
    if (event.prompt === "block before inference") return {{ outcome: "block", reason: "native gate" }};
  }});
  api.on("after_tool_call", (event, context) => record("tool", event, context), {{ matcher: ["Read"] }});
  api.on("before_agent_finalize", (event, context) => {{
    record("finish", event, context);
    return {{ action: "revise", retry: {{ instruction: "OPENCLAW_FINAL_REVIEW", idempotencyKey: "review" }} }};
  }});
}} }};
""", encoding="utf-8")
        options["profiles"]["shared"]["hooks"].insert(0, "openclaw-hooks")
        options["workers"].append({"id": "openclaw-hooks", "program": args.node,
            "args": [str(AGENT / "adapters/openclaw-hooks.mjs"), args.openclaw_hook_runner, str(plugin)],
            "capabilities": ["before_run", "after_tool", "before_finish"]})
    write(config, options)
    with agent(args.agent, config) as process:
        state = follow(process, submit(process, mode, "Read the requested file."))
        assert state["state"] == "completed", state
        if mixed:
            rejected = follow(process, submit(process, "openclaw-gate", "block before inference"))
            assert rejected == {"state": "failed", "detail": "native gate"}, rejected
    records = [json.loads(line) for line in trace.read_text().splitlines()]
    events = [row["hook_event_name"] for row in records]
    assert len(server.aios_requests) == (3 if mode == "continue" else 2), server.aios_requests
    assert events[:2] == ["UserPromptSubmit", "PreToolUse"], events
    assert records[1]["tool_use_id"] == "toolu_aios_probe"
    assert records[1]["tool_input"]["file_path"] == str(server.first_file)
    assert "AIOS_PROBE_PROMPT_CONTEXT" in json.dumps(server.aios_requests[0])
    if mode == "deny":
        assert events == ["UserPromptSubmit", "PreToolUse"], events
        assert "AIOS_PROBE_REJECTED_READ" in json.dumps(server.aios_requests[1])
    else:
        expected = ["UserPromptSubmit", "PreToolUse", "PostToolUse"]
        assert events == (expected + ["Stop", "Stop"] if mode == "continue" else expected), events
        assert records[2]["tool_input"]["file_path"] == str(workspace / "rewritten.txt")
        assert "rewritten sentinel" in records[2]["tool_response"]
        assert "AIOS_PROBE_POST_CONTEXT" in json.dumps(server.aios_requests[1])
        if mode == "continue":
            assert records[3]["stop_hook_active"] is False
            assert records[4]["stop_hook_active"] is True
            assert records[3]["last_assistant_message"] == "model received the result", records[3]
            assert records[4]["last_assistant_message"] == "revised answer", records[4]
            context = [row for row in server.aios_requests[-1]["messages"]
                       if "AIOS_PROBE_CONTINUE_BEFORE_TERMINAL" in str(row.get("content"))]
            assert len(context) == 1 and "claude" in context[0]["content"], context
            assert state["detail"] == "revised answer", state
            if mixed:
                native = [json.loads(line) for line in openclaw_trace.read_text().splitlines()]
                assert [row["phase"] for row in native] == ["before", "tool", "finish", "finish", "before"], native
                assert native[1]["event"]["params"]["file_path"] == str(workspace / "rewritten.txt")
                assert "rewritten sentinel" in native[1]["event"]["result"]
                assert native[2]["context"]["runId"] == native[3]["context"]["runId"]
                assert native[3]["event"]["stopHookActive"] is True
                assert "OPENCLAW_FINAL_REVIEW" in context[0]["content"] and "openclaw-hooks" in context[0]["content"]
                assert native[4]["event"]["messages"][-1]["content"][0]["text"] == "revised answer"
                print("PASS OpenClaw and Claude Hooks enforce their decisions on one DSH turn and one Rust ledger")
    print(f"PASS AIOS {driver} Loop and Claude Code use the same unedited settings file: {mode}")


def run(args, root, server):
    transcript = root / "hook-trace.jsonl"
    admin = root / "config"
    admin.mkdir()
    workspace = root / "workspace"
    workspace.mkdir()
    original, rewritten = workspace / "original.txt", workspace / "rewritten.txt"
    original.write_text("original sentinel", encoding="utf-8")
    rewritten.write_text("rewritten sentinel", encoding="utf-8")
    server.first_file = original
    script = root / "hook.py"
    script.write_text("""
import json, pathlib, sys
trace, rewritten, mode = sys.argv[1:]
row = json.load(sys.stdin)
event = row["hook_event_name"]
with pathlib.Path(trace).open("a") as log:
    log.write(json.dumps(row) + "\\n")
if event == "UserPromptSubmit":
    print("AIOS_PROBE_PROMPT_CONTEXT")
if event == "PreToolUse":
    if mode == "deny":
        print("AIOS_PROBE_REJECTED_READ", file=sys.stderr)
        sys.exit(2)
    print(json.dumps({"hookSpecificOutput":{"hookEventName":event,
                                           "updatedInput":{"file_path":rewritten}}}))
if event == "PostToolUse":
    print(json.dumps({"hookSpecificOutput":{"hookEventName":event,
                                           "additionalContext":"AIOS_PROBE_POST_CONTEXT"}}))
if event == "Stop" and mode == "continue" and not row["stop_hook_active"]:
    print(json.dumps({"decision":"block", "reason":"AIOS_PROBE_CONTINUE_BEFORE_TERMINAL"}))
""", encoding="utf-8")
    env = {
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "CLAUDE_CONFIG_DIR": str(admin),
        "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{server.server_port}",
        "ANTHROPIC_API_KEY": "local-test-placeholder",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS": "1",
        "DISABLE_AUTOUPDATER": "1",
    }
    for mode in ("rewrite", "deny", "continue"):
        transcript.unlink(missing_ok=True)
        server.requests.clear()
        command = shlex.join([sys.executable, str(script), str(transcript), str(rewritten), mode])
        settings = root / "hooks.json"
        hooks = {}
        events = ["UserPromptSubmit", "PreToolUse", "PostToolUse", "PostToolUseFailure"]
        if mode == "continue":
            events.append("Stop")
        for event in events:
            group = {"hooks": [{"type": "command", "command": command}]}
            if event in {"PreToolUse", "PostToolUse", "PostToolUseFailure"}:
                group["matcher"] = "^Read$"
            hooks[event] = [group]
        settings.write_text(json.dumps({"hooks": hooks}), encoding="utf-8")
        result = subprocess.run(
            [args.claude, "-p", "Read the requested file.",
             "--model", "claude-sonnet-4-6", "--tools", "Read", "--allowedTools", "Read",
             "--settings", settings, "--setting-sources", "user", "--output-format", "json"],
            cwd=workspace, env=env, text=True, capture_output=True, timeout=40,
        )
        assert result.returncode == 0, (result.stdout, result.stderr)
        records = [json.loads(line) for line in transcript.read_text().splitlines()]
        events = [row["hook_event_name"] for row in records]
        assert len(server.requests) == (3 if mode == "continue" else 2), len(server.requests)
        assert events[0] == "UserPromptSubmit" and events[1] == "PreToolUse", events
        call = records[1]
        assert call["tool_use_id"] == "toolu_aios_probe" and call["tool_input"]["file_path"] == str(original)
        assert call["session_id"] and call["cwd"] == str(workspace) and call["transcript_path"]
        assert "AIOS_PROBE_PROMPT_CONTEXT" in json.dumps(server.requests[0])
        if mode != "deny":
            expected = ["UserPromptSubmit", "PreToolUse", "PostToolUse"]
            assert events == (expected + ["Stop", "Stop"] if mode == "continue" else expected), events
            assert records[2]["tool_input"]["file_path"] == str(rewritten), records[2]
            assert "rewritten sentinel" in json.dumps(records[2]["tool_response"])
            assert "AIOS_PROBE_POST_CONTEXT" in json.dumps(server.requests[1])
            if mode == "continue":
                assert records[3]["stop_hook_active"] is False
                assert records[4]["stop_hook_active"] is True
                assert "AIOS_PROBE_CONTINUE_BEFORE_TERMINAL" in json.dumps(server.requests[2])
        else:
            assert "PostToolUse" not in events and "rewritten sentinel" not in json.dumps(server.requests)
            assert "AIOS_PROBE_REJECTED_READ" in json.dumps(server.requests[1])
            assert events == ["UserPromptSubmit", "PreToolUse"], events
        print(f"PASS native Claude Code {mode}: {' -> '.join(events)}")
        print(f"PreToolUse payload fields: {', '.join(sorted(call))}")
        if args.agent:
            run_shared_config(args, root, workspace, settings, transcript, server, mode, "rust")
            if mode == "continue":
                if args.openclaw_core:
                    run_shared_config(args, root, workspace, settings, transcript, server, mode, "openclaw")
                if args.dsh_root:
                    run_shared_config(args, root, workspace, settings, transcript, server, mode, "dsh")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--claude", required=True, type=Path)
    parser.add_argument("--agent", type=Path)
    parser.add_argument("--node", type=Path)
    parser.add_argument("--openclaw-core")
    parser.add_argument("--openclaw-hook-runner")
    parser.add_argument("--dsh-root")
    args = parser.parse_args()
    if args.agent:
        if not args.node:
            parser.error("--agent requires --node")
        args.node = str(args.node.resolve())
        args.agent = args.agent.resolve()
    with TemporaryDirectory(prefix="aios-claude-native-") as directory:
        with ThreadingHTTPServer(("127.0.0.1", 0), AnthropicFixture) as server:
            server.requests = []
            server.aios_requests = []
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                run(args, Path(directory), server)
            finally:
                server.shutdown()
                thread.join()


if __name__ == "__main__":
    main()
