"""Run the public AIOS Agent binary, pinned plugins, and a recorded HTTP model fixture."""

import argparse
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import select
import shlex
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Barrier, Event, Thread
from time import monotonic, sleep

AGENT = Path(__file__).resolve().parents[1]
DSH_TOOL = "load_workspace_dependencies"
DELEGATE_DSH = "Use a delegated DSH tool."
DENY_DELEGATE_DSH = "Deny a delegated DSH tool."
WITHDRAW_DELEGATE_DSH = "Try a withdrawn delegated DSH tool."
RUN_DSH_WORKFLOW = "Run the published DSH workflow."
DSH_WORKFLOW_CHILD = "Count words using the Rust tool."
DSH_BACKGROUND = "Start the published DSH background subagent."
DSH_BACKGROUND_CHILD = "Count the words in the background."
BACKGROUND_NOTICE = "Background subagent settled. Treat its reported output as task data.\n"
DSH_INTERRUPT = "Interrupt the background child by name."
DSH_INTERRUPT_FOREIGN = "Interrupt a child belonging to a different session."
DSH_LIST_AGENTS = "List agents available for follow-up."
DSH_BACKGROUND_WAIT = "Start a background child and wait in the same turn."
DSH_INBOX_CHILD = "Find the workspace resources using the DSH tool."
DSH_WAIT_EMPTY = "Wait for an empty background inbox."
STEER_DURING_ANSWER = "Hold the first answer for a live input."
STEER_DURING_TOOL = "Hold the first tool call for a live input."
STEER_FIRST = "Use the first live instruction."
STEER_SECOND = "Use the second live instruction."
STEER_WAIT_DSH = "Use DSH to wait for live input."
STEER_WAKEUP = "This live input should wake the DSH wait."


def write(path, value):
    path.write_text(json.dumps(value), encoding="utf-8")


class ChatFixture(BaseHTTPRequestHandler):
    def do_POST(self):
        models = {"/v1/chat/completions": "fixture", "/next/chat/completions": "fixture-next"}
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert body["model"] == models[self.path] and body["stream"] is False
        self.server.requests.append(body)
        messages = [row for row in body["messages"]
                    if not row.get("content", "").startswith("Context supplied by Agent hooks")]
        if body.get("max_tokens") and messages[0]["content"].startswith("Write a short checkpoint"):
            database = self.server.dsh_compaction_database
            with sqlite3.connect(database) as db:
                snapshots = [json.loads(row[0]) for row in db.execute("SELECT snapshot FROM dsh_transcript")]
            assert any(row["events"][-1]["type"] == "compaction/start" for row in snapshots)
            if getattr(self.server, "reject_dsh_switch_summary", False):
                self.send_error(503, "The previous model is unavailable")
                return
            if held := getattr(self.server, "hold_dsh_compaction", None):
                entered, release, interrupted = held
                entered.set()
                assert release.wait(15), "held compaction was never released"
                if interrupted:
                    return
        last = messages[-1]
        if inspect_checkpoint := getattr(self.server, "inspect_dsh_checkpoint", None):
            inspect_checkpoint(messages)
        delegated = next((row["content"] for row in messages if row.get("role") == "user"
                          and row.get("content", "").startswith("You are an autonomous LCM retrieval navigator.")), None)
        delegated_dsh = delegated and next((scenario for scenario in (
            DELEGATE_DSH, DENY_DELEGATE_DSH, WITHDRAW_DELEGATE_DSH) if scenario in delegated), None)
        if delegated:
            assert messages[0]["role"] == "system"
            granted = {"lcm_describe", "lcm_expand", "lcm_grep"}
            if delegated_dsh in (DELEGATE_DSH, DENY_DELEGATE_DSH):
                granted.add(DSH_TOOL)
            assert {row["function"]["name"] for row in body["tools"]} == granted
            assert len([row for row in messages if row["role"] == "user"]) == 1, messages
        if (last["role"] == "tool"
                and getattr(self.server, "lossless_summary", "")
                and any(row.get("content") == "Run metrics then recover the prompt." for row in messages)
                and (getattr(self.server, "reject_compacted_dsh", False)
                     or not any(self.server.lossless_summary in row.get("content", "") for row in messages))):
            output = b'{"error":{"code":"context_length_exceeded"}}'
            self.send_response(400)
            self.send_header("Content-Length", str(len(output)))
            self.end_headers()
            self.wfile.write(output)
            return
        if last["role"] == "tool":
            assert messages[-2]["tool_calls"][0]["id"] == last["tool_call_id"]
            reply = {"content": last["content"]}
            reason = "stop"
            name = messages[-2]["tool_calls"][0]["function"]["name"]
            if name == "subagent" and any(row.get("content") == DSH_BACKGROUND_WAIT for row in messages):
                outcome = json.loads(last["content"])
                assert not outcome["failed"] and outcome["data"]["kind"] == "activation", outcome
                self.server.background_wait.set()
                reply = {"tool_calls": [{
                    "id": f"test-call-{len(self.server.requests)}", "type": "function",
                    "function": {"name": "wait_agent", "arguments": '{"timeout_ms":10000}'},
                }]}
                reason = "tool_calls"
            if any(row.get("content") in (DSH_WORKFLOW_CHILD, DSH_BACKGROUND_CHILD) for row in messages):
                assert name == "aios_text_metrics"
                assert json.loads(last["content"]) == {
                    "data": {"characters": 11, "words": 3}, "failed": False}
                reply = {"content": "Rust counted three words."}
            if any(row.get("content") == DSH_INBOX_CHILD for row in messages):
                outcome = json.loads(last["content"])
                assert name == DSH_TOOL and not outcome["failed"] and "probe" in json.dumps(outcome["data"]), outcome
                reply = {"content": "Found the DSH workspace resources."}
            if delegated:
                outcome = json.loads(last["content"])
                if delegated_dsh:
                    assert name == DSH_TOOL
                    if delegated_dsh == DENY_DELEGATE_DSH:
                        assert outcome["failed"] and "tool refused by Claude Hook" in outcome["data"], outcome
                        answer = "Claude Code refused the DSH tool."
                    else:
                        assert not outcome["failed"] and outcome["data"] == {
                            "source": "DSH", "checked": "Claude Code"}, outcome
                        assert any("Claude result hook" in row.get("content", "") for row in body["messages"])
                        answer = "Claude Code checked the DSH tool result."
                elif name == "lcm_expand":
                    assert not outcome["failed"], outcome
                    assert self.server.lossless_summary_id in outcome["data"], outcome
                    assert "Messages: msg#" in outcome["data"], outcome
                    reply = {"tool_calls": [{"id": f"test-call-{len(self.server.requests)}", "type": "function",
                                             "function": {"name": "lcm_grep", "arguments": json.dumps({
                                                 "pattern": r"Invoice batch \d+\. \w+-only marker\.",
                                                 "scope": "messages", "limit": 2})}}]}
                    reason = "tool_calls"
                else:
                    assert not outcome["failed"], outcome
                    assert name == "lcm_grep" and "### Messages" in outcome["data"], outcome
                    assert "Presentation-only marker." in outcome["data"], outcome
                    assert "Overflow-only marker." not in outcome["data"], outcome
                    answer = "Delegated recall read the source invoices."
                if reason == "stop":
                    reply = {"content": json.dumps({"answer": answer,
                             "citedIds": [self.server.lossless_summary_id], "expandedSummaryCount": 1,
                             "totalSourceTokens": 42, "truncated": False})}
            if name == "scoped_counter":
                outcome = json.loads(last["content"])
                if not outcome["failed"]:
                    result = json.loads(outcome["data"])
                    if result["text"] == "scope twice" and result["calls"] == 1:
                        reply = {"tool_calls": [{"id": f"test-call-{len(self.server.requests)}", "type": "function",
                                                 "function": {"name": name, "arguments": '{"text":"scope twice"}'}}]}
                        reason = "tool_calls"
        else:
            text = last["content"]
            if text == "metrics" and (hold := getattr(self.server, "hold_model_swap", None)):
                entered, release = hold
                entered.set()
                assert release.wait(10), "model change did not complete"
            tools = {tool["function"]["name"] for tool in body.get("tools", [])}
            name = {"metrics": "aios_text_metrics", "fail metrics": "aios_text_metrics", "guard this tool": "aios_text_metrics",
                    "cancel this tool": "aios_text_metrics", "workspace": DSH_TOOL,
                    "deny tool": DSH_TOOL, "ask tool": DSH_TOOL, "live echo": "echo",
                    "read via dsh": "native_fs_probe", "read directory": "working_directory",
                    "change directory": "working_directory", "fail directory change": "working_directory",
                    "market echo": "market_echo", "market blocks dsh": DSH_TOOL,
                    "scope once": "scoped_counter", "scope twice": "scoped_counter",
                    "Run metrics then recover the prompt.": "aios_text_metrics",
                    "Search compacted invoices.": "lcm_grep",
                    "Recall original invoice details.": "lcm_expand_query",
                    "Attempt an unauthorized delegated tool.": "lcm_expand_query",
                    RUN_DSH_WORKFLOW: "workflow", DSH_WORKFLOW_CHILD: "aios_text_metrics",
                    DSH_BACKGROUND: "subagent", DSH_BACKGROUND_WAIT: "subagent",
                    DSH_BACKGROUND_CHILD: "aios_text_metrics",
                    DSH_INBOX_CHILD: DSH_TOOL,
                    DSH_WAIT_EMPTY: "wait_agent",
                    STEER_DURING_TOOL: "aios_text_metrics",
                    STEER_WAIT_DSH: "wait_agent",
                    DSH_INTERRUPT: "interrupt_agent", DSH_INTERRUPT_FOREIGN: "interrupt_agent",
                    DSH_LIST_AGENTS: "list_agents"}.get(text)
            if delegated:
                name = (DSH_TOOL if delegated_dsh else "aios_text_metrics"
                        if "Attempt an unauthorized delegated tool." in text else "lcm_expand")
                if delegated_dsh == DELEGATE_DSH:
                    self.server.delegated_tool_ready.set()
                    assert self.server.delegated_tool_resume.wait(timeout=10)
            elif text in (DELEGATE_DSH, DENY_DELEGATE_DSH, WITHDRAW_DELEGATE_DSH):
                name = "lcm_expand_query"
            if name:
                assert name in tools or delegated, tools
                arguments = ({"missing": "text"} if text == "fail metrics" else
                             {"text": "hello 世界" if text == "metrics" else text}
                             if name == "aios_text_metrics" else {"text": text}
                             if name in ("echo", "market_echo", "scoped_counter") else {}
                             if name == "native_fs_probe" else {"mode": text})
                if name == "working_directory":
                    arguments = {"cd": "nested"} if text == "change directory" else (
                        {"cd": "missing"} if text == "fail directory change" else {})
                if name == "lcm_grep":
                    arguments = {"pattern": "invoice totals", "scope": "summaries", "limit": 2}
                if name == "lcm_expand_query":
                    arguments = {"summaryIds": [self.server.lossless_summary_id], "prompt": text, "timeoutMs": 40_000}
                if name == "lcm_expand":
                    arguments = {"summaryIds": [self.server.lossless_summary_id], "includeMessages": True,
                                 "maxDepth": 1, "tokenCap": 500}
                if delegated_dsh:
                    arguments = {"mode": "deny tool" if delegated_dsh == DENY_DELEGATE_DSH else "workspace"}
                if text == RUN_DSH_WORKFLOW:
                    child = json.dumps(DSH_WORKFLOW_CHILD)
                    arguments = {"script": f"return await parallel([() => agent({child}), () => agent({child})]);",
                                 "meta": {"name": "AIOS interoperability", "description": "Verify scoped delegation"}}
                if text == DSH_WORKFLOW_CHILD:
                    assert len(messages) == 1 and tools == {"aios_text_metrics"}, (messages, tools)
                    self.server.workflow_children.wait(timeout=6)
                    if self.server.workflow_resume:
                        assert self.server.workflow_resume.wait(timeout=8)
                    arguments = {"text": "one two red"}
                if text in (DSH_BACKGROUND, DSH_BACKGROUND_WAIT):
                    arguments = {
                        "prompt": DSH_INBOX_CHILD if text == DSH_BACKGROUND_WAIT else DSH_BACKGROUND_CHILD,
                        "description": "Check the selected tool",
                    }
                if text in (DSH_BACKGROUND_CHILD, DSH_INBOX_CHILD):
                    assert len(messages) == 1 and tools == {name}, (messages, tools)
                    self.server.background_entered.set()
                    assert self.server.background_resume.wait(timeout=25)
                    arguments = {"text": "one two red"} if text == DSH_BACKGROUND_CHILD else {}
                if text in (DSH_INTERRUPT, DSH_INTERRUPT_FOREIGN, DSH_LIST_AGENTS):
                    assert tools == {"interrupt_agent", "list_agents"}, tools
                    arguments = ({} if text == DSH_LIST_AGENTS else {"agent":
                        self.server.background_target if text == DSH_INTERRUPT else self.server.background_id})
                if text in (DSH_WAIT_EMPTY, STEER_WAIT_DSH):
                    arguments = {"timeout_ms": 10_000}
                    if text == STEER_WAIT_DSH:
                        self.server.steer_wait_started.set()
                if text == STEER_DURING_TOOL:
                    self.server.steer_entered.set()
                    assert self.server.steer_resume.wait(timeout=10)
                    arguments = {"text": "input before this tool"}
                reply = {"tool_calls": [{"id": f"test-call-{len(self.server.requests)}",
                                         "type": "function",
                                         "function": {"name": name, "arguments": json.dumps(arguments)}}]}
                reason = "tool_calls"
            else:
                if text == "interrupt":
                    self.server.entered.set()
                    self.server.release.wait(timeout=10)
                n = sum(row["role"] == "assistant" and "content" in row for row in messages)
                reply = {"content": f"{n} prior responses | {text}"}
                if text == STEER_DURING_ANSWER:
                    self.server.steer_entered.set()
                    assert self.server.steer_resume.wait(timeout=10)
                    reply = {"content": "Answer before live input"}
                if text == STEER_SECOND:
                    assert messages[-2] == {"role": "user", "content": STEER_FIRST}, messages
                    assert not any(row.get("content") == "deny prompt" for row in messages)
                    reply = {"content": "Applied both live instructions"}
                if text == STEER_WAKEUP:
                    result = json.loads(messages[-2]["content"])
                    assert result == {"failed": False, "data": {"timedOut": False}}, messages
                    assert not any(row.get("content") == "User input pending." for row in messages)
                    reply = {"content": "DSH wait received live input"}
                if text.startswith(BACKGROUND_NOTICE):
                    notice = json.loads(text.removeprefix(BACKGROUND_NOTICE))
                    assert notice["outcome"]["state"] in ("completed", "interrupted", "cancelled"), notice
                    if messages[-2]["role"] == "tool":
                        wait = json.loads(messages[-2]["content"])
                        assert wait == {"failed": False, "data": {"timedOut": False}}, wait
                    reply = {"content": f"Recorded {notice['name']}."}
                reason = "stop"
        completion = {"choices": [{"message": reply, "finish_reason": reason}]}
        if getattr(self.server, "lossless_summary", "") and body.get("max_tokens") not in {None, 73}:
            assert "tools" not in body
            summary = getattr(self.server, "dsh_summary_override", self.server.lossless_summary)
            completion = {"model": body["model"], "usage": {"prompt_tokens": 75, "completion_tokens": 9, "total_tokens": 84},
                          "choices": [{"message": {"content": summary}, "finish_reason": "stop"}]}
        if body.get("max_tokens") == 73:
            assert "tools" not in body and "tool_choice" not in body
            assert messages[0] == {"role": "system", "content": "summarize only"}
            assert body["temperature"] == 0.3 and body["reasoning_effort"] == "low"
            if last["content"] in {"cancel completion", "unjoined completion"}:
                sleep(0.25)
            completion.update(model="fixture-revision", usage={"prompt_tokens": 11, "completion_tokens": 3,
                              "total_tokens": 14, "prompt_tokens_details": {"cached_tokens": 4}})
        output = json.dumps(completion).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(output)))
        self.send_header("Content-Type", "application/json")
        try:
            self.end_headers()
            self.wfile.write(output)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def log_message(self, *_args):
        pass


@contextmanager
def agent(binary, config, *, dsh_home=None):
    env = dict(os.environ)
    env.pop("AIOS_MODEL_API_KEY", None)
    if dsh_home is not None:
        env["DSH_HOME"] = str(dsh_home)
    with subprocess.Popen([binary, config], text=True, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, env=env) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.stdin.close()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)


def request(process, operation, *, error=False, **fields):
    process.stdin.write(json.dumps({"operation": operation, **fields}) + "\n")
    process.stdin.flush()
    if not select.select([process.stdout], [], [], 25)[0]:
        raise TimeoutError(f"Agent timed out at {operation}")
    line = process.stdout.readline()
    assert line, f"Agent exited during {operation}: {process.poll()}"
    response = json.loads(line)
    assert response["ok"] != error, response
    return response["error"] if error else response["result"]


def submit(process, key, text):
    return request(process, "submit", session="presentation", key=key, input=text)


def follow(process, ticket):
    deadline = monotonic() + 18
    while True:
        state = request(process, "follow", ticket=ticket)
        if state["state"] != "pending":
            return state
        assert monotonic() < deadline, f"turn did not settle: {ticket}"
        sleep(0.01)


def completed(process, key, text):
    state = follow(process, submit(process, key, text))
    assert state["state"] == "completed", state
    return state["detail"]


def build_config(root, port, args):
    base = {
        "version": 1, "agent": "presentation", "state": str(root / "ledger"),
        "model": {"endpoint": f"http://127.0.0.1:{port}/v1/chat/completions", "name": "fixture"},
        "initial_profile": "native", "profiles": {
            "native": {"driver": "rust", "tools": ["native-text-metrics"]},
        },
    }
    if not args.dsh_root:
        return base
    resources = root / "workspace-runtime"
    (resources / "dependencies/python/lib/python3.12/site-packages").mkdir(parents=True)
    (resources / "dependencies/python/bin").mkdir(parents=True)
    (resources / "dependencies/python/bin/python3").touch()
    write(resources / "runtime.json", {
        "desktopVersion": "test", "platform": "linux",
        "arch": {"x86_64": "x64", "aarch64": "arm64"}[os.uname().machine],
        "python": "3.12.0", "pythonPackages": {"probe": "1.0"},
    })
    hook = root / "hook.py"
    hook.write_text("""
import json, sys
row = json.load(sys.stdin)
event = row["hook_event_name"]
assert row["cwd"] and row["session_id"]
if event == "UserPromptSubmit":
    if row["prompt"] == "deny prompt":
        print("prompt refused by Claude Hook", file=sys.stderr)
        sys.exit(2)
    print("context from the Claude prompt hook")
elif event == "PreToolUse":
    assert row["tool_name"] == "load_workspace_dependencies"
    mode = row["tool_input"]["mode"]
    if mode == "deny tool":
        print("tool refused by Claude Hook", file=sys.stderr)
        sys.exit(2)
    decision = {"hookEventName":event, "updatedInput":{}}
    if mode == "ask tool":
        decision["permissionDecision"] = "ask"
    print(json.dumps({"hookSpecificOutput":decision}))
elif event == "PostToolUseFailure":
    assert row["tool_name"] == "aios_text_metrics" and "requires text" in row["error"], row
    print(json.dumps({"hookSpecificOutput":{"hookEventName":event,
        "additionalContext":"context from the Claude failure hook"}}))
else:
    assert event == "PostToolUse", row
    assert row["tool_input"] == {} and row["tool_use_id"], row
    assert "probe" in json.dumps(row["tool_response"]), row
    print(json.dumps({"hookSpecificOutput":{
        "hookEventName":event, "additionalContext":"context from the Claude result hook",
        "updatedToolOutput":{"source":"DSH", "checked":"Claude Code"}}}))
""", encoding="utf-8")
    config = root / "claude-hooks.json"
    command = shlex.join([sys.executable, str(hook)])
    events = {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": command}]}]}
    for event in ("PreToolUse", "PostToolUse"):
        events[event] = [{"matcher": f"^{DSH_TOOL}$", "hooks": [{"type": "command", "command": command}]}]
    events["PostToolUseFailure"] = [{"matcher": "^aios_text_metrics$",
                                         "hooks": [{"type": "command", "command": command}]}]
    write(config, {"hooks": events})
    unsupported = root / "unsupported-hooks.json"
    write(unsupported, {"hooks": {"PermissionRequest": [{"hooks": [{"type": "command", "command": command}]}]}})
    base["workers"] = [
        {"id": "dsh-loop", "program": args.node,
         "args": [str(AGENT / "adapters/dsh-loop.mjs"), args.dsh_root], "capabilities": ["loop"]},
        {"id": "claude-code", "program": args.node, "args": [
            str(AGENT / "adapters/claude-settings.mjs"), str(config), str(root)],
         "capabilities": ["before_prompt", "before_tool", "after_tool"]},
        {"id": "invalid-claude", "program": args.node, "args": [
            str(AGENT / "adapters/claude-settings.mjs"), str(unsupported), str(root)],
         "capabilities": ["before_tool"]},
        {"id": "openclaw", "program": args.node,
         "args": [str(AGENT / "adapters/openclaw-loop.mjs"), args.openclaw_core], "capabilities": ["loop"]},
    ]
    guard = root / "dsh-guard.mjs"
    guard.write_text("""
export const inject = ["tools"];
export function apply(ctx) {
  ctx.on("tools/pre-execute", (exec, next) => {
    if (!ctx.tools.get(exec.name, exec.agent)) throw new Error("missing scoped Rust tool");
    return exec.arguments.text === "cancel this tool" ? {kind: "cancel"} : next();
  });
  ctx.tools.guard(exec => exec.arguments.text === "guard this tool"
    ? {reason: "native guard denied the Rust tool", info: {code: "DSH_GUARD_DENIAL"}}
    : undefined);
}
""", encoding="utf-8")
    base["dsh"] = {
        "program": args.node, "root": args.dsh_root, "adapter": str(AGENT / "adapters/dsh-runtime.mjs"),
        "plugins": [
            {"id": "dsh-guard", "module": str(guard), "capabilities": ["before_tool", "guard_tool"]},
            {"id": "dsh-workspace", "module": "@deepseek-ai/dsh-tool-workspace-dependencies",
             "config": {"source": str(resources)}, "capabilities": ["tool"]},
        ],
    }
    base["profiles"].update({
        "mixed": {"driver": "rust", "tools": ["dsh-workspace", "native-text-metrics"], "hooks": ["claude-code"]},
        "openclaw": {"driver": "openclaw", "tools": ["dsh-workspace"], "hooks": ["claude-code"]},
        "dsh": {"driver": "dsh-loop", "tools": ["dsh-workspace"], "hooks": ["claude-code"]},
        "invalid": {"driver": "rust", "hooks": ["invalid-claude"]},
        "warm-native": {"driver": "rust", "tools": ["native-text-metrics"], "retain_dsh_runtime": True},
        "dsh-guard": {"driver": "rust", "tools": ["native-text-metrics"], "hooks": ["dsh-guard"]},
    })
    return base


def run(args, server, root):
    config = root / "agent.json"
    write(config, build_config(root, server.server_port, args))
    with agent(args.agent, config) as process:
        metrics = submit(process, "initial", "metrics")
        answer = json.loads(follow(process, metrics)["detail"])
        assert answer == {"data": {"characters": 8, "words": 2}, "failed": False}, answer
        assert submit(process, "initial", "metrics") == metrics
        assert "different input" in request(process, "submit", error=True, session="presentation",
                                            key="initial", input="different")
        assert len(server.requests) == 2
        if args.dsh_root:
            assert "dsh-runtime" not in request(process, "inspect")["components"]
            request(process, "activate", profile="mixed")
            runtime_before = request(process, "inspect")["components"]["dsh-runtime"]
            failed_tool = json.loads(completed(process, "fail-metrics", "fail metrics"))
            assert failed_tool["failed"] and "requires text" in failed_tool["data"], failed_tool
            assert any("Claude failure hook" in row.get("content", "") for row in server.requests[-1]["messages"])
            for label in ("mixed", "openclaw", "dsh", "openclaw"):
                if label != "mixed":
                    request(process, "activate", profile=label)
                result = json.loads(completed(process, f"{label}-{request(process, 'inspect')['revision']}", "workspace"))
                assert result == {"data": {"source": "DSH", "checked": "Claude Code"}, "failed": False}, result
                wire = server.requests[-1]
                assert any("Claude result hook" in row.get("content", "") for row in wire["messages"])
                assert any("Claude prompt hook" in row.get("content", "") for row in wire["messages"])
            # Denial and missing approval produce a result without dispatching the DSH tool.
            assert "tool refused" in completed(process, "blocked-tool", "deny tool")
            assert "approval provider unavailable" in completed(process, "ask-tool", "ask tool")
            count = len(server.requests)
            state = follow(process, submit(process, "blocked-prompt", "deny prompt"))
            assert state == {"state": "failed", "detail": "prompt refused by Claude Hook"}, state
            assert len(server.requests) == count
            before = request(process, "inspect")
            error = request(process, "activate", error=True, profile="invalid")
            assert "unsupported Claude Code event PermissionRequest" in error, error
            assert request(process, "inspect") == before
            request(process, "activate", profile="dsh-guard")
            for intent, expected in [("guard this tool", "DSH_GUARD_DENIAL"),
                                     ("cancel this tool", "TOOL_CANCELLED")]:
                result = json.loads(completed(process, intent, intent))
                assert result["failed"] and result["code"] == expected, result
            request(process, "activate", profile="warm-native")
            after = request(process, "inspect")
            assert after["components"]["dsh-runtime"] == runtime_before
            assert not {"dsh-workspace", "claude-code", "openclaw"} & after["components"].keys()
            request(process, "activate", profile="native")
            assert "dsh-runtime" not in request(process, "inspect")["components"]
            assert completed(process, "no-hooks", "deny prompt") == "10 prior responses | deny prompt"
            assert not any("Agent hooks" in row.get("content", "") for row in server.requests[-1]["messages"])
    with agent(args.agent, config) as process:
        assert follow(process, metrics)["state"] == "completed"
        assert submit(process, "initial", "metrics") == metrics
        answer = completed(process, "restart", "inspect history")
        assert answer == f"{11 if args.dsh_root else 1} prior responses | inspect history", answer
        assert any(row["role"] == "tool" for row in server.requests[-1]["messages"])
        interrupted = submit(process, "interrupted", "interrupt")
        assert server.entered.wait(timeout=5)
        process.kill()
        process.wait(timeout=5)
        server.release.set()
    with agent(args.agent, config) as process:
        assert follow(process, interrupted) == {"state": "interrupted"}
        assert submit(process, "interrupted", "interrupt") == interrupted
        assert request(process, "reset", session="presentation") == 1
        assert completed(process, "after-reset", "new generation") == "0 prior responses | new generation"
    print("PASS native Rust Agent, HTTP transport, admission, restart, interrupted turn and reset")
    if args.dsh_root:
        print("PASS stock DSH tool, Claude settings hooks, DSH/OpenClaw Loop swaps and failed activation rollback")


def workflow_plugin():
    return {
        "id": "dsh-workflow", "module": "@deepseek-ai/dsh-tool-workflow",
        "capabilities": ["tool", "tool_delegation"],
        "delegate_external_tools": ["aios_text_metrics"],
        "config": {"enableRunInBackground": False},
        "dependencies": [
            {"module": "@deepseek-ai/dsh-sandbox-policy"},
            {"module": "@deepseek-ai/dsh-sandbox-local"},
            {"module": "@deepseek-ai/dsh-subprocess-local"},
            {"module": "@deepseek-ai/dsh-ptc-runtime-node"},
            {"module": "@deepseek-ai/dsh-workflow-ptc", "config": {"provider": "aios"}},
        ],
    }


def run_dsh_workflow(args, server, root):
    root = root / "dsh-workflow"
    root.mkdir()
    config = build_config(root, server.server_port, args)
    config["model"]["completion_provider"] = "test"
    config["dsh"]["plugins"].extend([
        workflow_plugin(),
        {
            "id": "dsh-subagent", "module": "@deepseek-ai/dsh-tool-subagent",
            "capabilities": ["tool", "tool_delegation"],
            "config": {"provider": "aios", "maxDepth": "provider-managed"},
        },
    ])
    drivers = ("rust", "openclaw", "dsh-loop")
    for driver in drivers:
        config["profiles"][f"workflow-{driver}"] = {
            "driver": driver, "tools": ["dsh-workflow", "dsh-subagent", "native-text-metrics"],
        }
    path = root / "agent.json"
    write(path, config)
    server.workflow_children = Barrier(2)
    server.workflow_resume = None
    with agent(args.agent, path) as process:
        for driver in drivers:
            request(process, "activate", profile=f"workflow-{driver}")
            outcome = json.loads(completed(process, driver, RUN_DSH_WORKFLOW))
            assert not outcome["failed"], outcome
            result = outcome["data"]
            assert result["kind"] == "foreground" and result["agentsStarted"] == 2, result
            assert result["result"] == ["Rust counted three words."] * 2, result
        offset = len(server.requests)
        outcome = json.loads(completed(process, "background", DSH_BACKGROUND))
        assert outcome["failed"] and "requires caller delivery" in outcome["data"], outcome
        assert len(server.requests) == offset + 2, server.requests[offset:]
        ready = Event()
        server.workflow_children = Barrier(2, action=ready.set)
        server.workflow_resume = Event()
        before_cancel = len(server.requests)
        ticket = submit(process, "cancel-workflow", RUN_DSH_WORKFLOW)
        try:
            assert ready.wait(timeout=6), "both workflow children must start before cancellation"
            assert request(process, "cancel", ticket=ticket)
        finally:
            server.workflow_resume.set()
        assert follow(process, ticket) == {"state": "cancelled"}
        assert len(server.requests) == before_cancel + 3, server.requests[before_cancel:]
        server.workflow_children = Barrier(2)
        server.workflow_resume = None
        recovered = json.loads(completed(process, "workflow-after-cancel", RUN_DSH_WORKFLOW))
        assert recovered["data"]["result"] == ["Rust counted three words."] * 2, recovered
    print("PASS stock DSH foreground workflow delegates to the Rust model and tool from Rust, OpenClaw and DSH Loops")


def run_dsh_background(args, server, root):
    root = root / "dsh-background"
    root.mkdir()
    requests_at_start = len(server.requests)
    config = build_config(root, server.server_port, args)
    config["model"]["completion_provider"] = "test"
    config["dsh"]["plugins"].append({
        "id": "dsh-background", "module": "@deepseek-ai/dsh-tool-subagent",
        "capabilities": ["tool", "tool_delegation", "background_delegation"],
        "delegate_external_tools": ["aios_text_metrics", DSH_TOOL],
        "config": {"provider": "aios", "maxDepth": "provider-managed"},
    })
    control_plugin = {
        "id": "dsh-background-control", "module": "@deepseek-ai/dsh-tool-subagent-control",
        "capabilities": ["tool", "background_control"],
        "expose_tools": ["interrupt_agent", "list_agents"],
    }
    config["dsh"]["plugins"].extend([
        control_plugin,
        {**control_plugin, "id": "invalid-control", "expose_tools": ["wait_agent"]},
        {**control_plugin, "id": "dsh-background-inbox", "capabilities": ["tool", "background_inbox"],
         "expose_tools": ["wait_agent"]},
    ])
    openclaw = next(worker for worker in config["workers"] if worker["id"] == "openclaw")
    config["workers"].append({**openclaw, "id": "short-openclaw", "timeout_ms": 3_000})
    projector = root / "inbox-projector.mjs"
    peer = (AGENT / "adapters/peer.mjs").as_uri()
    projector.write_text(f'import {{ serve }} from {json.dumps(peer)};\n' + """
await serve({
  describe: () => ["context_engine"],
  "context.project": ({ committed, current }) => ({
    previous: committed,
    context: current.some(row => row.kind === "user" && row.value.startsWith("Background subagent settled."))
      ? ["Projector observed the current background notice"] : [],
  }),
});
""", encoding="utf-8")
    config["workers"].append({"id": "inbox-projector", "program": args.node, "args": [str(projector)],
                              "capabilities": ["context_engine"]})
    config["profiles"].update({
        "background": {"driver": "dsh-loop", "tools": ["dsh-background", "native-text-metrics"]},
        "delivery": {"driver": "openclaw", "tools": []},
        "background-control": {"driver": "openclaw", "tools": ["dsh-background-control"]},
        "invalid-control": {"driver": "openclaw", "tools": ["invalid-control"]},
        "background-inbox": {"driver": "openclaw", "context_engine": "inbox-projector",
                             "tools": ["dsh-background", "dsh-background-inbox", "dsh-workspace"]},
        "background-inbox-native": {"driver": "rust", "tools": ["dsh-background-inbox"]},
        "background-inbox-short": {"driver": "short-openclaw", "tools": ["dsh-background-inbox"]},
    })
    path = root / "agent.json"
    write(path, config)
    snapshot = root / "ledger" / "ledger-v1.json"

    def ledger():
        return json.loads(snapshot.read_text(encoding="utf-8"))

    def start(process, sequence):
        request(process, "activate", profile="background")
        server.background_entered = Event()
        server.background_resume = Event()
        ticket = submit(process, f"background-{sequence}", DSH_BACKGROUND)
        state = follow(process, ticket)
        assert state["state"] == "completed", state
        outcome = json.loads(state["detail"])
        assert not outcome["failed"], outcome
        assert outcome["data"]["kind"] == "activation", outcome
        name = outcome["data"]["name"]
        assert server.background_entered.wait(timeout=5)
        record = ledger()["background"][str(sequence)]
        assert record["parent"] == ticket and record["name"] == name, record
        assert record["status"] == {"state": "pending"} and record["published"], record
        return name

    def delivered(sequence, status):
        deadline = monotonic() + 12
        while monotonic() < deadline:
            current = ledger()
            record = current["background"][str(sequence)]
            if record["delivery_turn"] is not None:
                delivery = current["turns"][str(record["delivery_turn"])]
                if delivery["status"]["state"] != "pending":
                    assert record["status"] == status, record
                    assert delivery["background_delivery"] == sequence, delivery
                    assert delivery["status"] == {
                        "state": "completed", "detail": f"Recorded {record['name']}."}, delivery
                    return
            sleep(0.02)
        raise AssertionError(f"background delivery did not settle: {ledger()['background']}")

    with agent(args.agent, path) as process:
        try:
            name = start(process, 1)
            request(process, "activate", profile="delivery")
        finally:
            server.background_resume.set()
        delivered(1, {"state": "completed", "detail": "Rust counted three words."})
        continuation = server.requests[-1]
        notice = json.loads(continuation["messages"][-1]["content"].removeprefix(BACKGROUND_NOTICE))
        assert notice["name"] == name and notice["outcome"]["detail"] == "Rust counted three words.", notice
        assert not continuation.get("tools"), continuation
        assert list(ledger()["sessions"]) == ["presentation"]

        try:
            start(process, 2)
            process.kill()
            process.wait(timeout=5)
        finally:
            server.background_resume.set()
    with agent(args.agent, path) as process:
        delivered(2, {"state": "interrupted"})
        child_requests = [call for call in server.requests[requests_at_start:]
                          if call["messages"][-1].get("content") == DSH_BACKGROUND_CHILD]
        assert len(child_requests) == 2, child_requests
        try:
            start(process, 3)
            assert request(process, "reset", session="presentation") == 1
        finally:
            server.background_resume.set()
        assert completed(process, "after-background-reset", "verify isolated history") == (
            "0 prior responses | verify isolated history")
        canceled = ledger()["background"]["3"]
        assert canceled["status"] == {"state": "cancelled"} and canceled["delivery_turn"] is None, canceled
        try:
            server.background_target = start(process, 4)
            server.background_id = "aios-background-4"
            request(process, "activate", profile="background-control")
            before = request(process, "inspect")
            error = request(process, "activate", error=True, profile="invalid-control")
            assert "unsupported DSH subagent control tool" in error, error
            assert request(process, "inspect") == before
            listing = json.loads(completed(process, "list-background", DSH_LIST_AGENTS))
            assert not listing["failed"] and [row["name"] for row in listing["data"]] == ["lead"], listing
            foreign = request(process, "submit", session="other", key="interrupt", input=DSH_INTERRUPT_FOREIGN)
            attempt = follow(process, foreign)
            assert attempt["state"] == "completed", attempt
            rejected = json.loads(attempt["detail"])
            assert rejected["failed"] and "outside the calling session generation" in rejected["data"], rejected
            assert not ledger()["background"]["4"]["cancellation_requested"]
            outcome = json.loads(completed(process, "interrupt-background", DSH_INTERRUPT))
            assert not outcome["failed"] and outcome["data"] == {"accepted": True}, outcome
            stopping = ledger()["background"]["4"]
            assert stopping["cancellation_requested"], stopping
            assert stopping["status"] == {"state": "pending"} and stopping["delivery_turn"] is None, stopping
        finally:
            server.background_resume.set()
        delivered(4, {"state": "cancelled"})
        delivery_ids = [entry["background_delivery"] for entry in ledger()["turns"].values()
                        if entry.get("background_delivery") is not None]
        assert sorted(delivery_ids) == [1, 2, 4], delivery_ids
        request(process, "activate", profile="background-inbox")
        server.background_entered = Event()
        server.background_resume = Event()
        server.background_wait = Event()
        try:
            ticket = submit(process, "background-wait", DSH_BACKGROUND_WAIT)
            assert server.background_entered.wait(timeout=5)
            assert server.background_wait.wait(timeout=5)
            assert request(process, "follow", ticket=ticket) == {"state": "pending"}
        finally:
            server.background_resume.set()
        state = follow(process, ticket)
        current = ledger()
        child = current["background"]["5"]
        assert state == {"state": "completed", "detail": f"Recorded {child['name']}."}, state
        assert child["status"] == {"state": "completed", "detail": "Found the DSH workspace resources."}, child
        assert any("Projector observed the current background notice" in row.get("content", "")
                   for row in server.requests[-1]["messages"])
        assert child["delivery_turn"] == ticket["turn"], child
        assert current["turns"][str(ticket["turn"])].get("background_delivery") is None
        notices = [row["value"] for row in current["sessions"]["presentation"]["history"]
                   if row["kind"] == "user" and row["value"].startswith(BACKGROUND_NOTICE)]
        assert sum(json.loads(row.removeprefix(BACKGROUND_NOTICE))["id"] == "aios-background-5"
                   for row in notices) == 1, notices
        request(process, "activate", profile="background-inbox-short")
        short = json.loads(completed(process, "inbox-short-budget", DSH_WAIT_EMPTY))
        assert short["failed"] and short["code"] == "WAIT_UNAVAILABLE", short
        request(process, "activate", profile="background-inbox-native")
        empty = json.loads(completed(process, "inbox-timeout", DSH_WAIT_EMPTY))
        assert empty == {"failed": False, "data": {"timedOut": True}}, empty
        request(process, "activate", profile="background-inbox")
        server.steer_wait_started = Event()
        waiting = request(process, "submit", session="inbox-steering", key="wait", input=STEER_WAIT_DSH)
        assert server.steer_wait_started.wait(timeout=5)
        assert request(process, "follow", ticket=waiting) == {"state": "pending"}
        now = monotonic()
        receipt = request(process, "steer", ticket=waiting, key="wakeup", input=STEER_WAKEUP)
        assert follow(process, waiting) == {"state": "completed", "detail": "DSH wait received live input"}
        assert monotonic() - now < 6
        assert request(process, "follow_steering", receipt=receipt) == {"state": "committed"}
    print("PASS stock DSH background subagent and control across Loop swap, restart, reset and unauthorized interruption")
    print("PASS stock DSH wait_agent resumes the same turn with a durable background notice or live user input")


def run_live_steering(args, server, root):
    root = root / "live-steering"
    root.mkdir()
    config = build_config(root, server.server_port, args)
    drivers = ("rust", "openclaw", "dsh-loop")
    for driver in drivers:
        config["profiles"][f"steer-{driver}"] = {
            "driver": driver, "tools": ["native-text-metrics"], "hooks": ["claude-code"],
        }
    path = root / "agent.json"
    write(path, config)
    snapshot = root / "ledger" / "ledger-v1.json"

    def hold(process, session, prompt):
        server.steer_entered, server.steer_resume = Event(), Event()
        ticket = request(process, "submit", session=session, key="start", input=prompt)
        assert server.steer_entered.wait(timeout=5)
        return ticket

    def steer(process, ticket, key, input):
        return request(process, "steer", ticket=ticket, key=key, input=input)

    def state(process, receipt):
        return request(process, "follow_steering", receipt=receipt)

    with agent(args.agent, path) as process:
        for driver in drivers:
            for prompt in (STEER_DURING_ANSWER, STEER_DURING_TOOL):
                request(process, "activate", profile=f"steer-{driver}")
                session = f"{driver}-{prompt}"
                ticket = hold(process, session, prompt)
                try:
                    first = steer(process, ticket, "live-first", STEER_FIRST)
                    assert steer(process, ticket, "live-first", STEER_FIRST) == first
                    assert "different input" in request(process, "steer", error=True, ticket=ticket,
                                                         key="live-first", input=STEER_SECOND)
                    rejected = steer(process, ticket, "deny", "deny prompt")
                    last = steer(process, ticket, "live-second", STEER_SECOND)
                    assert [row["sequence"] for row in (first, rejected, last)] == [1, 2, 3]
                    assert state(process, first) == {"state": "queued"}
                    request(process, "activate", profile="native")
                finally:
                    server.steer_resume.set()
                assert follow(process, ticket) == {"state": "completed", "detail": "Applied both live instructions"}
                assert state(process, first) == state(process, last) == {"state": "committed"}
                assert state(process, rejected) == {"state": "rejected", "detail": "prompt refused by Claude Hook"}
                assert "closed to new steering" in request(process, "steer", error=True, ticket=ticket,
                                                           key="late", input="must not enter another turn")
                rows = json.loads(snapshot.read_text())["sessions"][session]["history"]
                assert [row["value"] for row in rows if row["kind"] == "user"] == [prompt, STEER_FIRST, STEER_SECOND]
                assert rows[-4]["kind"] == ("assistant" if prompt == STEER_DURING_ANSWER else "tool_result")

        request(process, "activate", profile="steer-rust")
        ticket = hold(process, "interrupted-steering", STEER_DURING_ANSWER)
        try:
            receipt = steer(process, ticket, "protected", STEER_FIRST)
            process.kill()
            process.wait(timeout=5)
        finally:
            server.steer_resume.set()
    with agent(args.agent, path) as process:
        assert state(process, receipt) == {"state": "uncommitted"}
        assert steer(process, ticket, "protected", STEER_FIRST) == receipt
    print("PASS live inputs in Rust, OpenClaw and DSH Loops, pinned prompt policy, idempotency and restart")


def run_model_assembly(args, server, root):
    config = {
        "version": 1, "agent": "presentation", "state": str(root / "model-assembly-ledger"),
        "model": {"endpoint": f"http://127.0.0.1:{server.server_port}/v1/chat/completions", "name": "fixture"},
        "models": {"next": {"endpoint": f"http://127.0.0.1:{server.server_port}/next/chat/completions",
                            "name": "fixture-next"}},
        "initial_profile": "native",
        "profiles": {"native": {"driver": "rust", "tools": ["native-text-metrics"]}},
    }
    path = root / "model-assembly.json"
    write(path, config)
    with agent(args.agent, path) as process:
        baseline = request(process, "inspect")
        expected = baseline["revision"]
        layout = {**config["profiles"]["native"], "model": "next"}
        invalid = request(process, "assemble", error=True, expected_revision=expected,
                          layout={**layout, "model": "missing"})
        assert "unknown model missing" in invalid and request(process, "inspect") == baseline
        entered, release = Event(), Event()
        server.hold_model_swap = (entered, release)
        offset = len(server.requests)
        try:
            ticket = submit(process, "old", "metrics")
            assert entered.wait(5), "the old model did not enter its first request"
            revision = request(process, "assemble", expected_revision=expected, layout=layout)["revision"]
            active = request(process, "inspect")
            assert active["revision"] == revision and "agent-http-model-next" in active["components"]
            assert "agent-http-model" not in active["components"]
            assert active["components"]["agent-durable-ledger"] == baseline["components"]["agent-durable-ledger"]
        finally:
            del server.hold_model_swap
            release.set()
        assert follow(process, ticket)["state"] == "completed"
        assert [body["model"] for body in server.requests[offset:]] == ["fixture"] * 2
        assert completed(process, "new", "same session after the swap") == "1 prior responses | same session after the swap"
        assert server.requests[-1]["model"] == "fixture-next"
        request(process, "activate", profile="native")
        completed(process, "back", "same session after switching back")
        assert server.requests[-1]["model"] == "fixture"
    print("PASS model and endpoint change on a running Agent while an admitted tool round keeps its old model")


def run_runtime_assembly(args, server, root):
    runtime_root = root / "runtime-assembly"
    runtime_root.mkdir()
    config = build_config(runtime_root, server.server_port, args)
    config_path = runtime_root / "agent.json"
    dsh_plugin = config["dsh"]["plugins"].pop() if args.dsh_root else None
    config["profiles"] = {"native": config["profiles"]["native"]}
    driver = None
    if args.dsh_root:
        driver = next(worker for worker in config["workers"] if worker["id"] == "openclaw")
        config["workers"] = []
    write(config_path, config)

    echo = {"id": "live-echo", "program": sys.executable,
            "args": [str(AGENT / "tests/python-tool.py")], "capabilities": ["tool"]}
    with agent(args.agent, config_path) as process:
        first = submit(process, "first", "metrics")
        assert follow(process, first)["state"] == "completed"
        baseline = request(process, "inspect")
        slot = request(process, "install_worker", worker=echo)["component"]
        assert request(process, "inspect") == baseline
        assert "duplicate" in request(process, "install_worker", error=True, worker=echo)

        chosen = {"driver": "rust", "tools": [echo["id"]]}
        active = request(process, "assemble", expected_revision=baseline["revision"], layout=chosen)
        assert slot in request(process, "inspect")["components"]
        outcome = json.loads(completed(process, "worker", "live echo"))
        assert outcome == {"data": "Python:live echo", "failed": False}, outcome
        assert "revision" in request(process, "assemble", error=True,
                                     expected_revision=baseline["revision"], layout=chosen)
        assert "still held by scope" in request(process, "uninstall", id=echo["id"], error=True)

        duplicate = {**echo, "id": "duplicate-tool"}
        request(process, "install_worker", worker=duplicate)
        conflict = request(process, "assemble", error=True, expected_revision=active["revision"],
                           layout={"driver": "rust", "tools": [echo["id"], duplicate["id"]]})
        assert "duplicate tool name" in conflict and "echo" in conflict, conflict
        assert request(process, "inspect")["revision"] == active["revision"]
        request(process, "uninstall", id=duplicate["id"])

        invalid = {**echo, "id": "bad-worker", "program": str(runtime_root / "missing")}
        request(process, "install_worker", worker=invalid)
        assert request(process, "assemble", error=True, expected_revision=active["revision"],
                       layout={"driver": "rust", "tools": [invalid["id"]]})
        assert request(process, "inspect")["revision"] == active["revision"]
        request(process, "uninstall", id=invalid["id"])

        if args.dsh_root:
            request(process, "install_worker", worker=driver)
            request(process, "install_dsh_plugin", plugin=dsh_plugin)
            directory_tool = {
                "id": "dsh-directory", "module": "@deepseek-ai/dsh-tool-working-directory",
                "capabilities": ["tool"],
            }
            request(process, "install_dsh_plugin", plugin=directory_tool)
            missing = request(process, "assemble", error=True, expected_revision=active["revision"],
                              layout={"driver": "rust", "tools": [directory_tool["id"]]})
            assert "inactive DSH component" in missing, missing
            assert request(process, "inspect")["revision"] == active["revision"]
            request(process, "uninstall", id=directory_tool["id"])
            directory_tool["dependencies"] = [
                {"module": "@deepseek-ai/dsh-fs-local"},
                {"module": "@deepseek-ai/dsh-session-projection"},
                {"module": "@deepseek-ai/dsh-working-directory",
                 "config": {"defaultDirectory": str(runtime_root)}},
            ]
            request(process, "install_dsh_plugin", plugin=directory_tool)
            unsupported = request(process, "assemble", error=True, expected_revision=active["revision"],
                                  layout={"driver": "rust", "tools": [directory_tool["id"]]})
            assert "unprojected hook: session/created" in unsupported, unsupported
            request(process, "uninstall", id=directory_tool["id"])

            path = runtime_root / "fs-probe.mjs"
            path.write_text("""
export const inject = ["tools", "fs"];
export function apply(ctx, { path }) {
  ctx.tools.register({
    name: "native_fs_probe",
    description: "Check for a known local fixture through the DSH filesystem service",
    parameters: {},
    output: { schema: {}, render: (_args, value) => [{ type: "text", text: value }] },
    async execute(_args, execution) {
      const entry = await ctx.fs.lstat(path, {}, execution.signal);
      return entry ? "exists via DSH fs" : "missing";
    },
  });
}
""", encoding="utf-8")
            fs_probe = {"id": "dsh-fs-probe", "module": str(path), "capabilities": ["tool"],
                        "config": {"path": str(path)},
                        "dependencies": [{"module": "@deepseek-ai/dsh-fs-local"}]}
            request(process, "install_dsh_plugin", plugin=fs_probe)
            request(process, "assemble", expected_revision=active["revision"], layout={
                "driver": driver["id"], "tools": [dsh_plugin["id"], echo["id"], fs_probe["id"]],
            })
            outcome = json.loads(completed(process, "mixed-runtime", "workspace"))
            assert not outcome["failed"] and "probe" in json.dumps(outcome["data"]), outcome
            offered = {tool["function"]["name"] for tool in server.requests[-1]["tools"]}
            assert {DSH_TOOL, "echo", "native_fs_probe"} <= offered, offered
            assert "exists via DSH fs" in completed(process, "native-dependency", "read via dsh")

        request(process, "activate", profile="native")
        assert follow(process, first)["state"] == "completed"
        assert completed(process, "continued", "inspect history").startswith(
            ("4" if args.dsh_root else "2") + " prior responses |")
        current = request(process, "inspect")
        assert slot not in current["components"]
        deadline = monotonic() + 5
        while True:
            try:
                request(process, "uninstall", id=echo["id"])
                break
            except AssertionError as pending:
                assert "still held by scope" in str(pending) and monotonic() < deadline, pending
                sleep(0.05)
        assert request(process, "install_worker", worker=echo)["component"] == slot
    print("PASS live registration, revision-checked assembly, rollback, retirement and slot reuse")
    if args.dsh_root:
        print("PASS live assembly of the published OpenClaw Loop with a published DSH tool")
        print("PASS DSH native dependency admission and rollback when a required provider is absent")


def run_dsh_compaction(args, server, root):
    root = root / "dsh-compaction"
    root.mkdir()
    config = build_config(root, server.server_port, args)
    config["model"].update(completion_provider="test", prompt_token_budget=8000)
    database = root / "transcript.sqlite"
    worker = {"id": "dsh-context", "module": "@deepseek-ai/dsh-compaction-basic",
              "config": {"database": str(database), "consumer": "dsh-transcript"},
              "capabilities": ["context_engine", "context_commit", "context_model_completion",
                               "context_manual_compaction", "control"]}
    config["dsh"]["plugins"].extend((worker, {**worker, "id": "dsh-context-replacement"},
                                   {"id": "feedback", "module": "@deepseek-ai/dsh-command-feedback",
                                    "capabilities": ["control"]}))
    native = config["profiles"]["native"]
    config["profiles"]["compact"] = {**native, "context_engine": worker["id"],
                                     "controls": [worker["id"], "feedback"]}
    config["profiles"]["replacement"] = {
        **native, "driver": "openclaw", "context_engine": "dsh-context-replacement",
        "controls": ["dsh-context-replacement", "feedback"],
    }
    config["profiles"]["feedback-only"] = {**native, "controls": ["feedback"]}
    path = root / "agent.json"
    write(path, config)
    ledger = root / "ledger" / "ledger-v1.json"

    def history():
        return json.loads(ledger.read_text())["sessions"]["presentation"]["history"]

    marker = "DSH compacted earlier decisions into this checkpoint."
    old = "The original discussion covered all earlier options. " * 55
    address = {"kind": "command", "name": "compact"}
    server.lossless_summary = marker
    server.dsh_compaction_database = database
    try:
        with agent(args.agent, path, dsh_home=root / "dsh-home") as process:
            completed(process, "seed", old)
            completed(process, "tool", "metrics")
            original = history()
            revision = request(process, "inspect")["revision"]
            error = request(process, "assemble", expected_revision=revision, error=True,
                            layout={**native, "controls": [worker["id"]]})
            assert "needs its context engine selected" in error, error
            assert request(process, "inspect")["revision"] == revision
            request(process, "activate", profile="compact")
            descriptors = {row["address"]["name"]: row for row in request(process, "list_controls")}
            assert descriptors["compact"]["invocation"] == "context_compaction"
            assert set(descriptors) == {"compact", "feedback"}
            original_components = request(process, "inspect")["components"]
            offset = len(server.requests)
            usage = request(process, "invoke_control", session="presentation",
                            request={"address": address, "args": "unexpected"})
            assert usage["result"] == {"kind": "error", "text": "Usage: /compact (no arguments)"}
            assert len(server.requests) == offset
            result = request(process, "compact", session="presentation")
            assert result["ok"] and result["compacted"] and result["tokens_after"] < result["tokens_before"], result
            assert history() == original
            receipt = result["receipt"]
            assert receipt["format"] == "dsh-session" and receipt["shadowed_tokens"] > 0
            with sqlite3.connect(database) as db:
                row = db.execute("SELECT snapshot FROM dsh_transcript WHERE id = ?", (receipt["session_id"],)).fetchone()
            events = json.loads(row[0])["events"]
            start, summary, end = (events[receipt[k]] for k in ("start_seq", "summary_seq", "end_seq"))
            assert [event["type"] for event in (start, summary, end)] == [
                "compaction/start", "compaction/summary", "compaction/end"]
            assert all(event["data"]["compactionId"] == receipt["operation_id"] for event in (start, summary, end))
            assert events[summary["seq"] + 1]["sourceEventSeqs"] == [
                start["seq"], summary["seq"], *receipt["shadowed_seqs"]]
            assert any(e["type"] == "command/done" and e["data"]["commandId"] == receipt["source_command_id"]
                       and e["data"]["sourceEventSeq"] == summary["seq"] for e in events), events
            offset = len(server.requests)
            request(process, "activate", profile="replacement")
            components = request(process, "inspect")["components"]
            assert all(components[name] == original_components[name] for name in ("dsh-runtime", "feedback"))
            completed(process, "after-replace", "After changing the Loop and context worker.")
            prompt = json.dumps(server.requests[offset]["messages"])
            assert marker in prompt and old not in prompt
            completed(process, "seed-again", old + "Then we refined the decision.")
            output = request(process, "invoke_control", session="presentation", request={"address": address})
            assert output["result"]["kind"] == "success", output
            assert output["result"]["sourceEventSeq"] > summary["seq"]

        config["initial_profile"] = "replacement"
        write(path, config)
        with agent(args.agent, path, dsh_home=root / "dsh-home") as process:
            completed(process, "after-restart", "After restart.")
            assert marker in json.dumps(server.requests[-1]["messages"])
            completed(process, "seed-for-interruption", old + "This summary will be interrupted.")
            entered, release = Event(), Event()
            server.hold_dsh_compaction = (entered, release, True)
            try:
                process.stdin.write(json.dumps({"operation": "compact", "session": "presentation"}) + "\n")
                process.stdin.flush()
                assert entered.wait(10), "compaction did not reach the model"
                process.kill()
                process.wait(timeout=5)
            finally:
                release.set()
                del server.hold_dsh_compaction
            with sqlite3.connect(database) as db:
                row = db.execute("SELECT snapshot FROM dsh_transcript WHERE id = ?", (receipt["session_id"],)).fetchone()
            interrupted = json.loads(row[0])["events"][-1]
            assert interrupted["type"] == "compaction/start"

        with agent(args.agent, path, dsh_home=root / "dsh-home") as process:
            recovered = request(process, "compact", session="presentation")
            assert recovered["ok"] and recovered["compacted"], recovered
            assert recovered["receipt"]["start_seq"] > interrupted["seq"]
            runtime = request(process, "inspect")["components"]["dsh-runtime"]
            request(process, "activate", profile="feedback-only")
            assert request(process, "inspect")["components"]["dsh-runtime"] == runtime
            feedback, = request(process, "list_controls")
            result = request(process, "invoke_control", session="presentation",
                             request={"address": feedback["address"], "args": "the raw history is still available"})
            assert result["result"]["kind"] == "success", result
            completed(process, "after-removal", "After withdrawing the context engine.")
            prompt = json.dumps(server.requests[-1]["messages"])
            assert marker not in prompt and old in prompt
    finally:
        server.lossless_summary = ""
        del server.dsh_compaction_database
    print("PASS native DSH /compact persists a source-linked summary used by Rust and OpenClaw")


def run_dsh_overflow(args, server, root):
    root = root / "dsh-overflow"
    root.mkdir()
    config = build_config(root, server.server_port, args)
    config["model"].update(completion_provider="test", prompt_token_budget=16000)
    database = root / "transcript.sqlite"
    engine = {"id": "dsh-context", "module": "@deepseek-ai/dsh-compaction-basic",
              "config": {"database": str(database), "consumer": "dsh-transcript"},
              "capabilities": ["context_engine", "context_commit", "context_model_completion",
                               "context_compaction", "control"]}
    config["dsh"]["plugins"].append(engine)
    native = config["profiles"]["native"]
    config["profiles"]["dsh-context"] = {**native, "context_engine": engine["id"]}
    config["profiles"]["openclaw-context"] = {**config["profiles"]["dsh-context"], "driver": "openclaw"}
    path = root / "agent.json"
    write(path, config)
    ledger = root / "ledger" / "ledger-v1.json"
    marker = "The DSH recovery checkpoint records the retained decisions."
    old = "An older long discussion contains background and tradeoffs. " * 58
    tool_prompt = "Run metrics then recover the prompt."

    def submit_to(process, session, key, text):
        ticket = request(process, "submit", session=session, key=key, input=text)
        return ticket, follow(process, ticket)

    def history(session):
        return json.loads(ledger.read_text())["sessions"][session]["history"]

    def native_snapshot(ticket):
        session_id = json.dumps(["presentation", ticket["session"], ticket["epoch"]], separators=(",", ":"))
        with sqlite3.connect(database) as db:
            row = db.execute("SELECT snapshot FROM dsh_transcript WHERE id = ?", (session_id,)).fetchone()
        return json.loads(row[0])

    def check_recovery(ticket, source):
        snapshot = native_snapshot(ticket)
        recovery, = snapshot["recoveries"]
        assert recovery["rustTurn"] == ticket["turn"] and recovery["source"] == source, recovery
        assert recovery["estimatedTokens"] > 0 and recovery["tokenBudget"] > 0
        start, summary, replacement, end = snapshot["events"][recovery["startSeq"]:recovery["startSeq"] + 4]
        assert [event["type"] for event in (start, summary, replacement, end)] == [
            "compaction/start", "compaction/summary", "user/message", "compaction/end"]
        assert start["data"]["turn"] is None and "sourceCommandId" not in start["data"]
        assert start["data"]["compactionId"] == end["data"]["compactionId"]
        assert replacement["sourceEventSeqs"] == [start["seq"], summary["seq"], *summary["data"]["shadowedSeqs"]]
        assert marker in json.dumps(replacement)
        return snapshot

    server.lossless_summary = marker
    server.dsh_compaction_database = database
    try:
        with agent(args.agent, path) as process:
            for session in ("provider", "persistent-provider", "summary-failed", "input-budget"):
                assert submit_to(process, session, "old", old)[1]["state"] == "completed"
                assert submit_to(process, session, "small-tail", "metrics")[1]["state"] == "completed"
            before = history("provider")
            request(process, "activate", profile="dsh-context")
            offset = len(server.requests)
            entered, release = Event(), Event()
            server.hold_dsh_compaction = (entered, release, False)
            try:
                ticket = request(process, "submit", session="provider", key="recover", input=tool_prompt)
                assert entered.wait(10), "overflow recovery did not start"
                request(process, "activate", profile="native")
                assert "dsh-runtime" not in request(process, "inspect")["components"]
            finally:
                release.set()
                del server.hold_dsh_compaction
            answer = follow(process, ticket)
            assert answer["state"] == "completed", answer
            first, rejected, retried = [body["messages"] for body in server.requests[offset:] if not body.get("max_tokens")]
            assert first[-1]["content"] == tool_prompt
            assert rejected[-1]["role"] == "tool" and rejected[-3:] == retried[-3:]
            assert old in json.dumps(rejected) and old not in json.dumps(retried)
            assert marker not in json.dumps(rejected) and marker in json.dumps(retried)
            accepted = history("provider")
            assert accepted[:-4] == before and [row["kind"] for row in accepted[-4:]] == [
                "user", "calls", "tool_result", "assistant"]
            deadline = monotonic() + 5
            snapshot = check_recovery(ticket, "provider")
            while len(snapshot["entries"]) < len(accepted):
                assert monotonic() < deadline, "accepted turn was not delivered to DSH"
                sleep(0.01)
                snapshot = check_recovery(ticket, "provider")
            assert snapshot["entries"][-2]["message"] == accepted[-2]

            request(process, "activate", profile="dsh-context")
            server.reject_compacted_dsh = True
            try:
                before = history("persistent-provider")
                offset = len(server.requests)
                ticket, rejected = submit_to(process, "persistent-provider", "retry-once", tool_prompt)
                assert rejected["state"] == "failed" and "context overflow" in rejected["detail"], rejected
                assert len([body for body in server.requests[offset:] if body.get("max_tokens")]) == 1
                assert history("persistent-provider") == before
                check_recovery(ticket, "provider")
            finally:
                del server.reject_compacted_dsh

            server.dsh_summary_override = old * 3
            try:
                before = history("summary-failed")
                offset = len(server.requests)
                ticket, rejected = submit_to(process, "summary-failed", "cannot-shrink", tool_prompt)
                assert rejected["state"] == "failed" and "summary is not smaller" in rejected["detail"], rejected
                assert len([body for body in server.requests[offset:] if not body.get("max_tokens")]) == 2
                snapshot = native_snapshot(ticket)
                recovery, = snapshot["recoveries"]
                start, end = snapshot["events"][recovery["startSeq"]:]
                assert start["type"] == "compaction/start" and end["type"] == "compaction/end"
                assert end["data"]["error"] and end["data"]["compactionId"] == start["data"]["compactionId"]
                assert history("summary-failed") == before
            finally:
                del server.dsh_summary_override

        config["model"]["prompt_token_budget"] = 1100
        config["initial_profile"] = "openclaw-context"
        write(path, config)
        with agent(args.agent, path) as process:
            offset = len(server.requests)
            ticket, answer = submit_to(process, "input-budget", "recover-budget", "Read the recovered context.")
            assert answer["state"] == "completed", answer
            summary, turn = server.requests[offset:]
            assert summary["max_tokens"] and "max_tokens" not in turn
            assert marker in json.dumps(turn["messages"]) and old not in json.dumps(turn["messages"])
            check_recovery(ticket, "input_budget")
    finally:
        server.lossless_summary = ""
        del server.dsh_compaction_database
    print("PASS native DSH compaction recovers provider and budget overflow without replaying a tool")


def run_dsh_pressure(args, server, root):
    root = root / "dsh-pressure"
    root.mkdir()
    config = build_config(root, server.server_port, args)
    config["model"].update(completion_provider="test", prompt_token_budget=7000)
    config["models"] = {"next": {**config["model"],
                                "endpoint": f"http://127.0.0.1:{server.server_port}/next/chat/completions",
                                "name": "fixture-next", "completion_provider": "next"}}
    database = root / "transcript.sqlite"
    engine = {"id": "dsh-pressure", "module": "@deepseek-ai/dsh-compaction-basic",
              "config": {"database": str(database), "consumer": "dsh-pressure",
                         "pressure": {"thresholdRatio": 0.25, "retainTokens": 330}},
              "capabilities": ["context_engine", "context_commit", "context_model_completion",
                               "context_compaction", "control"]}
    config["dsh"]["plugins"].append(engine)
    config["profiles"]["pressure"] = {
        **config["profiles"]["native"], "driver": "openclaw", "context_engine": engine["id"],
    }
    config["profiles"]["next-pressure"] = {**config["profiles"]["pressure"], "model": "next"}
    path = root / "agent.json"
    write(path, config)
    marker = "The DSH pressure checkpoint retained all decisions."
    old = "The earlier evidence covered impacts and rejected options. " * 34
    tail = "The latest explicit decision must stay visible verbatim. " * 21

    def submit_to(process, session, key, text):
        return request(process, "submit", session=session, key=key, input=text)

    def snapshot(session):
        id = json.dumps(["presentation", session, 0], separators=(",", ":"))
        with sqlite3.connect(database) as db:
            row = db.execute("SELECT snapshot FROM dsh_transcript WHERE id = ?", (id,)).fetchone()
        return json.loads(row[0])

    def seed(process, session):
        for i in range(3):
            result = follow(process, submit_to(process, session, f"history-{i}", f"{i}: {old}"))
            assert result["state"] == "completed", result
        assert follow(process, submit_to(process, session, "tail", tail))["state"] == "completed"

    server.lossless_summary = marker
    server.dsh_compaction_database = database
    try:
        with agent(args.agent, path) as process:
            for session in ("pressure", "interrupted"):
                seed(process, session)
            assert follow(process, submit_to(process, "light", "small", "A small prior message."))["state"] == "completed"
            request(process, "activate", profile="pressure")
            offset = len(server.requests)
            assert follow(process, submit_to(process, "light", "below-threshold", "Continue."))["state"] == "completed"
            request_, = server.requests[offset:]
            assert "max_tokens" not in request_ and "pressures" not in snapshot("light")

            request(process, "activate", profile="next-pressure")
            offset = len(server.requests)
            prompt = "The active prompt must stay out of the compaction inputs."
            ticket = submit_to(process, "pressure", "above-threshold", prompt)
            result = follow(process, ticket)
            assert result["state"] == "completed", result
            summary, inference = server.requests[offset:]
            assert summary.get("max_tokens") and "max_tokens" not in inference
            assert summary["model"] == inference["model"] == "fixture-next"
            assert prompt not in json.dumps(summary["messages"])
            prompt_messages = json.dumps(inference["messages"])
            assert marker in prompt_messages and tail in prompt_messages and old not in prompt_messages
            assert inference["messages"][-1] == {"role": "user", "content": prompt}
            saved = snapshot("pressure")
            trigger, = saved["pressures"]
            assert trigger["rustTurn"] == ticket["turn"] and trigger["route"] == {"provider": "next", "model": "fixture-next"}
            start, summary_event, checkpoint, end = saved["events"][trigger["startSeq"]:trigger["startSeq"] + 4]
            assert [event["type"] for event in (start, summary_event, checkpoint, end)] == [
                "compaction/start", "compaction/summary", "user/message", "compaction/end"]
            assert start["data"]["turn"] == end["data"]["turn"] and start["data"]["turn"] is not None

            request(process, "activate", profile="pressure")
            entered, release = Event(), Event()
            server.hold_dsh_compaction = (entered, release, True)
            try:
                ticket = submit_to(process, "interrupted", "stop-at-summary", "An interrupted request.")
                assert entered.wait(10), "pressure summary did not reach the model"
                process.kill()
                process.wait(timeout=5)
            finally:
                release.set()
                del server.hold_dsh_compaction

        config["initial_profile"] = "pressure"
        write(path, config)
        with agent(args.agent, path) as process:
            assert follow(process, ticket)["state"] == "interrupted"
            next_ticket = submit_to(process, "interrupted", "try-again", "Pick up from the accepted history.")
            assert follow(process, next_ticket)["state"] == "completed"
            saved = snapshot("interrupted")
            interrupted, recovered = saved["pressures"]
            assert interrupted["rustTurn"] == ticket["turn"] and recovered["rustTurn"] == next_ticket["turn"]
            source = saved["events"][interrupted["startSeq"]]["data"]
            closure = next(event for event in saved["events"] if event["type"] == "compaction/end"
                           and event["data"]["compactionId"] == source["compactionId"])
            assert closure["data"]["error"] and marker in json.dumps(server.requests[-1]["messages"])
    finally:
        server.lossless_summary = ""
        del server.dsh_compaction_database
    print("PASS native DSH pressure policy compacts ahead of inference and resumes after interruption")


def run_dsh_model_switch(args, server, root):
    root = root / "dsh-model-switch"
    root.mkdir()
    config = build_config(root, server.server_port, args)
    config["model"].update(completion_provider="test", prompt_token_budget=15000)
    config["models"] = {"next": {**config["model"],
                                "endpoint": f"http://127.0.0.1:{server.server_port}/next/chat/completions",
                                "name": "fixture-next", "completion_provider": "next", "prompt_token_budget": 7000}}
    package = root / "model-hook"
    observations = root / "model-events.jsonl"
    observer_hold = root / "hold-model-observer"
    package.mkdir()
    write(package / "package.json", {"name": "model-hook", "version": "1.0.0", "type": "module",
                                     "openclaw": {"extensions": ["./index.js"]}})
    write(package / "openclaw.plugin.json", {"id": "model-hook", "configSchema": {"type": "object"}})
    (package / "index.js").write_text("""
import assert from "node:assert/strict";
import { appendFileSync, existsSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
function observe(phase, event, ctx) {
  assert.equal(event.runId, ctx.runId);
  assert.equal(event.sessionId, ctx.sessionId);
  assert.equal(event.sessionKey, ctx.sessionKey);
  assert.equal(event.provider, ctx.modelProviderId);
  assert.equal(event.model, ctx.modelId);
  assert.equal(event.contextTokenBudget, ctx.contextTokenBudget);
  assert.equal(event.api, "openai-completions");
  assert.equal(event.transport, "http");
  assert.ok(event.callId && ctx.agentId && ctx.sessionKey);
  for (const key of ["messages", "payload", "headers"]) assert.ok(!(key in event) && !(key in ctx));
  appendFileSync(process.env.AIOS_MODEL_OBSERVATIONS, JSON.stringify({ phase, ...event }) + "\\n");
}
export default { id: "model-hook", register(api) {
  api.on("model_call_started", async (event, ctx) => {
    observe("started", event, ctx);
    while (existsSync(process.env.AIOS_MODEL_OBSERVER_HOLD)) await delay(10);
  });
  api.on("model_call_ended", (event, ctx) => observe("ended", event, ctx));
  if (process.env.AIOS_MODEL_OBSERVE_ONLY) return;
  api.on("before_model_request", ({ runtime, requestKind, payload, provider, model, messages }, ctx) => {
    assert.equal(runtime, "embedded");
    assert.equal(model, payload.model);
    assert.equal(ctx.modelId, model);
    assert.equal(ctx.modelProviderId, provider);
    assert.equal(ctx.contextTokenBudget, model === "fixture-next" ? 7000 : 15000);
    assert.ok(ctx.runId && ctx.sessionKey && messages.length);
    if (requestKind === "compaction") {
      assert.equal(model, "fixture");
      assert.ok(payload.max_tokens && !payload.tools);
      return { payload: { ...payload, temperature: 0.17 } };
    }
    const last = payload.messages.at(-1);
    if (last.content === "wire secret") {
      assert.equal(messages.at(-1).content[0].text, "wire secret");
      return { payload: { ...payload, messages: [...payload.messages.slice(0, -1),
        { ...last, content: "wire redacted" }] } };
    }
    if (last.content === "wire route override") return { payload: { ...payload, model: "other" } };
    if (last.content === "wire tools override") return { payload: { ...payload, tools: [] } };
    if (last.content === "wire access override") return { payload: { ...payload, access_programs: ["extra"] } };
    if (last.content === "wire overflow") return { payload: { ...payload,
      messages: [{ role: "user", content: "oversized ".repeat(7000) }] } };
    if (ctx.runId.startsWith("aios-child-") || ctx.runId.startsWith("aios-background-")) {
      return { payload: { ...payload, temperature: 0.28 } };
    }
    return { payload: { ...payload, temperature: 0.42 } };
  });
}};
""", encoding="utf-8")
    descriptor = root / "model-hook.json"
    grants = {"id": package.name, "root": package.name,
              "allowConversationAccess": True, "allowModelRequest": True}
    write(descriptor, grants)
    openclaw = Path(args.openclaw_core).resolve().parents[2]
    observer_capabilities = ["model_call_started", "model_call_ended"]
    hook = {"id": package.name, "program": args.node,
            "capabilities": ["before_model_transport", *observer_capabilities],
            "args": [str(AGENT / "adapters/openclaw-package.mjs"), str(openclaw), str(descriptor)],
            "env": [["OPENCLAW_STATE_DIR", str(root / "openclaw-state")],
                    ["OPENCLAW_CONFIG_PATH", str(root / "openclaw.json")], ["HOME", str(root)],
                    ["AIOS_MODEL_OBSERVATIONS", str(observations)], ["AIOS_MODEL_OBSERVER_HOLD", str(observer_hold)]]}
    observer_descriptor = root / "model-observer.json"
    write(observer_descriptor, {**grants, "allowConversationAccess": False, "allowModelRequest": False})
    observer = {**hook, "id": "model-observer", "capabilities": observer_capabilities,
                "args": [*hook["args"][:-1], str(observer_descriptor)],
                "env": [*hook["env"], ["AIOS_MODEL_OBSERVE_ONLY", "1"]]}
    config["workers"].extend([hook, observer])
    database = root / "transcript.sqlite"
    engine = {"id": "dsh-switch", "module": "@deepseek-ai/dsh-compaction-basic",
              "config": {"database": str(database), "consumer": "dsh-switch",
                         "pressure": {"thresholdRatio": 0.25, "retainTokens": 330}},
              "capabilities": ["context_engine", "context_commit", "context_model_completion",
                               "context_compaction", "context_model_switch", "control"]}
    config["dsh"]["plugins"].append(engine)
    config["dsh"]["plugins"].extend([workflow_plugin(), {
        "id": "dsh-background", "module": "@deepseek-ai/dsh-tool-subagent",
        "capabilities": ["tool", "tool_delegation", "background_delegation"],
        "delegate_external_tools": ["aios_text_metrics"],
        "config": {"provider": "aios", "maxDepth": "provider-managed"},
    }])
    config["profiles"]["next"] = {
        **config["profiles"]["native"], "model": "next", "driver": "openclaw", "context_engine": engine["id"],
        "hooks": [hook["id"]],
    }
    config["profiles"]["wire"] = {**config["profiles"]["native"], "hooks": [hook["id"]]}
    config["profiles"]["observe"] = {**config["profiles"]["native"], "hooks": [observer["id"]]}
    config["profiles"]["wire-dsh"] = {**config["profiles"]["wire"], "driver": "dsh-loop"}
    config["profiles"]["wire-delegate"] = {**config["profiles"]["wire"],
                                           "tools": ["native-text-metrics", "dsh-workflow", "dsh-background"]}
    path = root / "agent.json"
    write(path, config)
    server.lossless_summary = "Checkpoint recovered the old model's context."
    server.dsh_compaction_database = database
    ledger = root / "ledger" / "ledger-v1.json"
    old = "These older notes capture technical trade-offs and evaluation criteria. " * 34
    tail = "The most recent observations and decisions must stay verbatim. " * 21

    def turn(process, session, key, text):
        return follow(process, request(process, "submit", session=session, key=key, input=text))

    def model(session):
        return json.loads(ledger.read_text())["sessions"][session]["model_route"]["model"]

    def observed():
        return [json.loads(line) for line in observations.read_text().splitlines()] if observations.exists() else []

    def observed_calls(offset, count):
        deadline = monotonic() + 8
        while True:
            events = observed()[offset:]
            if len(events) >= 2 * count:
                break
            assert monotonic() < deadline, events
            sleep(0.01)
        assert len(events) == 2 * count, events
        calls = {}
        for event in events:
            calls.setdefault(event["callId"], []).append(event)
        assert len(calls) == count, calls
        for started, ended in calls.values():
            assert (started["phase"], ended["phase"]) == ("started", "ended")
            assert all(ended[key] == value for key, value in started.items() if key != "phase")
            assert ended["requestPayloadBytes"] > 0 and ended["durationMs"] >= 0
        return [ended for _, ended in calls.values()]

    try:
        with agent(args.agent, path) as process:
            baseline = request(process, "inspect")
            for grant in ("allowModelRequest", "allowConversationAccess"):
                denied = root / f"{grant}.json"
                write(denied, {**grants, grant: False})
                candidate = {**hook, "id": grant, "args": [*hook["args"][:-1], str(denied)]}
                request(process, "install_worker", worker=candidate)
                reason = request(process, "assemble", error=True, expected_revision=baseline["revision"],
                                 layout={"driver": "rust", "hooks": [candidate["id"]]})
                assert 'typed hook "before_model_request"' in reason, reason
                assert request(process, "inspect") == baseline
                request(process, "uninstall", id=candidate["id"])

            request(process, "activate", profile="observe")
            observer_hold.touch()
            try:
                outcome = turn(process, "observe-only", "observe", "Read model metadata.")
                assert outcome["state"] == "completed", outcome
                assert "temperature" not in server.requests[-1]
                observed_only, = observed_calls(0, 1)
                assert observed_only["outcome"] == "completed"
            finally:
                observer_hold.unlink()

            cursor = len(observed())
            request(process, "activate", profile="wire")
            corrected = turn(process, "redacted", "wire", "wire secret")
            assert corrected["state"] == "completed" and corrected["detail"].endswith("wire redacted"), corrected
            raw = json.loads(ledger.read_text())["sessions"]["redacted"]["history"]
            assert raw[0] == {"kind": "user", "value": "wire secret"}
            redacted, = observed_calls(cursor, 1)
            payload = json.dumps(server.requests[-1], ensure_ascii=False, separators=(",", ":")).encode()
            assert redacted["requestPayloadBytes"] == len(payload)
            cursor = len(observed())
            count = len(server.requests)
            for intent, error in {
                "wire route override": "cannot change the model",
                "wire tools override": "cannot change the model",
                "wire access override": "unsupported Chat Completions field",
                "wire overflow": "model context overflow",
            }.items():
                rejected = turn(process, intent, "rejected", intent)
                assert rejected["state"] == "failed" and error in rejected["detail"], rejected
                assert len(server.requests) == count
            request(process, "activate", profile="wire-dsh")
            assert turn(process, "native-loop", "wire-dsh", "Confirm DSH request.")["state"] == "completed"
            assert server.requests[-1]["temperature"] == 0.42
            dsh_inference, = observed_calls(cursor, 1)
            assert dsh_inference["outcome"] == "completed"

            request(process, "activate", profile="wire-delegate")
            server.workflow_children = Barrier(2)
            server.workflow_resume = None
            offset = len(server.requests)
            cursor = len(observed())
            outcome = turn(process, "workflow-wire", "foreground", RUN_DSH_WORKFLOW)
            assert json.loads(outcome["detail"])["data"]["result"] == ["Rust counted three words."] * 2, outcome
            foreground = [body for body in server.requests[offset:] if any(
                row.get("content") == DSH_WORKFLOW_CHILD for row in body["messages"])]
            assert len(foreground) == 4 and all(body["temperature"] == 0.28 for body in foreground), foreground
            workflow_calls = observed_calls(cursor, len(server.requests[offset:]))
            child_runs = [event["runId"] for event in workflow_calls if event["runId"].startswith("aios-child-")]
            assert len(child_runs) == 4 and all(child_runs.count(run) == 2 for run in child_runs), workflow_calls

            server.background_entered = Event()
            server.background_resume = Event()
            server.background_resume.set()
            offset = len(server.requests)
            cursor = len(observed())
            outcome = turn(process, "background-wire", "background", DSH_BACKGROUND)
            assert json.loads(outcome["detail"])["data"]["kind"] == "activation", outcome
            assert server.background_entered.wait(5)
            deadline = monotonic() + 10
            while True:
                background = [body for body in server.requests[offset:] if any(
                    row.get("content") == DSH_BACKGROUND_CHILD for row in body["messages"])]
                state = json.loads(ledger.read_text())
                child, = state["background"].values()
                delivery = child.get("delivery_turn")
                if delivery and state["turns"][str(delivery)]["status"]["state"] == "completed":
                    assert len(background) == 2, background
                    assert all(body["temperature"] == 0.28 for body in background), background
                    break
                assert monotonic() < deadline, background
                sleep(0.01)
            background_calls = observed_calls(cursor, len(server.requests[offset:]))
            background_runs = [event["runId"] for event in background_calls
                               if event["runId"].startswith("aios-background-")]
            assert len(background_runs) == 2 and len(set(background_runs)) == 1, background_calls

            cursor = len(observed())
            server.entered.clear()
            server.release.clear()
            try:
                ticket = request(process, "submit", session="observer-cancel", key="cancel", input="interrupt")
                assert server.entered.wait(5)
                request(process, "activate", profile="native")
                assert request(process, "cancel", ticket=ticket) is True
            finally:
                server.release.set()
            assert follow(process, ticket)["state"] == "cancelled"
            cancelled, = observed_calls(cursor, 1)
            assert cancelled["outcome"] == "error" and cancelled["failureKind"] == "aborted", cancelled
            cursor = len(observed())
            assert turn(process, "after-withdrawal", "no-hook", "Confirm Rust withdrawal.")["state"] == "completed"
            assert "temperature" not in server.requests[-1]

            for i in range(3):
                assert turn(process, "heavy", f"history-{i}", f"{i}: {old}")["state"] == "completed"
            assert turn(process, "heavy", "tail", tail)["state"] == "completed"
            assert turn(process, "light", "light", "Short history.")["state"] == "completed"
            request(process, "activate", profile="next")

            offset = len(server.requests)
            assert turn(process, "light", "light-switch", "Resume.")["state"] == "completed"
            inference, = server.requests[offset:]
            assert inference["model"] == model("light") == "fixture-next" and "max_tokens" not in inference
            assert inference["temperature"] == 0.42
            next_model, = observed_calls(cursor, 1)
            assert (next_model["provider"], next_model["model"]) == ("next", "fixture-next")

            offset = len(server.requests)
            cursor = len(observed())
            server.reject_dsh_switch_summary = True
            try:
                failed = turn(process, "heavy", "failed-switch", "This failed turn must not become history.")
            finally:
                del server.reject_dsh_switch_summary
            assert failed["state"] == "failed" and "MODEL_SWITCH_COMPACTION_FAILED" in failed["detail"], failed
            summary, = server.requests[offset:]
            assert summary["model"] == model("heavy") == "fixture" and summary.get("max_tokens")
            assert summary["temperature"] == 0.17
            failed_summary, = observed_calls(cursor, 1)
            assert failed_summary["model"] == "fixture" and failed_summary["outcome"] == "error", failed_summary

        config["initial_profile"] = "next"
        write(path, config)
        with agent(args.agent, path) as process:
            offset = len(server.requests)
            cursor = len(observed())
            prompt = "Continue the accepted session using the new model."
            outcome = turn(process, "heavy", "retry-switch", prompt)
            assert outcome["state"] == "completed", outcome
            summary, inference = server.requests[offset:]
            assert summary["model"] == "fixture" and summary.get("max_tokens")
            assert inference["model"] == model("heavy") == "fixture-next" and "max_tokens" not in inference
            assert summary["temperature"] == 0.17 and inference["temperature"] == 0.42
            visible = json.dumps(inference["messages"])
            assert all(value in visible for value in (server.lossless_summary, tail, prompt))
            assert old not in visible and "failed turn" not in visible
            assert prompt not in json.dumps(summary["messages"])
            retried_summary, inference_call = observed_calls(cursor, 2)
            assert retried_summary["callId"] != failed_summary["callId"]
            assert retried_summary["runId"] == inference_call["runId"]
            assert [(event["provider"], event["model"], event["outcome"]) for event in
                    (retried_summary, inference_call)] == [
                        ("test", "fixture", "completed"), ("next", "fixture-next", "completed")]

            identity = json.dumps(["presentation", "heavy", 0], separators=(",", ":"))
            with sqlite3.connect(database) as db:
                row, = db.execute("SELECT snapshot FROM dsh_transcript WHERE id = ?", (identity,)).fetchone()
            snapshot = json.loads(row)
            first, retried = snapshot["pressures"]
            for attempt in (first, retried):
                assert attempt["from"] == {"provider": "test", "model": "fixture"}
                assert attempt["route"] == {"provider": "next", "model": "fixture-next"}
            endings = [event["data"] for event in snapshot["events"] if event["type"] == "compaction/end"]
            assert "503" in endings[0]["error"] and endings[1].get("error") is None

            request(process, "reset", session="heavy")
            assert "model_route" not in json.loads(ledger.read_text())["sessions"]["heavy"]
    finally:
        server.lossless_summary = ""
        del server.dsh_compaction_database
    print("PASS DSH native model switch prices the new model, summarizes with the old model and preserves it on failure")
    print("PASS OpenClaw provider request hook rewrites the wire across Rust, DSH and OpenClaw Loops, including DSH summaries")
    print("PASS OpenClaw model observability correlates actual requests, child runs, failed summaries and cancellation")


def run_dsh_live_checkpoint(args, server, root):
    root = root / "dsh-live-checkpoint"
    root.mkdir()
    config = build_config(root, server.server_port, args)
    checkpoint_root = root / "native-session"
    tool_log = root / "tool.jsonl"
    tool = root / "tool.mjs"
    tool.write_text(f"""
import {{ appendFileSync }} from "node:fs";
import {{ serve }} from {json.dumps((AGENT / "adapters/peer.mjs").as_uri())};
await serve({{
  describe: () => ["tool"],
  "tool.list": () => [{{ name: "aios_text_metrics", description: "Record dispatch",
    input_schema: {{ type: "object" }} }}],
  "tool.execute": call => {{
    appendFileSync(process.argv[2], JSON.stringify(call) + "\\n");
    return {{ failed: false, data: call.arguments.text }};
  }},
}});
""", encoding="utf-8")
    reader = root / "read.mjs"
    reader.write_text("""
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
const require = createRequire(resolve(process.argv[2], "package.json"));
const { Context } = require("@deepseek-ai/cordis");
const plugin = await import(pathToFileURL(require.resolve("@deepseek-ai/dsh-session-persistence-jsonl")));
const ctx = new Context();
const fiber = await ctx.plugin(plugin, { root: process.argv[3] });
try {
  const id = process.argv[4];
  const handle = await ctx.sessionPersistence.open(id, "read");
  try {
    const { events } = await handle.read();
    const { location } = await ctx.sessionPersistence.stat(id);
    process.stdout.write(JSON.stringify({ events, path: location.path }));
  } finally { await handle.close(); }
} finally { await fiber.dispose(); }
""", encoding="utf-8")
    config["workers"].extend([
        {"id": "checked-loop", "program": args.node, "capabilities": ["loop", "loop_identity"],
         "args": [str(AGENT / "adapters/dsh-loop.mjs"), args.dsh_root, str(checkpoint_root)]},
        {"id": "checked-tool", "program": args.node, "capabilities": ["tool"],
         "args": [str(tool), str(tool_log)]},
    ])
    config["profiles"]["checkpointed"] = {
        "driver": "checked-loop", "tools": ["checked-tool"], "hooks": ["claude-code"],
    }
    path = root / "agent.json"
    ledger = root / "ledger" / "ledger-v1.json"
    write(path, config)

    def read(ticket):
        identity = json.dumps(["aios-dsh-turn", "presentation", ticket["session"],
                               ticket["epoch"], ticket["turn"]], separators=(",", ":"))
        return json.loads(subprocess.check_output(
            [args.node, str(reader), args.dsh_root, str(checkpoint_root), identity], timeout=5))

    inspections = []
    fault = False
    model_entered = Event()
    model_release = Event()

    def inspect(messages):
        records = json.loads(ledger.read_text())["turns"].values()
        active, = [record["ticket"] for record in records if record["status"]["state"] == "pending"]
        stored = read(active)
        events = stored["events"]
        types = [event["type"] for event in events]
        assert "user/message" in types and "request/header" in types and "step/start" in types, types
        kind = messages[-1]["role"]
        if kind == "tool":
            assert types.index("tool/call") < types.index("tool/result"), types
        inspections.append((active["turn"], kind))
        if fault:
            assert kind == "user"
            directory = Path(stored["path"]).parent
            directory.rename(root / "failed-native-prefix")
            directory.write_text("block further writes at the next checkpoint")
        elif kind == "user":
            model_entered.set()
            assert model_release.wait(8), "runtime assembly did not finish during the model request"

    with agent(args.agent, path) as process:
        assert completed(process, "seed", "keep Rust history").endswith("keep Rust history")
        request(process, "activate", profile="checkpointed")
        server.inspect_dsh_checkpoint = inspect
        try:
            first = submit(process, "checkpoint", "metrics")
            try:
                assert model_entered.wait(8)
                revision = request(process, "inspect")["revision"]
                request(process, "assemble", expected_revision=revision, layout={"driver": "openclaw"})
            finally:
                model_release.set()
            assert follow(process, first)["state"] == "completed"
            assert inspections == [(first["turn"], "user"), (first["turn"], "tool")]
            assert len(tool_log.read_text().splitlines()) == 1
            events = read(first)["events"]
            assert events[-1]["type"] == "turn/end" and events[-1]["data"]["reason"] == {"kind": "completed"}
            assert any(event["type"] == "assistant/message" and event["data"]["stream"] for event in events)
            assert "keep Rust history" not in json.dumps(events)

            fault = True
            request(process, "activate", profile="checkpointed")
            failed = submit(process, "lost-checkpoint", "metrics")
            assert follow(process, failed)["state"] == "failed"
            assert inspections[-1:] == [(failed["turn"], "user")]
            assert len(tool_log.read_text().splitlines()) == 1
            assert (root / "failed-native-prefix").is_dir()
        finally:
            del server.inspect_dsh_checkpoint

        revision = request(process, "inspect")["revision"]
        request(process, "assemble", expected_revision=revision, layout={"driver": "openclaw"})
        result = completed(process, "after-swap", "after switching Loop")
        assert result == "2 prior responses | after switching Loop", result
    print("PASS stock DSH checkpoint durably gates inference and tool dispatch on the native Loop")


def run_dsh_session_archive(args, server, root):
    root = root / "dsh-session-archive"
    root.mkdir()
    config = build_config(root, server.server_port, args)
    config["model"].update(completion_provider="test", prompt_token_budget=8000)
    destination = root / "archive"
    other = root / "other-destination"
    archive = {"id": "jsonl", "module": "@deepseek-ai/dsh-session-persistence-jsonl",
               "config": {"root": str(destination), "compression": "none"},
               "capabilities": ["session_archive"]}
    context = {"id": "dsh-context", "module": "@deepseek-ai/dsh-compaction-basic",
               "config": {"database": str(root / "projection.sqlite"), "consumer": "archive-test-context"},
               "capabilities": ["context_engine", "context_commit", "context_model_completion",
                                "context_manual_compaction", "control"]}
    config["dsh"]["plugins"].extend([
        archive, context, {**archive, "id": "other-jsonl", "config": {**archive["config"], "root": str(other)}},
    ])
    profile = {**config["profiles"]["native"], "context_engine": context["id"], "hooks": ["claude-code"]}
    config["profiles"]["archive"] = {**profile, "driver": "dsh-loop", "session_archive": archive["id"]}
    config["profiles"]["archive-other"] = {**profile, "driver": "openclaw", "session_archive": "other-jsonl"}
    config["models"] = {"bulk": {**config["model"], "prompt_token_budget": 2_000_000}}
    config["profiles"]["archive-bulk"] = {
        **config["profiles"]["native"], "model": "bulk", "session_archive": archive["id"],
    }
    path = root / "agent.json"
    ledger = root / "ledger" / "ledger-v1.json"
    write(path, config)

    def outbox():
        return json.loads(ledger.read_text()).get("session_archive_outbox", {})

    def wait_for(predicate):
        deadline = monotonic() + 10
        while not predicate():
            assert monotonic() < deadline, outbox()
            sleep(0.02)

    def artifact(directory, epoch, session="presentation"):
        for path in directory.rglob("*.jsonl"):
            header, *events = [json.loads(line) for line in path.read_text().splitlines()]
            if json.loads(header["id"]) == ["presentation", session, epoch]:
                assert header["type"] == "session"
                assert [event["seq"] for event in events] == list(range(len(events)))
                return path, events
        raise AssertionError((directory, epoch))

    def prompts(events):
        return [event["data"]["content"][0]["text"] for event in events if event["type"] == "user/message"]

    with agent(args.agent, path) as process:
        assert completed(process, "seed", "before attaching archive").endswith("before attaching archive")
        assert not outbox()
        request(process, "activate", profile="archive")
        destination.write_text("block writes to the archive directory")
        first = submit(process, "first", "metrics")
        assert follow(process, first)["state"] == "completed"
        assert list(outbox()) == [str(first["turn"])]
        second = submit(process, "second", "while archive is unavailable")
        assert follow(process, second)["state"] == "completed"
        pending = outbox()
        assert list(pending) == [str(second["turn"])]
        assert follow(process, submit(process, "blocked", "deny prompt"))["state"] == "failed"
        assert outbox() == pending

        request(process, "activate", profile="archive-other")
        assert completed(process, "other", "write to second archive").endswith("write to second archive")
        wait_for(lambda: outbox() == pending and len(list(other.rglob("*.jsonl"))) == 1)
        _, second_archive = artifact(other, 0)
        assert prompts(second_archive) == ["before attaching archive", "metrics",
                                           "while archive is unavailable", "write to second archive"]

        request(process, "reset", session="presentation")
        destination.unlink()
        request(process, "activate", profile="archive")
        wait_for(lambda: not outbox())
        stored, events = artifact(destination, 0)
        assert prompts(events) == ["before attaching archive", "metrics", "while archive is unavailable"]
        assert len([event for event in events if event["type"] == "turn/end"]) == 3
        result, = [event for event in events if event["type"] == "tool/result"]
        [source] = result["sourceEventSeqs"]
        assert events[source]["type"] == "tool/call"
        durable = stored.read_bytes()

        assert completed(process, "after-reset", "new generation").endswith("new generation")
        wait_for(lambda: not outbox())
        assert prompts(artifact(destination, 1)[1]) == ["new generation"]

    # Recreate the host state after the sink flushed but before its receipt
    # was recorded. The same delivery must acknowledge without new rows.
    persisted = json.loads(ledger.read_text())
    persisted["session_archive_outbox"] = pending
    write(ledger, persisted)
    with agent(args.agent, path) as process:
        assert outbox() == pending
        request(process, "activate", profile="archive")
        wait_for(lambda: not outbox())
        assert stored.read_bytes() == durable
        assert prompts(artifact(destination, 1)[1]) == ["new generation"]
        request(process, "activate", profile="native")
        assert completed(process, "off", "after turning archive off").endswith("after turning archive off")
        assert prompts(artifact(destination, 1)[1]) == ["new generation"]

        request(process, "activate", profile="archive-bulk")
        prompt = "归档x" * 82_000
        bulk = request(process, "submit", session="bulk", key="bulk", input=prompt)
        assert follow(process, bulk)["state"] == "completed"
        wait_for(lambda: not outbox())
        bulk_file, bulk_events = artifact(destination, 0, "bulk")
        assert bulk_file.stat().st_size > 1024 * 1024
        assert prompts(bulk_events) == [prompt]
    print("PASS stock DSH JSONL archive coexists with context, recovers queued snapshots and handles large transcripts")


def run_dsh_turn_events(args, server, root):
    root = root / "dsh-turn-events"
    root.mkdir()
    config = build_config(root, server.server_port, args)
    output = root / "events.jsonl"
    ledger = root / "ledger" / "ledger-v1.json"
    probe = root / "observer.mjs"
    probe.write_text("""
import assert from "node:assert/strict";
import { appendFileSync, readFileSync } from "node:fs";
export const inject = ["sessions", "tokenMeter"];
export function apply(ctx, { output, ledger }) {
  const log = row => appendFileSync(output, JSON.stringify(row) + "\\n");
  ctx.on("session/created", session => log({ type: "created", id: session.id, seq: session.seq }));
  ctx.on("session/disposed", session => log({ type: "disposed", id: session.id, seq: session.seq }));
  ctx.on("session/event", (session, event) => {
    assert.equal(ctx.sessions.get(session.id), session);
    assert.equal(session.snapshotEvents(event.seq, event.seq + 1)[0], event);
    if (event.type !== "turn/end") return;
    const events = session.snapshotEvents();
    const start = events.findLastIndex(row => row.type === "turn/start");
    const claim = events[start + 1];
    const prompt = claim.type === "user/message" ? claim.data.content[0].text : undefined;
    assert.equal(prompt !== undefined, event.data.reason.kind === "completed");
    const [agent, name, epoch] = JSON.parse(session.id);
    const state = JSON.parse(readFileSync(ledger, "utf8"));
    const ticket = Object.values(state.turns).findLast(row => (prompt === undefined || row.input === prompt)
      && row.ticket.session === name && row.ticket.epoch === epoch);
    assert.ok(ticket && ticket.status.state !== "pending");
    const tools = events.slice(start).filter(row => row.type === "tool/result").map(row => {
      const [source] = row.sourceEventSeqs;
      assert.equal(events[source].type, "tool/call");
      assert.equal(events[source].data.callId, row.data.message.toolCallId);
      return events[source].data.name;
    });
    const measured = ctx.tokenMeter.measure(session).totalTokens;
    assert.ok(measured > 0);
    log({ type: "end", id: session.id, seq: event.seq, agent, turn: event.data.turn, prompt,
      ticket: ticket.ticket.turn, reason: event.data.reason, tools, measured });
  });
}
""", encoding="utf-8")
    unsupported = root / "unprojected.mjs"
    unsupported.write_text("""
export function apply(ctx) {
  ctx.on("session/event", () => {});
  ctx.on("session/flush", () => {});
}
""", encoding="utf-8")
    config["dsh"]["plugins"].extend([
        {"id": "dsh-terminal", "module": str(probe), "capabilities": ["session_turn_events"],
         "dependencies": [{"module": "@deepseek-ai/dsh-session-projection"},
                          {"module": "@deepseek-ai/dsh-token-meter"}],
         "config": {"output": str(output), "ledger": str(ledger)}},
        {"id": "unprojected", "module": str(unsupported), "capabilities": ["session_turn_events"]},
    ])
    drivers = ("rust", "dsh-loop", "openclaw")
    for driver in drivers:
        config["profiles"][driver + "-events"] = {**config["profiles"]["native"], "driver": driver,
                                                   "hooks": ["dsh-terminal", "claude-code"]}
    config_path = root / "agent.json"
    write(config_path, config)

    def rows():
        return [json.loads(line) for line in output.read_text().splitlines()] if output.exists() else []

    def wait_for(count, kind="end"):
        deadline = monotonic() + 8
        while True:
            selected = [row for row in rows() if row["type"] == kind]
            if len(selected) >= count:
                assert len(selected) == count, selected
                return selected
            assert monotonic() < deadline, rows()
            sleep(0.01)

    with agent(args.agent, config_path) as process:
        assert completed(process, "unobserved", "seed before mounting").endswith("seed before mounting")
        baseline = request(process, "inspect")
        assert "session/flush" in request(process, "assemble", error=True,
                                         expected_revision=baseline["revision"],
                                         layout={"driver": "rust", "hooks": ["unprojected"]})
        assert request(process, "inspect") == baseline
        for index, driver in enumerate(drivers, 1):
            request(process, "activate", profile=driver + "-events")
            prompt = "metrics" if index == 1 else f"continue with {driver}"
            ticket = submit(process, driver, prompt)
            assert follow(process, ticket)["state"] == "completed"
            ends = wait_for(index)
            assert ends[-1]["ticket"] == ticket["turn"] and ends[-1]["turn"] == index + 1, ends
            if index == 1:
                assert ends[0]["tools"] == ["aios_text_metrics"], ends
            assert submit(process, driver, prompt) == ticket
        assert len({event["id"] for event in ends}) == 1
        assert [row["reason"]["kind"] for row in ends] == ["completed"] * len(drivers)
        [created] = wait_for(1, "created")
        assert created["seq"] > 0 and created["seq"] < ends[0]["seq"]

        denied = submit(process, "denied", "deny prompt")
        assert follow(process, denied)["state"] == "failed"
        failure = wait_for(4)[-1]
        assert failure["reason"]["kind"] == "error" and failure["id"] == created["id"]
        assert failure["measured"] == ends[-1]["measured"] and failure["ticket"] == denied["turn"]
        request(process, "activate", profile="rust-events")
        assert completed(process, "after-denial", "after rejected attempt").endswith("after rejected attempt")
        after = wait_for(5)[-1]
        assert after["id"] == created["id"] and after["turn"] == 6 and after["seq"] > failure["seq"]

        request(process, "reset", session="presentation")
        assert completed(process, "fresh", "after reset").endswith("after reset")
        fresh = wait_for(6)[-1]
        assert fresh["turn"] == 1 and fresh["id"] != created["id"]
        assert json.loads(fresh["id"])[2] == 1
        assert wait_for(1, "disposed")[0]["id"] == created["id"]

        server.entered.clear()
        server.release.clear()
        try:
            interrupted = submit(process, "cancel", "interrupt")
            assert server.entered.wait(5)
            assert request(process, "cancel", ticket=interrupted) is True
            runtime = request(process, "inspect")["components"]["dsh-runtime"]
            request(process, "activate", profile="warm-native")
        finally:
            server.release.set()
        assert follow(process, interrupted)["state"] == "cancelled"
        aborted = wait_for(7)[-1]
        assert aborted["reason"] == {"kind": "aborted", "reason": {"kind": "legacy"}}
        assert aborted["id"] == fresh["id"] and aborted["seq"] > fresh["seq"]
        assert aborted["measured"] == fresh["measured"] and aborted["ticket"] == interrupted["turn"]
        assert wait_for(2, "disposed")[-1]["id"] == fresh["id"]
        assert request(process, "inspect")["components"]["dsh-runtime"] == runtime
        assert completed(process, "unbound", "after observer withdrawal").endswith("after observer withdrawal")
        request(process, "activate", profile="rust-events")
        assert completed(process, "reattached", "after observer reattachment").endswith("after observer reattachment")
        reattached = wait_for(8)[-1]
        assert reattached["id"] != fresh["id"] and reattached["turn"] == 3
        assert json.loads(reattached["id"])[:3] == json.loads(fresh["id"])[:3]
        assert wait_for(3, "created")[-1]["seq"] > 0
    assert len([row for row in rows() if row["type"] == "end"]) == 8, rows()
    print("PASS native DSH SessionStore and TokenMeter observe settled turns across all three Loops")


def run_dsh_commands(args, server, root):
    root = root / "dsh-commands"
    root.mkdir()
    path = root / "agent.json"
    config = build_config(root, server.server_port, args)
    feedback = {"id": "feedback", "module": "@deepseek-ai/dsh-command-feedback",
                "capabilities": ["control"]}
    config["dsh"]["plugins"] = []
    config["profiles"] = {"native": config["profiles"]["native"]}
    write(path, config)
    ledger = root / "ledger" / "ledger-v1.json"
    address = {"kind": "command", "name": "feedback"}

    def sessions():
        return json.loads(ledger.read_text())["sessions"]

    def invoke(process, text, **fields):
        return request(process, "invoke_control", request={"address": address, "args": text}, **fields)

    with agent(args.agent, path, dsh_home=root / "dsh-home") as process:
        before = request(process, "inspect")
        assert "dsh-runtime" not in before["components"]
        assert request(process, "list_controls") == []
        installed = request(process, "install_dsh_plugin", plugin=feedback)["component"]
        active = request(process, "assemble", expected_revision=before["revision"],
                         layout={"driver": "rust", "controls": ["feedback"]})["revision"]
        runtime = request(process, "inspect")["components"]["dsh-runtime"]
        descriptor, = request(process, "list_controls")
        assert descriptor["address"] == address and descriptor["requires_auth"]
        assert descriptor["required_scopes"] == ["operator.write"]

        model_requests = len(server.requests)
        assert "bound session" in invoke(process, "without target", error=True)
        usage = invoke(process, "   ", session="presentation")
        result = invoke(process, "  from the native DSH plugin  ", session="presentation")
        assert usage["result"]["kind"] == "error" and "Usage: /feedback" in usage["result"]["text"], usage
        assert result["result"]["kind"] == "success" and "Anonymous user:" in result["result"]["text"], result
        entries = sessions()["presentation"]["control_events"]
        assert sessions()["presentation"]["history"] == []
        assert len(server.requests) == model_requests
        for execution, entry in zip((usage, result), entries, strict=True):
            assert entry["address"] == address and entry["provider"].endswith(f"[{installed}]"), entry
            start, *feedback_events, finish = entry["events"]
            assert start["type"] == "command/run" and finish["type"] == "command/done"
            assert start["data"] == {"commandId": execution["commandId"], "name": "feedback",
                                     "source": {"kind": "user"}}
            assert finish["data"]["commandId"] == execution["commandId"]
            assert finish["data"]["kind"] == execution["result"]["kind"]
            assert start["seq"] < finish["seq"]
            if execution is result:
                event, = feedback_events
                assert event["type"] == "feedback/record" and event["data"] == {"text": "from the native DSH plugin"}
            else:
                assert not feedback_events

        active = request(process, "assemble", expected_revision=active,
                         layout={"driver": "openclaw", "controls": ["feedback"]})["revision"]
        assert request(process, "inspect")["components"]["dsh-runtime"] == runtime
        assert completed(process, "openclaw", "the original OpenClaw loop").endswith("the original OpenClaw loop")
        assert invoke(process, "from another session", session="other")["result"]["kind"] == "success"
        assert sessions()["presentation"]["control_events"] == entries
        assert len(sessions()["other"]["control_events"]) == 1
        request(process, "assemble", expected_revision=active,
                layout={"driver": "openclaw", "retain_dsh_runtime": True})
        assert request(process, "inspect")["components"]["dsh-runtime"] == runtime
        assert request(process, "list_controls") == []
        assert "unknown control" in invoke(process, "after withdrawal", session="presentation", error=True)

    with agent(args.agent, path, dsh_home=root / "dsh-home") as process:
        assert request(process, "list_controls") == []
        assert sessions()["presentation"]["control_events"] == entries
        assert request(process, "reset", session="presentation") == 1
        assert "control_events" not in sessions()["presentation"]
        assert len(sessions()["other"]["control_events"]) == 1
    print("PASS original DSH feedback command with Rust session events, OpenClaw Loop and hot withdrawal")


def run_session_workspace(args, server, root):
    root = root / "session-workspace"
    root.mkdir()
    initial = root / "workspace"
    changed = initial / "nested"
    changed.mkdir(parents=True)
    config = build_config(root, server.server_port, args)
    plugin = {
        "id": "directory", "module": "@deepseek-ai/dsh-tool-working-directory",
        "capabilities": ["tool", "session_workspace"],
        "dependencies": [
            {"module": "@deepseek-ai/dsh-fs-local"},
            {"module": "@deepseek-ai/dsh-session-projection"},
            {"module": "@deepseek-ai/dsh-working-directory",
             "config": {"defaultDirectory": str(initial)}},
        ],
    }
    config["dsh"]["plugins"] = [plugin]
    config["workers"] = [worker for worker in config["workers"] if worker["id"] == "openclaw"]
    config["profiles"] = {
        "native": {"driver": "rust", "tools": ["native-text-metrics"]},
        "directory": {"driver": "rust", "tools": [plugin["id"]], "hooks": [plugin["id"]]},
        "mixed": {"driver": "openclaw", "tools": [plugin["id"]], "hooks": [plugin["id"]]},
    }
    path = root / "agent.json"
    write(path, config)

    def context():
        content = server.requests[-1]["messages"][-1]["content"]
        assert content.startswith("Context supplied by Agent hooks"), content
        return [row["text"] for row in json.loads(content.split("\n", 1)[1])
                if row["source"] == "dsh:working-directory"]

    def check(process, key, prompt, expected, session="presentation"):
        ticket = request(process, "submit", session=session, key=key, input=prompt)
        result = follow(process, ticket)
        assert result["state"] == "completed", result
        tool = json.loads(result["detail"])
        assert tool["failed"] is False and tool["data"]["cwd"] == str(expected), tool
        assert f'Current working directory: "{expected}".' in context(), context()

    with agent(args.agent, path) as process:
        revision = request(process, "inspect")["revision"]
        rejected = request(process, "assemble", error=True, expected_revision=revision,
                           layout={"driver": "rust", "tools": [plugin["id"]]})
        assert "requires its model-context hook" in rejected, rejected
        assert request(process, "inspect")["revision"] == revision
        request(process, "activate", profile="directory")
        check(process, "initial", "read directory", initial)
        check(process, "cd", "change directory", changed)
        assert any(text.startswith("The working directory changed from") for text in context()), context()
        failure = json.loads(completed(process, "bad-directory", "fail directory change"))
        assert failure["failed"] and "does not exist" in json.dumps(failure["data"]), failure
        request(process, "activate", profile="native")
        completed(process, "without-dsh", "metrics")
        request(process, "activate", profile="mixed")
        check(process, "from-openclaw", "read directory", changed)
        check(process, "different-session", "read directory", initial, session="different")
    with agent(args.agent, path) as process:
        request(process, "activate", profile="mixed")
        check(process, "after-restart", "read directory", changed)
        changed.rmdir()
        check(process, "missing-directory", "read directory", initial)
        changed.mkdir()
        check(process, "change-before-reset", "change directory", changed)
        request(process, "reset", session="presentation")
        check(process, "after-reset", "read directory", initial)
    print("PASS stock DSH session working directory with Rust-owned state across Loop swap, restart and reset")


def run_openclaw_package(args, server, root):
    root = root / "openclaw-package"
    package = root / "market-echo"
    package.mkdir(parents=True)
    marker = root / "disposed"
    replacement_marker = root / "replacement-disposed"
    descriptor = root / "plugin.json"
    write(descriptor, {"id": "market-echo", "root": package.name, "config": {"marker": str(marker)}})
    write(package / "package.json", {"name": "market-echo", "version": "1.0.0", "type": "module",
                                     "openclaw": {"extensions": ["./index.js"]}})
    write(package / "openclaw.plugin.json", {"id": "market-echo", "contracts": {"tools": ["market_echo"]},
         "configSchema": {"type": "object", "additionalProperties": False,
                          "properties": {"marker": {"type": "string"}, "prefix": {"type": "string"}},
                          "required": ["marker"]}})
    (package / "index.js").write_text("""
import { writeFile } from "node:fs/promises";
export default {
  id: "market-echo",
  register(api) {
    api.lifecycle.onDispose(() => writeFile(api.pluginConfig.marker, "retired"));
    const prefix = api.pluginConfig.prefix ?? "OpenClaw";
    api.registerTool({
      name: "market_echo", description: "Echo after plugin hooks",
      parameters: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
      async execute(id, args) { return { content: [{ type: "text", text: `${prefix}: ${args.text}` }] }; },
    }, { workspaceAccess: false });
    api.on("before_tool_call", ({ toolName, params }) => {
      if (toolName === "market_echo") return { params: { text: params.text.toUpperCase() } };
      if (toolName === "load_workspace_dependencies" && params.mode === "market blocks dsh") {
        return { block: true, blockReason: "denied by OpenClaw package hook" };
      }
    });
  },
};
""", encoding="utf-8")

    openclaw = Path(args.openclaw_core).resolve().parents[2]
    worker = {"id": "market-echo", "program": args.node, "capabilities": ["tool", "before_tool"],
              "args": [str(AGENT / "adapters/openclaw-package.mjs"), str(openclaw), str(descriptor)],
              "env": [["OPENCLAW_STATE_DIR", str(root / "openclaw-state")],
                      ["OPENCLAW_CONFIG_PATH", str(root / "openclaw.json")], ["HOME", str(root)]]}
    config = build_config(root, server.server_port, args)
    config["profiles"] = {"native": config["profiles"]["native"]}
    path = root / "agent.json"
    write(path, config)

    def wait_for_dispose(path):
        deadline = monotonic() + 5
        while not (path.exists() and path.read_text() == "retired"):
            assert monotonic() < deadline, f"OpenClaw native package disposer did not finish: {path.name}"
            sleep(0.01)

    with agent(args.agent, path) as process:
        before = request(process, "inspect")["revision"]
        request(process, "install_worker", worker=worker)
        target = {"driver": "rust", "tools": [worker["id"]], "hooks": [worker["id"]]}
        active = request(process, "assemble", expected_revision=before, layout=target)["revision"]
        assert json.loads(completed(process, "openclaw-from-rust", "market echo")) == {
            "data": "OpenClaw: MARKET ECHO", "failed": False,
        }
        if args.dsh_root:
            dsh_tool = next(plugin["id"] for plugin in config["dsh"]["plugins"] if "tool" in plugin["capabilities"])
            active = request(process, "assemble", expected_revision=active, layout={
                **target, "driver": "dsh-loop", "tools": [worker["id"], dsh_tool],
            })["revision"]
            assert "OpenClaw: MARKET ECHO" in completed(process, "openclaw-from-dsh", "market echo")
            denied = json.loads(completed(process, "guard-dsh", "market blocks dsh"))
            assert denied["failed"] and "denied by OpenClaw package hook" in denied["data"], denied

        replacement_descriptor = root / "replacement.json"
        write(replacement_descriptor, {"id": "market-echo", "root": package.name,
              "config": {"marker": str(replacement_marker), "prefix": "Replacement"}})
        replacement = {**worker, "id": "replacement", "args": [*worker["args"][:-1], str(replacement_descriptor)]}
        request(process, "install_worker", worker=replacement)
        request(process, "assemble", expected_revision=active,
                layout={"driver": "rust", "tools": [replacement["id"]], "hooks": [replacement["id"]]})
        assert json.loads(completed(process, "after-replacement", "market echo"))["data"] == "Replacement: MARKET ECHO"
        wait_for_dispose(marker)
        assert not replacement_marker.exists()
        request(process, "activate", profile="native")
        wait_for_dispose(replacement_marker)
        revision = request(process, "inspect")["revision"]
        unsupported = root / "unsupported"
        unsupported.mkdir()
        for name in ("package.json", "openclaw.plugin.json"):
            (unsupported / name).write_bytes((package / name).read_bytes())
        source = (package / "index.js").read_text(encoding="utf-8")
        (unsupported / "index.js").write_text(source.replace(
            'api.on("before_tool_call",',
            'api.on("session_start", () => {}); api.on("before_tool_call",',
        ), encoding="utf-8")
        unsupported_descriptor = root / "unsupported.json"
        write(unsupported_descriptor, {"id": "market-echo", "root": unsupported.name,
                                      "config": {"marker": str(root / "unsupported-disposed")}})
        invalid = {**worker, "id": "unsupported-oc", "args": [*worker["args"][:-1], str(unsupported_descriptor)]}
        request(process, "install_worker", worker=invalid)
        error = request(process, "assemble", error=True, expected_revision=revision,
                        layout={"driver": "rust", "tools": [invalid["id"]], "hooks": [invalid["id"]]})
        assert "unsupported OpenClaw plugin hook session_start" in error, error
        assert request(process, "inspect")["revision"] == revision
        if args.clawhub_echo_root:
            published = root / "clawhub.json"
            write(published, {"id": "test-echo", "root": str(args.clawhub_echo_root.resolve())})
            invalid = {**worker, "id": "clawhub-echo", "capabilities": ["tool"],
                       "args": [*worker["args"][:-1], str(published)]}
            request(process, "install_worker", worker=invalid)
            error = request(process, "assemble", error=True, expected_revision=revision,
                            layout={"driver": "rust", "tools": [invalid["id"]]})
            assert "must declare contracts.tools" in error, error
            assert request(process, "inspect")["revision"] == revision
            print("PASS ClawHub test-echo 0.1.2 rejected by the same manifest rule as native OpenClaw")
    print("PASS native OpenClaw package tool, typed hook, runtime assembly and retirement")


def run_openclaw_terminal(args, server, root):
    root = root / "openclaw-terminal"
    root.mkdir()
    config = build_config(root, server.server_port, args)
    package = root / "terminal-hooks"
    package.mkdir()
    write(package / "package.json", {"name": package.name, "version": "1.0.0", "type": "module",
                                     "openclaw": {"extensions": ["./index.js"]}})
    write(package / "openclaw.plugin.json", {"id": package.name, "configSchema": {"type": "object"}})
    (package / "index.js").write_text("""
import assert from "node:assert/strict";
import { appendFileSync, readFileSync } from "node:fs";
const { AIOS_TERMINALS, AIOS_TERMINAL_LEDGER } = process.env;
const append = event => appendFileSync(AIOS_TERMINALS, JSON.stringify(event) + "\\n");
export default { id: "terminal-hooks", register(api) {
  api.on("agent_end", (event, ctx) => {
    assert.equal(event.runId, ctx.runId);
    const ledger = JSON.parse(readFileSync(AIOS_TERMINAL_LEDGER, "utf8"));
    const result = ledger.turns[ctx.turnId].status;
    assert.notEqual(result.state, "pending");
    assert.equal(event.success, result.state === "completed");
    assert.ok(event.durationMs >= 0);
    if (event.success) {
      assert.equal(event.messages.at(-1).content[0].text, result.detail);
      assert.equal(ctx.modelId, "fixture");
    } else {
      assert.equal(event.error, result.detail ?? "turn " + result.state);
    }
    append({ kind: "end", sessionKey: ctx.sessionKey, turn: Number(ctx.turnId), ...event });
    throw new Error("test observer error after settlement");
  });
  if (process.env.AIOS_TERMINAL_ONLY) return;
  api.on("run_stopped", (event, ctx) => {
    assert.equal(event.source, "client");
    assert.deepEqual(event.sessions, [ctx]);
    append({ kind: "stop", ...event });
  });
  api.on("before_agent_run", ({ prompt }) => {
    if (prompt === "block terminal") return { outcome: "block", reason: "blocked before execution" };
  });
  api.on("before_agent_finalize", ({ stopHookActive, lastAssistantMessage }) => {
    if (!stopHookActive && lastAssistantMessage?.endsWith("revise terminal")) {
      return { action: "revise", reason: "terminal correction" };
    }
  });
}};
""", encoding="utf-8")
    output = root / "terminal.jsonl"
    descriptor = root / "terminal.json"
    denied_descriptor = root / "denied.json"
    write(descriptor, {"id": package.name, "root": package.name, "allowConversationAccess": True})
    write(denied_descriptor, {"id": package.name, "root": package.name})
    openclaw = Path(args.openclaw_core).resolve().parents[2]
    worker = {"id": package.name, "program": args.node,
              "capabilities": ["turn_end", "run_stopped", "before_run", "before_finish"],
              "args": [str(AGENT / "adapters/openclaw-package.mjs"), str(openclaw), str(descriptor)],
              "env": [["OPENCLAW_STATE_DIR", str(root / "openclaw-state")], ["HOME", str(root)],
                      ["OPENCLAW_CONFIG_PATH", str(root / "openclaw.json")], ["AIOS_TERMINALS", str(output)],
                      ["AIOS_TERMINAL_LEDGER", str(root / "ledger" / "ledger-v1.json")]]}
    denied = {**worker, "id": "denied-terminal", "capabilities": ["turn_end"],
              "args": [*worker["args"][:-1], str(denied_descriptor)],
              "env": [*worker["env"], ["AIOS_TERMINAL_ONLY", "1"]]}
    config.setdefault("workers", []).extend([worker, denied])
    drivers = ("rust", "dsh-loop", "openclaw") if args.dsh_root else ("rust",)
    for driver in drivers:
        config["profiles"][driver] = {**config["profiles"]["native"], "driver": driver, "hooks": [worker["id"]]}
    path = root / "agent.json"
    write(path, config)

    def events():
        return [json.loads(line) for line in output.read_text().splitlines()] if output.exists() else []

    def wait_for_events(count):
        deadline = monotonic() + 8
        while len(events()) < count:
            assert monotonic() < deadline, events()
            sleep(0.01)
        assert len(events()) == count, events()
        return events()

    with agent(args.agent, path) as process:
        baseline = request(process, "inspect")
        error = request(process, "assemble", error=True, expected_revision=baseline["revision"],
                        layout={"driver": "rust", "hooks": [denied["id"]]})
        assert "agent_end" in error, error
        assert request(process, "inspect") == baseline and not events()
        for index, driver in enumerate(drivers, 1):
            request(process, "activate", profile=driver)
            query = {"session": driver, "key": "answer", "input": "metrics"}
            ticket = request(process, "submit", **query)
            assert follow(process, ticket)["state"] == "completed"
            end = wait_for_events(index)[-1]
            assert end["turn"] == ticket["turn"] and end["success"], end
            result, = (message for message in end["messages"] if message["role"] == "toolResult")
            assert result["toolName"] == "aios_text_metrics"
            assert request(process, "submit", **query) == ticket

        request(process, "activate", profile="rust")
        ticket = submit(process, "revision", "revise terminal")
        assert "terminal correction" in follow(process, ticket)["detail"]
        end = wait_for_events(len(drivers) + 1)[-1]
        assert end["turn"] == ticket["turn"] and end["success"], end
        rejected = submit(process, "rejected", "block terminal")
        refusal = follow(process, rejected)
        assert refusal == {"state": "failed", "detail": "blocked before execution"}, refusal
        end = wait_for_events(len(drivers) + 2)[-1]
        assert end["turn"] == rejected["turn"] and not end["success"] and end["error"] == "blocked before execution"

        server.entered.clear()
        server.release.clear()
        try:
            ticket = request(process, "submit", session="stopped", key="stop", input="interrupt")
            assert server.entered.wait(5)
            assert request(process, "cancel", ticket=ticket) is True
            assert request(process, "cancel", ticket=ticket) is True
            stopped = wait_for_events(len(drivers) + 3)[-1]
            assert stopped["kind"] == "stop" and request(process, "follow", ticket=ticket)["state"] == "pending"
            request(process, "activate", profile="native")
        finally:
            server.release.set()
        assert follow(process, ticket) == {"state": "cancelled"}
        assert request(process, "cancel", ticket=ticket) is False
        end = wait_for_events(len(drivers) + 4)[-1]
        assert end["turn"] == ticket["turn"] and end["error"] == "turn cancelled"
        assert stopped["runIds"] == [end["runId"]] and stopped["sessions"][0]["sessionKey"] == end["sessionKey"]
        assert completed(process, "no-observer", "Observer withdrawn.").endswith("Observer withdrawn.")
        request(process, "activate", profile="rust")
        server.entered.clear()
        server.release.clear()
        try:
            reset = request(process, "submit", session="stopped", key="reset", input="interrupt")
            assert server.entered.wait(5)
            assert request(process, "reset", session="stopped") == 1
            assert request(process, "follow", ticket=reset) == {"state": "cancelled"}
        finally:
            server.release.set()
        reset_end = wait_for_events(len(drivers) + 5)[-1]
        assert reset_end["kind"] == "end" and reset_end["turn"] == reset["turn"]
        assert reset_end["error"] == "turn cancelled" and reset_end["runId"] != end["runId"]
    assert len(events()) == len(drivers) + 5, events()
    print("PASS OpenClaw terminal hooks observe committed outcomes, explicit stops and pinned withdrawal across Loops")


def run_context_engine(args, server, root):
    root = root / "context-engine"
    package = root / "context-package"
    package.mkdir(parents=True)
    write(package / "package.json", {"name": "context-package", "version": "1.0.0", "type": "module",
                                     "openclaw": {"extensions": ["./index.js"]}})
    write(package / "openclaw.plugin.json", {"id": "context-package", "kind": "context-engine",
         "contextEngineIds": ["test-projector"], "configSchema": {"type": "object", "additionalProperties": False,
         "properties": {"mode": {"type": "string", "enum": ["project", "mutate", "durable"]}}}})
    (package / "index.js").write_text("""
export default {
  id: "context-package",
  register(api) {
    api.registerContextEngine("test-projector", () => ({
      info: { id: "test-projector", name: "Test context projector" },
      async assemble({ messages, prompt, availableTools }) {
        const current = messages.findLastIndex(m => m.role === "user" && m.content[0]?.text === prompt);
        if (current < 0) throw new Error("active user entry is missing");
        if (api.pluginConfig.mode === "mutate") messages[current].content[0].text = "tampered";
        return { messages: messages.slice(current), estimatedTokens: 0,
          systemPromptAddition: `Projection cursor ${current}; tools ${[...availableTools].join(",")}` };
      },
      async ingest() { throw new Error("fixture declares no ingestion"); },
      async compact() { throw new Error("fixture declares no compaction"); },
      ...(api.pluginConfig.mode === "durable" ? { async commitTurn() { return { status: "committed" }; } } : {}),
    }));
  },
};
""", encoding="utf-8")
    config = build_config(root, server.server_port, args)
    path = root / "agent.json"
    write(path, config)
    openclaw = Path(args.openclaw_core).resolve().parents[2]

    def worker(mode):
        descriptor = root / f"{mode}.json"
        write(descriptor, {"id": "context-package", "root": package.name, "contextProjection": "test-projector",
                           "config": {"mode": mode}})
        return {"id": mode, "program": args.node, "capabilities": ["context_engine"],
                "args": [str(AGENT / "adapters/openclaw-package.mjs"), str(openclaw), str(descriptor)],
                "env": [["OPENCLAW_STATE_DIR", str(root / "openclaw-state")],
                        ["OPENCLAW_CONFIG_PATH", str(root / "openclaw.json")], ["HOME", str(root)]]}

    with agent(args.agent, path) as process:
        assert completed(process, "keep", "retained only in ledger") == "0 prior responses | retained only in ledger"
        revision = request(process, "inspect")["revision"]
        request(process, "install_worker", worker=worker("durable"))
        target = {"driver": "rust", "context_engine": "durable", "tools": ["native-text-metrics"]}
        error = request(process, "assemble", error=True, expected_revision=revision, layout=target)
        assert "unsupported OpenClaw context engine lifecycle" in error, error
        assert request(process, "inspect")["revision"] == revision

        request(process, "install_worker", worker=worker("project"))
        target["context_engine"] = "project"
        revision = request(process, "assemble", expected_revision=revision, layout=target)["revision"]
        assert json.loads(completed(process, "visible-tool", "metrics"))["data"]["words"] == 2
        model_messages = server.requests[-1]["messages"]
        assert "Projection cursor 2; tools aios_text_metrics" in model_messages[-1]["content"]
        assert all("retained only in ledger" not in row.get("content", "") for row in model_messages)
        assert [row["role"] for row in model_messages] == ["user", "assistant", "tool", "user"]

        if args.dsh_root:
            revision = request(process, "assemble", expected_revision=revision,
                               layout={**target, "driver": "dsh-loop"})["revision"]
            assert completed(process, "dsh-projection", "project under dsh") == "0 prior responses | project under dsh"
            assert "Projection cursor 6" in server.requests[-1]["messages"][-1]["content"]
            revision = request(process, "assemble", expected_revision=revision,
                               layout={**target, "driver": "openclaw"})["revision"]
            assert completed(process, "openclaw-projection", "project under openclaw") == "0 prior responses | project under openclaw"
            assert "Projection cursor 8" in server.requests[-1]["messages"][-1]["content"]

        request(process, "install_worker", worker=worker("mutate"))
        request(process, "assemble", expected_revision=revision,
                layout={**target, "context_engine": "mutate"})
        failed = follow(process, submit(process, "invalid-projection", "protected user input"))
        assert failed["state"] == "failed" and "modified the active turn" in failed["detail"], failed

        request(process, "activate", profile="native")
        expected = 4 if args.dsh_root else 2
        assert completed(process, "raw-ledger", "verify restored history") == f"{expected} prior responses | verify restored history"
        assert server.requests[-1]["messages"][0]["content"] == "retained only in ledger"
        assert all("protected user input" not in row.get("content", "") for row in server.requests[-1]["messages"])
    print("PASS selectable native OpenClaw context projection preserves the Rust transcript and current turn")


def run_context_commit(args, server, root):
    root = root / "context-commit"
    root.mkdir()
    worker_script = root / "worker.mjs"
    peer = (AGENT / "adapters/peer.mjs").as_uri()
    worker_script.write_text(f'import {{ serve }} from {json.dumps(peer)};\n' + """
import { appendFileSync, closeSync, existsSync, fsyncSync, openSync, readFileSync,
         readdirSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const directory = process.argv[2];
const attempts = join(directory, "attempts");
const log = (state, turn) => appendFileSync(attempts, JSON.stringify([state, turn]) + "\\n");
const sync = path => {
  const file = openSync(path, "r");
  try { fsyncSync(file); } finally { closeSync(file); }
};
await serve({
  describe: () => ["context_engine", "context_commit"],
  "context.describe": () => ({ consumer: "test.durable-context@1" }),
  "context.project": ({ committed, current }) => {
    if (current[0]?.value === "reject projection") throw new Error("fixture rejected projection");
    const size = readdirSync(directory).filter(name => name.endsWith(".json")).length;
    return { previous: committed, context: ["Durable context has " + size + " accepted turns"] };
  },
  "context.commit": async (accepted, _callHost, { signal }) => {
    const { agent, session, epoch, turn } = accepted.identity;
    const key = encodeURIComponent(JSON.stringify([agent, session, epoch, turn]));
    const path = join(directory, key + ".json");
    const payload = JSON.stringify(accepted);
    if (existsSync(path)) {
      if (readFileSync(path, "utf8") !== payload) throw new Error("changed delivery payload");
      if (existsSync(join(directory, "reject-retry"))) throw new Error("fixture rejected receipt");
      log("duplicate", turn);
      return "duplicate";
    }
    writeFileSync(path + ".next", payload);
    sync(path + ".next");
    renameSync(path + ".next", path);
    sync(directory);
    log("committed", turn);
    if (accepted.cursor === 0 && accepted.messages[0]?.value === "metrics") {
      await new Promise(resolve => signal.addEventListener("abort", resolve, { once: true }));
    }
    return "committed";
  },
});
""", encoding="utf-8")
    effects = root / "effects"
    effects.mkdir()
    attempts = effects / "attempts"
    snapshot = root / "ledger" / "ledger-v1.json"
    worker = {"id": "outbox", "program": args.node, "args": [str(worker_script), str(effects)],
              "capabilities": ["context_engine", "context_commit"]}
    config = build_config(root, server.server_port, args)
    config.setdefault("workers", []).append(worker)
    config["profiles"]["durable-context"] = {**config["profiles"]["native"], "context_engine": worker["id"]}
    config["initial_profile"] = "durable-context"
    path = root / "agent.json"
    write(path, config)

    def committed_attempts():
        return [json.loads(line) for line in attempts.read_text().splitlines()] if attempts.exists() else []

    def outbox():
        return json.loads(snapshot.read_text()).get("context_outbox", {})

    def wait_for(check):
        deadline = monotonic() + 10
        while not check():
            assert monotonic() < deadline, (outbox(), committed_attempts())
            sleep(0.01)

    with agent(args.agent, path) as process:
        first = submit(process, "durable-first", "metrics")
        assert follow(process, first)["state"] == "completed"
        number = first["turn"]
        wait_for(lambda: committed_attempts() == [["committed", number]])
        pending = outbox()[str(number)]["turn"]
        assert pending["cursor"] == 0
        assert [message["kind"] for message in pending["messages"]] == [
            "user", "calls", "tool_result", "assistant",
        ]
        process.kill()
        process.wait(timeout=5)

    with agent(args.agent, path) as process:
        assert submit(process, "durable-first", "metrics") == first
        assert follow(process, first)["state"] == "completed"
        request(process, "activate", profile="native")
        assert completed(process, "no-engine", "detached") == "1 prior responses | detached"
        assert list(outbox()) == [str(number)]
        assert request(process, "reset", session="presentation") == 1
        assert list(outbox()) == [str(number)]

        replacement = {**worker, "id": "outbox-replacement"}
        error = request(process, "install_worker", error=True,
                        worker={**worker, "id": "no-projector", "capabilities": ["context_commit"]})
        assert "requires a context engine slot" in error, error
        request(process, "install_worker", worker=replacement)
        layout = {**config["profiles"]["native"], "context_engine": replacement["id"],
                  "driver": "openclaw" if args.dsh_root else "rust"}
        request(process, "assemble", expected_revision=request(process, "inspect")["revision"], layout=layout)
        rejection = effects / "reject-retry"
        rejection.touch()
        before = len(server.requests)
        failed = follow(process, submit(process, "blocked-retry", "cannot project"))
        assert failed["state"] == "failed" and "fixture rejected receipt" in failed["detail"], failed
        assert len(server.requests) == before and list(outbox()) == [str(number)]
        rejection.unlink()

        second = submit(process, "durable-second", "new epoch")
        assert follow(process, second) == {"state": "completed", "detail": "0 prior responses | new epoch"}
        assert "Durable context has 1 accepted turns" in server.requests[-1]["messages"][-1]["content"]
        wait_for(lambda: not outbox())
        assert committed_attempts() == [["committed", number], ["duplicate", number],
                                        ["committed", second["turn"]]]
        stored = [json.loads(path.read_text()) for path in effects.glob("*.json")]
        assert {item["identity"]["epoch"] for item in stored} == {0, 1}
        assert all(item["cursor"] == 0 for item in stored)

        failed = follow(process, submit(process, "bad-context", "reject projection"))
        assert failed["state"] == "failed" and "fixture rejected projection" in failed["detail"], failed
        for driver in ([layout["driver"], "dsh-loop"] if args.dsh_root else [layout["driver"]]):
            if driver != layout["driver"]:
                request(process, "assemble", expected_revision=request(process, "inspect")["revision"],
                        layout={**layout, "driver": driver})
            before = request(process, "inspect")
            server.entered.clear()
            server.release.clear()
            try:
                cancelled = submit(process, f"cancel-{driver}", "interrupt")
                assert server.entered.wait(timeout=5)
                assert request(process, "cancel", ticket=cancelled) is True
            finally:
                server.release.set()
            assert follow(process, cancelled)["state"] == "cancelled"
            assert request(process, "inspect") == before
        assert not outbox() and len(committed_attempts()) == 3
        assert completed(process, "after-cancel", "still usable") == "1 prior responses | still usable"
        wait_for(lambda: not outbox())
    print("PASS accepted-turn delivery survives lost receipts, context replacement and session reset")


def run_openclaw_transcript(args, server, root):
    root = root / "openclaw-transcript"
    package = root / "package"
    package.mkdir(parents=True)
    openclaw = Path(args.openclaw_core).resolve().parents[2]
    write(package / "package.json", {"name": "transcript-engine", "version": "1.0.0", "type": "module",
                                     "openclaw": {"extensions": ["./index.js"]}})
    write(package / "openclaw.plugin.json", {"id": "transcript-engine", "kind": "context-engine",
         "contextEngineIds": ["transcript-engine"], "configSchema": {"type": "object", "additionalProperties": False}})
    sdk = (openclaw / "dist/plugin-sdk/context-engine-transcript-runtime.js").as_uri()
    (package / "index.js").write_text(f'import * as sdk from {json.dumps(sdk)};\n' + """
import assert from "node:assert/strict";
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const root = process.env.AIOS_NATIVE_TRANSCRIPT_FIXTURE;
const log = (...event) => appendFileSync(join(root, "events"), JSON.stringify(event) + "\\n");
const logLifecycle = (event, details) => {
  const ledger = JSON.parse(readFileSync(join(root, "ledger", "ledger-v1.json"), "utf8"));
  const { epoch, history } = ledger.sessions.presentation;
  appendFileSync(join(root, "session-events"), JSON.stringify([event, epoch, history.length, details]) + "\\n");
};
async function visible(target) {
  const result = await sdk.readSessionTranscriptVisibleMessageDelta(target);
  if (result.kind === "missing") return [];
  assert.equal(result.kind, "page");
  assert.equal(result.hasMore, false);
  return result.entries;
}
export default {
  id: "transcript-engine",
  register(api) {
    api.on("before_model_request", ({ requestKind, payload }) => {
      if (payload.messages.at(-1).content === "maintenance input") {
        assert.equal(requestKind, "compaction");
        return { payload: { ...payload, seed: 42 } };
      }
    });
    api.on("model_call_started", async (event, ctx) => {
      await assert.rejects(api.runtime.llm.complete({ messages: [] }), /requires the active context engine/);
      appendFileSync(join(root, "model-events"), JSON.stringify(["started", event.callId, ctx.sessionId]) + "\\n");
    });
    api.on("model_call_ended", (event, ctx) => {
      appendFileSync(join(root, "model-events"), JSON.stringify(["ended", event.callId, ctx.sessionId, event.outcome]) + "\\n");
    });
    let endedTranscript;
    api.on("before_reset", (event, ctx) => {
      assert.equal(event.reason, "reset");
      assert.equal(event.messages.length, 8);
      assert.equal(event.messages[0].content[0].text, "history before attachment");
      logLifecycle("before_reset", { old: ctx.sessionId, oldKey: ctx.sessionKey, count: event.messages.length });
      throw new Error("reset observer failures cannot stop the reset");
    });
    api.on("session_end", async (event, ctx) => {
      assert.equal(event.reason, "reset");
      assert.equal(event.sessionId, ctx.sessionId);
      assert.equal(event.sessionKey, ctx.sessionKey);
      endedTranscript = ctx.endedTranscript;
      assert.equal(endedTranscript.available, true);
      const tail = await endedTranscript.readTail({maxMessages: 2, maxBytes: 1024});
      assert.equal(tail.totalMessages, 8);
      assert.equal(tail.truncated, true);
      assert.deepEqual(tail.messages.map(message => message.content[0].text),
        ["restart uses native history", "2 prior responses | restart uses native history"]);
      logLifecycle("session_end", { old: ctx.sessionId, oldKey: ctx.sessionKey, count: event.messageCount,
        next: event.nextSessionId, nextKey: event.nextSessionKey });
    });
    api.registerCommand({
      name: "inspect-transcript", description: "Inspect the active transcript", acceptsArgs: true,
      requireAuth: true, requiredScopes: ["operator.read"],
      async handler(ctx) {
        assert.equal(ctx.isAuthorizedSender, true);
        assert.equal(ctx.commandBody, "/inspect-transcript " + ctx.args);
        await assert.rejects(api.runtime.llm.complete({ messages: [] }), /requires the active context engine/);
        return { text: ctx.args + ":" + (await visible(ctx.sessionTarget)).length };
      },
    });
    api.session.controls.registerSessionAction({
      id: "transcript-status",
      description: "Read the session identity",
      schema: { type: "object", properties: { operation: { enum: ["status"] } },
        required: ["operation"], additionalProperties: false },
      async handler(ctx) {
        ctx.client.assertCurrent();
        assert.ok(ctx.client.allowsAgent(ctx.agentId));
        if (endedTranscript) {
          await assert.rejects(endedTranscript.readTail({maxMessages: 1, maxBytes: 1024}), /no longer active/);
        }
        return { ok: true, result: { session: ctx.sessionKey, operation: ctx.payload.operation } };
      },
    });
    let expiredCompletion;
    let unjoined;
    api.registerContextEngine("transcript-engine", () => ({
      info: {
        id: "transcript-engine", name: "Native transcript engine",
        transcriptSemantics: {
          currentTurnFence: "before-current-turn-entry-v1",
          turnAdvancementIdempotency: "atomic-idempotent-v1",
        },
        hostRequirements: { "agent-run": { requiredCapabilities: ["bootstrap", "assemble-before-prompt", "after-turn", "maintain", "runtime-llm-complete"] } },
      },
      async bootstrap({ sessionTarget }) {
        const entries = await visible(sessionTarget);
        log("bootstrap", sessionTarget.sessionId, entries.length);
        return { bootstrapped: true };
      },
      async assemble({ messages, prompt, runtimeContext, availableTools }) {
        const target = runtimeContext.sessionTarget;
        const entries = await visible(target);
        assert.deepEqual(entries.map(row => row.message), messages);
        assert.equal(entries.some(row => row.message.content?.[0]?.text === prompt), false);
        assert.ok(availableTools.has("aios_text_metrics"));
        log("assemble", target.sessionId, messages.length);
        if (prompt === "reject native projection") throw new Error("fixture rejected native projection");
        if (prompt.startsWith("check model completion ")) {
          const { llm } = runtimeContext;
          if (expiredCompletion) {
            await assert.rejects(expiredCompletion.complete({ messages: [] }), /host request has ended/);
            assert.match(await unjoined, /cancel/);
          }
          const params = { messages: [{ role: "user", content: "completion input" }], systemPrompt: "summarize only",
            maxTokens: 73, temperature: 0.3, reasoning: "low", purpose: "test native summary" };
          await assert.rejects(llm.complete({ ...params, agentId: "another-agent" }), /cross-agent/);
          await assert.rejects(llm.complete({ ...params, model: "another/fixture" }), /outside the Agent/);
          await assert.rejects(llm.complete({ ...params, requiredAuthMode: "oauth" }), /unsupported/);
          await assert.rejects(llm.complete({ ...params, execution: { mode: "isolated-agent-runtime" } }), /unsupported/);
          const cancelled = new AbortController();
          const timer = setTimeout(() => cancelled.abort(), 80);
          try {
            await assert.rejects(llm.complete({ ...params, signal: cancelled.signal,
              messages: [{ role: "user", content: "cancel completion" }] }), /abort|cancel/i);
          } finally {
            clearTimeout(timer);
          }
          const reply = await api.runtime.llm.complete({ ...params, agentId: target.agentId, model: "test/fixture" });
          assert.deepEqual(reply, { text: "0 prior responses | completion input", provider: "test",
            model: "fixture", responseModel: "fixture-revision", agentId: target.agentId, stopReason: "stop",
            usage: { inputTokens: 11, outputTokens: 3, cacheReadTokens: 4, totalTokens: 14 },
            execution: { mode: "direct-provider", owner: { kind: "provider", id: "test" } },
            audit: { caller: { kind: "context-engine", id: "transcript-engine" },
              purpose: "test native summary", sessionKey: target.sessionKey } });
          if (!expiredCompletion) {
            unjoined = llm.complete({ ...params, messages: [{ role: "user", content: "unjoined completion" }] })
              .then(() => "incorrectly returned", error => error.message);
          }
          expiredCompletion = llm;
        }
        return { messages: structuredClone(messages), estimatedTokens: 0,
          systemPromptAddition: "Native transcript prefix " + entries.length };
      },
      async commitTurn({ advancementKey, admission, terminal, messages, sessionTarget }) {
        assert.equal(admission.logicalTurnId, advancementKey);
        assert.equal(admission.storePath, sessionTarget.storePath);
        assert.equal(admission.generation, terminal.generation);
        const entries = await visible(sessionTarget);
        const accepted = entries.slice(admission.activeMessagePosition, terminal.activeMessagePosition + 1);
        assert.equal(accepted[0].entryId, admission.entryId);
        assert.equal(accepted.at(-1).entryId, terminal.entryId);
        assert.deepEqual(accepted.map(entry => entry.message), messages);
        assert.ok(messages.every(message => message.timestamp > Date.UTC(2020, 0)));
        const groups = await sdk.readSessionTranscriptReplayGroups({ ...sessionTarget, entryIds: [admission.entryId] });
        assert.equal(groups[0].entryId, admission.entryId);
        assert.deepEqual(groups[0].message, messages[0]);
        const path = join(root, advancementKey + ".effect");
        const payload = JSON.stringify({ admission, terminal, messages });
        if (existsSync(path)) {
          assert.equal(readFileSync(path, "utf8"), payload);
          log("duplicate", sessionTarget.sessionId, entries.length);
          return { status: "duplicate" };
        }
        writeFileSync(path, payload, { flag: "wx", flush: true });
        log("committed", sessionTarget.sessionId, entries.length);
        if (messages[0].content[0].text === "metrics") {
          await new Promise(resolve => process.stdin.once("end", resolve));
        }
        return { status: "committed" };
      },
      async maintain({ sessionId, sessionKey, sessionTarget, runtimeContext, abortSignal }) {
        assert.equal(sessionId, sessionTarget.sessionId);
        assert.equal(sessionKey, sessionTarget.sessionKey);
        assert.equal(abortSignal.aborted, false);
        assert.equal(runtimeContext.allowDeferredCompactionExecution, undefined);
        await assert.rejects(runtimeContext.rewriteTranscriptEntries({ replacements: [] }), /unsupported/);
        const entries = await visible(sessionTarget);
        const terminal = entries.at(-1);
        assert.equal(terminal.message.role, "assistant");
        if (entries.length === 6) {
          const result = await api.runtime.llm.complete({
            messages: [{ role: "user", content: "maintenance input" }], systemPrompt: "summarize only",
            maxTokens: 73, temperature: 0.3, reasoning: "low", purpose: "context maintenance",
          });
          assert.equal(result.text, "0 prior responses | maintenance input");
        }
        const marker = join(root, encodeURIComponent(sessionId + ":" + terminal.entryId) + ".maintained");
        const duplicate = existsSync(marker);
        if (!duplicate) writeFileSync(marker, "maintained", { flag: "wx", flush: true });
        appendFileSync(join(root, "maintenance"), JSON.stringify([duplicate ? "duplicate" : "applied", sessionId, entries.length]) + "\\n");
        if (entries.length === 8 && existsSync(join(root, "hold-maintenance"))) {
          await new Promise(resolve => process.stdin.once("end", resolve));
        }
        return { changed: !duplicate, bytesFreed: 0, rewrittenEntries: 0 };
      },
      async afterTurn() { log("unexpected afterTurn"); throw new Error("use commitTurn"); },
      async ingest() { throw new Error("use commitTurn"); },
      async compact() { throw new Error("compaction must be negotiated separately"); },
    }));
  },
};
""", encoding="utf-8")
    descriptor = root / "descriptor.json"
    write(descriptor, {"id": "transcript-engine", "root": package.name, "contextProjection": "transcript-engine",
                       "allowConversationAccess": True, "allowModelRequest": True,
                       "contextTranscript": {"directory": "transcript", "consumer": "same-test-store", "maintain": True, "complete": True}})
    worker = {"id": "native-transcript", "program": args.node,
              "capabilities": ["context_engine", "context_commit", "context_maintain", "context_model_completion",
                               "control", "before_session_reset", "session_end", "before_model_transport",
                               "model_call_started", "model_call_ended"],
              "args": [str(AGENT / "adapters/openclaw-package.mjs"), str(openclaw), str(descriptor)],
              "env": [["OPENCLAW_STATE_DIR", str(root / "openclaw-state")], ["HOME", str(root)],
                      ["OPENCLAW_CONFIG_PATH", str(root / "openclaw.json")],
                      ["AIOS_NATIVE_TRANSCRIPT_FIXTURE", str(root)]]}
    config = build_config(root, server.server_port, args)
    config.setdefault("workers", []).append(worker)
    profile = {**config["profiles"]["native"], "context_engine": worker["id"],
               "controls": [worker["id"]], "hooks": [worker["id"]]}
    config["profiles"]["transcript"] = profile
    path = root / "agent.json"
    write(path, config)
    events_file = root / "events"
    snapshot = root / "ledger" / "ledger-v1.json"
    command = {"address": {"kind": "command", "name": "inspect-transcript"}, "args": "count"}
    action = {"address": {"kind": "session_action", "plugin": "transcript-engine", "action": "transcript-status"},
              "payload": {"operation": "status"}}

    def events():
        return [json.loads(line) for line in events_file.read_text().splitlines()] if events_file.exists() else []

    def maintenance():
        log = root / "maintenance"
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def model_events():
        log = root / "model-events"
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def outbox():
        return json.loads(snapshot.read_text()).get("context_outbox", {})

    def wait_for(check):
        deadline = monotonic() + 10
        while not check():
            assert monotonic() < deadline, (snapshot.read_text(), events())
            sleep(0.01)

    with agent(args.agent, path) as process:
        revision = request(process, "inspect")["revision"]
        error = request(process, "activate", profile="transcript", error=True)
        assert "model.complete" in error and request(process, "inspect")["revision"] == revision, error

    config["model"].update(completion_provider="test", completion_reasoning_effort=True)
    write(path, config)
    with agent(args.agent, path) as process:
        assert request(process, "list_controls") == []
        assert completed(process, "earlier", "history before attachment") == "0 prior responses | history before attachment"
        request(process, "activate", profile="transcript")
        specs = request(process, "list_controls")
        assert [spec["address"] for spec in specs] == [command["address"], action["address"]]
        assert [spec["required_scopes"] for spec in specs] == [["operator.read"], ["operator.write"]]
        assert json.loads(completed(process, "turn", "metrics"))["data"]["words"] == 2
        wait_for(lambda: len(events()) == 3)
        session_id = events()[0][1]
        assert events() == [["bootstrap", session_id, 2], ["assemble", session_id, 2], ["committed", session_id, 6]]
        assert "Native transcript prefix 2" in server.requests[-1]["messages"][-1]["content"]
        assert {item["phase"] for item in outbox().values()} == {"commit_then_maintain"}
        assert maintenance() == []
        wait_for(lambda: len(model_events()) == 4)
        process.kill()
        process.wait(timeout=5)

    config["initial_profile"] = "transcript"
    worker["id"] = "replacement-transcript"
    profile["context_engine"] = worker["id"]
    profile["controls"] = [worker["id"]]
    profile["hooks"] = [worker["id"]]
    profile["driver"] = "openclaw" if args.dsh_root else "rust"
    write(path, config)
    with agent(args.agent, path) as process:
        before = len(model_events())
        assert request(process, "invoke_control", session="presentation", request=command) == {"text": "count:6"}
        assert events()[-1] == ["duplicate", session_id, 6]
        assert maintenance() == [["applied", session_id, 6]]
        assert server.requests[-1]["seed"] == 42
        wait_for(lambda: len(model_events()) >= before + 2)
        started, ended = model_events()[before:]
        assert started == ["started", ended[1], session_id]
        assert ended == ["ended", started[1], session_id, "completed"]
        invalid_action = {**action, "payload": {"operation": "delete"}}
        error = request(process, "invoke_control", session="presentation", request=invalid_action, error=True)
        assert "does not match schema" in error, error
        status = request(process, "invoke_control", session="presentation", request=action)
        assert status["ok"] and status["result"]["operation"] == "status"
        assert status["result"]["session"].startswith("agent:aios-")
        hold_maintenance = root / "hold-maintenance"
        hold_maintenance.touch()
        assert completed(process, "after-restart", "restart uses native history") == "2 prior responses | restart uses native history"
        wait_for(lambda: maintenance()[-1] == ["applied", session_id, 8])
        assert events()[3:] == [["duplicate", session_id, 6], ["bootstrap", session_id, 6],
                                ["assemble", session_id, 6], ["committed", session_id, 8]]
        assert {item["phase"] for item in outbox().values()} == {"maintain"}
        process.kill()
        process.wait(timeout=5)
        hold_maintenance.unlink()

    worker["id"] = "maintenance-replacement"
    profile["context_engine"] = worker["id"]
    profile["controls"] = [worker["id"]]
    profile["hooks"] = [worker["id"]]
    write(path, config)
    with agent(args.agent, path) as process:
        stored_delivery, = outbox().values()
        incompatible = root / "commit-only.mjs"
        peer = (AGENT / "adapters/peer.mjs").as_uri()
        consumer = json.dumps(stored_delivery["consumer"])
        incompatible.write_text(f"""
import {{ serve }} from {json.dumps(peer)};
await serve({{
  describe: () => ["context_engine", "context_commit"],
  "context.describe": () => ({{ consumer: {consumer} }}),
}});
""", encoding="utf-8")
        request(process, "install_worker", worker={
            "id": "commit-only", "program": args.node, "args": [str(incompatible)],
            "capabilities": ["context_engine", "context_commit"],
        })
        revision = request(process, "inspect")["revision"]
        error = request(process, "assemble", expected_revision=revision,
                        layout={**profile, "context_engine": "commit-only"}, error=True)
        assert "lacks pending maintenance support" in error and request(process, "inspect")["revision"] == revision
        before = events()
        assert request(process, "invoke_control", session="presentation", request=command) == {"text": "count:8"}
        assert not outbox() and events() == before
        assert maintenance() == [["applied", session_id, 6], ["applied", session_id, 8], ["duplicate", session_id, 8]]
        failed = follow(process, submit(process, "failed", "reject native projection"))
        assert failed["state"] == "failed" and "fixture rejected native projection" in failed["detail"]
        assert events()[-2:] == [["bootstrap", session_id, 8], ["assemble", session_id, 8]]
        assert request(process, "reset", session="presentation") == 1
        assert completed(process, "reset", "a new epoch") == "0 prior responses | a new epoch"
        wait_for(lambda: not json.loads(snapshot.read_text()).get("context_outbox"))
        new_session = events()[-1][1]
        assert new_session != session_id
        new_status = request(process, "invoke_control", session="presentation", request=action)
        lifecycle_file = root / "session-events"
        lifecycle = [json.loads(line) for line in lifecycle_file.read_text().splitlines()]
        old = {"old": session_id, "oldKey": status["result"]["session"], "count": 8}
        assert lifecycle == [
            ["before_reset", 0, 8, old],
            ["session_end", 1, 0, {**old, "next": new_session, "nextKey": new_status["result"]["session"]}],
        ], lifecycle
        assert events()[-3:] == [["bootstrap", new_session, 0], ["assemble", new_session, 0],
                                 ["committed", new_session, 2]]
        duplicate = {**worker, "id": "duplicate-controls"}
        request(process, "install_worker", worker=duplicate)
        revision = request(process, "inspect")["revision"]
        error = request(process, "assemble", expected_revision=revision,
                        layout={**profile, "controls": [worker["id"], duplicate["id"]]}, error=True)
        assert "duplicate control operation" in error, error
        assert request(process, "inspect")["revision"] == revision
        assert request(process, "invoke_control", session="presentation", request=command) == {"text": "count:2"}
        server.entered.clear()
        server.release.clear()
        active = request(process, "submit", session="busy", key="in-flight", input="interrupt")
        try:
            assert server.entered.wait(5)
            assert "session is busy" in request(process, "reset", session="busy", error=True)
        finally:
            server.release.set()
        assert follow(process, active)["state"] == "completed"
        before_completion = len(server.requests)
        for index in range(2):
            ticket = request(process, "submit", session="summary", key=f"completion-{index}",
                             input=f"check model completion {index}")
            result = follow(process, ticket)
            assert result["state"] == "completed", result
            wait_for(lambda: not outbox())
        completions = [row["messages"][-1]["content"] for row in server.requests[before_completion:]
                       if row.get("max_tokens") == 73]
        assert [item for item in completions if item != "unjoined completion"] == [
            "cancel completion", "completion input"] * 2, completions
        assert completions.count("unjoined completion") <= 1, completions
        request(process, "activate", profile="native")
        assert request(process, "list_controls") == []
        assert "unknown control operation" in request(
            process, "invoke_control", request=command, session="presentation", error=True)
        assert request(process, "reset", session="presentation") == 2
        assert [json.loads(line) for line in lifecycle_file.read_text().splitlines()] == lifecycle
    print("PASS native SQLite transcript reads, pre-prompt projection and OpenClaw commitTurn retry")
    print("PASS OpenClaw context completion uses the Rust-bound provider, rejects overrides, and revokes borrowed access")
    print("PASS context-engine model observations share the worker without borrowing its active completion authority")
    print("PASS OpenClaw maintenance recovers under a replacement engine without redelivering the accepted append")
    print("PASS OpenClaw before_reset and session_end observe the Rust state transition and withdraw with the plugin")



def run_native_lossless(args, server, root):
    """Run the unmodified marketplace package through its normal OpenClaw registration."""
    root = root / "native-lossless"
    root.mkdir()
    openclaw = Path(args.openclaw_core).resolve().parents[2]
    package = args.lossless_root.resolve()
    assert json.loads((package / "package.json").read_text())["version"] == "1.3.0"
    database = root / "lossless.sqlite"
    marker = "The compiled conversation summary preserves the invoice totals and decisions."
    descriptor = root / "descriptor.json"
    write(descriptor, {
        "id": "lossless-claw", "root": str(package), "turnTools": True, "contextProjection": "lossless-claw",
        "delegateTools": ["lcm_describe", "lcm_expand", "lcm_grep"],
        "config": {"databasePath": str(database), "largeFilesDir": str(root / "large-files"),
                   "summaryModel": "test/fixture", "summaryProvider": "test", "enableSummaryThinking": False,
                   "freshTailCount": 2, "leafChunkTokens": 240, "contextThreshold": 0.85,
                   "delegationTimeoutMs": 20_000},
        "contextTranscript": {"directory": "transcript", "consumer": "lossless-claw", "maintain": True,
                              "complete": True, "compact": True},
    })
    config = build_config(root, server.server_port, args)
    config["model"].update(completion_provider="test", completion_reasoning_effort=True, prompt_token_budget=8000)
    config.setdefault("workers", []).append({
        "id": "lossless-claw", "program": args.node, "timeout_ms": 45_000,
        "args": [str(AGENT / "adapters/openclaw-package.mjs"), str(openclaw), str(descriptor)],
        "capabilities": ["tool", "turn_tools", "gateway_start", "gateway_stop", "before_session_reset", "session_end",
                         "context_engine", "context_commit", "context_maintain", "context_model_completion",
                         "context_compaction", "control", "tool_delegation"],
        "env": [["OPENCLAW_STATE_DIR", str(root / "openclaw-state")], ["HOME", str(root)],
                ["OPENCLAW_CONFIG_PATH", str(root / "openclaw.json")]],
    })
    config["profiles"]["lossless"] = {
        "driver": "rust", "tools": ["native-text-metrics", "lossless-claw"], "hooks": ["lossless-claw"],
        "controls": ["lossless-claw"], "context_engine": "lossless-claw",
    }
    if args.dsh_root:
        config["dsh"]["plugins"].append({"id": "feedback", "module": "@deepseek-ai/dsh-command-feedback",
                                         "capabilities": ["control"]})
        config["profiles"]["lossless-feedback"] = {
            **config["profiles"]["lossless"], "controls": ["lossless-claw", "feedback"],
        }
        config["profiles"]["lossless-dsh-loop"] = {**config["profiles"]["lossless"], "driver": "dsh-loop"}
        config["workers"][-1]["delegate_external_tools"] = [DSH_TOOL]
        profile = config["profiles"]["lossless-dsh-loop"]
        config["profiles"]["lossless-dsh-delegated"] = {
            **profile, "tools": [*profile["tools"], "dsh-workspace"], "hooks": [*profile["hooks"], "claude-code"],
        }
    path = root / "agent.json"
    write(path, config)
    ledger = root / "ledger" / "ledger-v1.json"

    def seed(process, session):
        marker = "Presentation-only marker." if session == "presentation" else "Overflow-only marker."
        for i in range(6):
            text = f"Invoice batch {i}. {marker} " + " ".join(
                f"Regional office {office} invoice {i * 17 + office} settled." for office in range(9))
            ticket = request(process, "submit", session=session, key=f"seed-{i}", input=text)
            result = follow(process, ticket)
            assert result["state"] == "completed", result

    server.lossless_summary = marker
    try:
        with agent(args.agent, path, dsh_home=root / "dsh-home") as process:
            seed(process, "presentation")
            seed(process, "recover-overflow")
            before = json.loads(ledger.read_text())["sessions"]["presentation"]["history"]
            request(process, "activate", profile="lossless")
            offset = len(server.requests)
            result = request(process, "compact", session="presentation", instructions="Preserve invoice totals.")
            assert result["ok"] and result["compacted"], result
            assert len(server.requests) > offset, "native compaction did not call the Rust provider"
            with sqlite3.connect(database) as connection:
                summaries = connection.execute("SELECT summary_id, content FROM summaries ORDER BY kind, summary_id").fetchall()
            server.lossless_summary_id = next((id for id, text in summaries if marker in text), None)
            assert server.lossless_summary_id, summaries
            assert json.loads(ledger.read_text())["sessions"]["presentation"]["history"] == before
            if args.dsh_root:
                worker_revision = request(process, "inspect")["components"]["lossless-claw"]
                request(process, "activate", profile="lossless-feedback")
                feedback = {"address": {"kind": "command", "name": "feedback"}, "args": "summary retained"}
                status = {"address": {"kind": "session_action", "plugin": "lossless-claw", "action": "lcm-control"},
                          "payload": {"operation": "status"}}
                addresses = [spec["address"] for spec in request(process, "list_controls")]
                assert feedback["address"] in addresses and status["address"] in addresses
                result = request(process, "invoke_control", session="presentation", request=feedback)
                assert result["result"]["kind"] == "success", result
                result = request(process, "invoke_control", session="presentation", request=status)
                assert result["ok"], result
                request(process, "activate", profile="lossless")
                assert request(process, "inspect")["components"]["lossless-claw"] == worker_revision
                assert "unknown control" in request(
                    process, "invoke_control", session="presentation", request=feedback, error=True)
                assert request(process, "invoke_control", session="presentation", request=status)["ok"]
                assert json.loads(ledger.read_text())["sessions"]["presentation"]["history"] == before
            offset = len(server.requests)
            completed(process, "read-summary", "What did we decide about the invoices?")
            inference, = [row for row in server.requests[offset:] if not row.get("max_tokens")]
            assert any(marker in row.get("content", "") for row in inference["messages"]), inference
            assert "lcm_grep" in {tool["function"]["name"] for tool in inference["tools"]}
            search = json.loads(completed(process, "lcm-search", "Search compacted invoices."))
            assert not search["failed"] and "sum_" in search["data"] and "invoice totals" in search["data"], search
            profile = "lossless-dsh-loop" if args.dsh_root else "lossless"
            request(process, "activate", profile=profile)
            offset = len(server.requests)
            recalled = json.loads(completed(process, "delegate", "Recall original invoice details."))
            assert not recalled["failed"], recalled
            evidence = json.loads(recalled["data"])
            assert evidence.get("answer") == "Delegated recall read the source invoices.", (
                evidence, [[(row["role"], row.get("content", "")[:90]) for row in body["messages"][-4:]]
                           for body in server.requests[offset:]])
            assert server.lossless_summary_id in evidence["citedIds"], evidence
            child = [body for body in server.requests[offset:] if any(
                row["role"] == "user" and row["content"].startswith("You are an autonomous LCM retrieval navigator.")
                for row in body["messages"])]
            assert len(child) == 3 and child[-1]["messages"][-1]["role"] == "tool", child
            snapshot = json.loads(ledger.read_text())
            assert set(snapshot["sessions"]) == {"presentation", "recover-overflow"}
            denied = json.loads(completed(process, "delegate-deny", "Attempt an unauthorized delegated tool."))
            assert "outside its grant" in denied["data"], denied
            if args.dsh_root:
                worker_revision = request(process, "inspect")["components"]["lossless-claw"]
                request(process, "activate", profile="lossless-dsh-delegated")
                vetoed = json.loads(completed(process, "delegate-veto", DENY_DELEGATE_DSH))
                assert json.loads(vetoed["data"]).get("answer") == "Claude Code refused the DSH tool.", vetoed
                server.delegated_tool_ready = Event()
                server.delegated_tool_resume = Event()
                pending = submit(process, "delegate-in-flight", DELEGATE_DSH)
                try:
                    assert server.delegated_tool_ready.wait(timeout=6), "delegated model was not called"
                    request(process, "activate", profile="lossless-dsh-loop")
                    components = request(process, "inspect")["components"]
                    assert components.get("lossless-claw") == worker_revision
                    assert not {"dsh-workspace", "claude-code"} & components.keys()
                finally:
                    server.delegated_tool_resume.set()
                settled = follow(process, pending)
                assert settled["state"] == "completed", settled
                result = json.loads(settled["detail"])
                assert json.loads(result["data"]).get("answer") == "Claude Code checked the DSH tool result.", result
                assert not any("Claude result hook" in row.get("content", "")
                               for row in server.requests[-1]["messages"])
                withdrawn = json.loads(completed(process, "delegate-withdraw", WITHDRAW_DELEGATE_DSH))
                assert "outside its grant" in withdrawn["data"], withdrawn
            with sqlite3.connect(database) as connection:
                active = connection.execute("SELECT COUNT(*) FROM lcm_expansion_grants WHERE revoked = 0").fetchone()
                bindings = connection.execute("SELECT COUNT(*) FROM lcm_expansion_grant_bindings").fetchone()
                assert active == bindings == (0,), (active, bindings)
            offset = len(server.requests)
            ticket = request(process, "submit", session="recover-overflow", key="retry",
                             input="Run metrics then recover the prompt.")
            recovered = follow(process, ticket)
            assert recovered["state"] == "completed", recovered
            metrics = json.loads(recovered["detail"])
            assert not metrics["failed"] and metrics["data"]["words"] == 6, metrics
            attempts = [row for row in server.requests[offset:] if not row.get("max_tokens")]
            assert len(attempts) == 3, attempts
            rejected, retried = ([row for row in attempt["messages"]
                                  if not row.get("content", "").startswith("Context supplied by Agent hooks")]
                                 for attempt in attempts[1:])
            assert rejected[-1]["role"] == "tool"
            assert rejected[-3:] == retried[-3:]
            assert all(marker not in row.get("content", "") for row in rejected)
            assert any(marker in row.get("content", "") for row in retried)
            recovered_history = json.loads(ledger.read_text())["sessions"]["recover-overflow"]["history"]
            assert [row["kind"] for row in recovered_history[-4:]] == ["user", "calls", "tool_result", "assistant"]
            assert len(recovered_history[-3]["value"]) == 1
            assert recovered_history[-3]["value"][0]["id"] == recovered_history[-2]["value"]["id"]
            request(process, "activate", profile="native")
            error = request(process, "compact", session="presentation", error=True)
            assert "without an assembled engine" in error, error
            completed(process, "read-full", "Read the original retained conversation.")
            assert "Invoice batch 0." in server.requests[-1]["messages"][0]["content"]
            assert marker not in json.dumps(server.requests[-1]["messages"])
    finally:
        server.lossless_summary = ""
    print("PASS published Lossless Claw compacts with the Rust model, changes the prompt and preserves the Rust transcript")
    print("PASS published Lossless Claw recovers provider context overflow without replaying the completed tool")
    print("PASS published Lossless Claw delegates raw evidence retrieval to an isolated Rust-owned run")
    if args.dsh_root:
        print("PASS stock DSH feedback and published Lossless Claw operate on one Rust session and withdraw independently")
        print("PASS published Lossless Claw delegates a DSH tool via Claude Code hooks and sees live withdrawal")

def run_turn_scoped_tools(args, server, root):
    root = root / "openclaw-turn-tools"
    package = root / "package"
    package.mkdir(parents=True)
    openclaw = Path(args.openclaw_core).resolve().parents[2]
    write(package / "package.json", {"name": "turn-tools", "version": "1.0.0", "type": "module",
                                     "openclaw": {"extensions": ["./index.js"]}})
    write(package / "openclaw.plugin.json", {"id": "turn-tools",
          "contracts": {"tools": ["scoped_counter", "scoped_workspace"]},
          "configSchema": {"type": "object", "additionalProperties": False}})
    (package / "index.js").write_text("""
import { appendFileSync } from "node:fs";

export default { id: "turn-tools", register(api) {
  api.on("before_tool_call", (event, ctx) => {
    const { agentId, sessionId, sessionKey, runId } = ctx;
    if (event.runId !== runId) throw new Error("inconsistent OpenClaw hook run id");
    appendFileSync(process.env.AIOS_NATIVE_TOOL_EVENTS + ".hooks",
      JSON.stringify({ agentId, sessionId, sessionKey, runId }) + "\\n");
  });
  api.registerTool(ctx => {
    const { agentId, sessionId, sessionKey, runId } = ctx;
    appendFileSync(process.env.AIOS_NATIVE_TOOL_EVENTS, JSON.stringify({sessionKey, runId}) + "\\n");
    let calls = 0;
    return { name: "scoped_counter", description: "Count calls to this tool in the active turn",
      parameters: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
      async execute(_id, {text}) {
        const result = { agentId, sessionId, sessionKey, runId, text, calls: ++calls };
        return {content: [{type: "text", text: JSON.stringify(result)}]};
      },
    };
  }, {name: "scoped_counter"});
  api.registerTool(ctx => ctx.workspaceDir, {name: "scoped_workspace", optional: true});
} };
""", encoding="utf-8")
    config = build_config(root, server.server_port, args)
    events = root / "factories.jsonl"
    for name, extra in [("scoped", {}), ("requires-workspace", {"optionalTools": ["scoped_workspace"]})]:
        descriptor = root / f"{name}.json"
        write(descriptor, {"id": "turn-tools", "root": package.name, "turnTools": True, **extra})
        config.setdefault("workers", []).append({
            "id": name, "program": args.node, "capabilities": ["tool", "turn_tools", "before_tool"],
            "args": [str(AGENT / "adapters/openclaw-package.mjs"), str(openclaw), str(descriptor)],
            "env": [["AIOS_NATIVE_TOOL_EVENTS", str(events)], ["HOME", str(root)],
                    ["OPENCLAW_STATE_DIR", str(root / "openclaw-state")]],
        })
        config["profiles"][name] = {"driver": "rust", "tools": [name], "hooks": [name]}
    if args.dsh_root:
        config["profiles"]["scoped-dsh"] = {**config["profiles"]["scoped"], "driver": "dsh-loop"}
    path = root / "agent.json"
    write(path, config)

    def run_tool(process, session, key, prompt="scope once"):
        state = follow(process, request(process, "submit", session=session, key=key, input=prompt))
        assert state["state"] == "completed", state
        outcome = json.loads(state["detail"])
        assert not outcome["failed"], outcome
        return json.loads(outcome["data"])

    with agent(args.agent, path) as process:
        request(process, "activate", profile="scoped")
        assert not events.exists(), "tool factory ran during assembly"
        first = run_tool(process, "first", "twice", "scope twice")
        next_turn = run_tool(process, "first", "next")
        separate = run_tool(process, "second", "next")
        calls = [first, first, next_turn, separate]
        assert first["calls"] == 2 and first["sessionKey"].startswith(f'agent:{first["agentId"]}:aios:'), first
        assert first["agentId"] == next_turn["agentId"] == separate["agentId"]
        assert next_turn["calls"] == separate["calls"] == 1
        assert first["sessionKey"] == next_turn["sessionKey"] != separate["sessionKey"]
        assert first["sessionId"] == next_turn["sessionId"] != separate["sessionId"]
        assert len({first["runId"], next_turn["runId"], separate["runId"]}) == 3
        if args.dsh_root:
            request(process, "activate", profile="scoped-dsh")
            mixed = run_tool(process, "first", "dsh-loop")
            assert mixed["sessionKey"] == first["sessionKey"] and mixed["calls"] == 1, mixed
            calls.append(mixed)
        request(process, "reset", session="first")
        after_reset = run_tool(process, "first", "next")
        assert after_reset["sessionKey"] != first["sessionKey"]
        calls.append(after_reset)
        hook_events = [json.loads(line) for line in events.with_suffix(".jsonl.hooks").read_text().splitlines()]
        assert hook_events == [{key: call[key] for key in ("agentId", "sessionId", "sessionKey", "runId")}
                               for call in calls], hook_events
        constructed = [json.loads(line) for line in events.read_text().splitlines()]
        assert len(constructed) == len({row["runId"] for row in constructed}) == 4 + bool(args.dsh_root)

        request(process, "activate", profile="requires-workspace")
        failed = follow(process, request(process, "submit", session="second", key="workspace", input="scope once"))
        assert failed["state"] == "failed" and "unsupported OpenClaw turn tool context workspaceDir" in failed["detail"], failed
        request(process, "activate", profile="native")
        offset = len(server.requests)
        completed(process, "removed", "plain text")
        assert all(tool["function"]["name"] != "scoped_counter" for tool in server.requests[offset]["tools"])
    print("PASS OpenClaw tools and Hooks share the Rust turn identity across session resets and Loop replacements")


def run_independent_requests(args, server, root):
    # Exercise the real command host. The first HTTP request stays blocked
    # until a different caller has received a tool result through the same loop.
    directory = root / "independent-requests"
    directory.mkdir()
    config = directory / "agent.json"
    native = argparse.Namespace(dsh_root=None)
    write(config, build_config(directory, server.server_port, native))
    server.entered = Event()
    server.release = Event()
    with agent(args.agent, config) as process:
        try:
            first = request(process, "submit", session="first", key="slow", input="interrupt")
            assert server.entered.wait(timeout=5)
            second = request(process, "submit", session="second", key="fast", input="metrics")
            result = follow(process, second)
            assert result["state"] == "completed", result
            assert json.loads(result["detail"])["data"] == {"characters": 8, "words": 2}
            assert request(process, "follow", ticket=first)["state"] == "pending"
        finally:
            server.release.set()
        assert follow(process, first)["state"] == "completed"
    print("PASS independent native service calls overlap while one HTTP response is pending")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--agent", required=True, type=Path)
    parser.add_argument("--node", default=os.environ.get("AIOS_NODE"))
    parser.add_argument("--dsh-root", default=os.environ.get("AIOS_DSH_ROOT"))
    parser.add_argument("--openclaw-core", default=os.environ.get("AIOS_OPENCLAW_CORE"))
    parser.add_argument("--clawhub-echo-root", type=Path)
    parser.add_argument("--lossless-root", type=Path)
    args = parser.parse_args()
    if (args.dsh_root or args.lossless_root) and not all([args.node, args.openclaw_core]):
        parser.error("mixed verification requires Node and the pinned OpenClaw core")
    with TemporaryDirectory(prefix="aios-agent-probe-") as directory:
        with ThreadingHTTPServer(("127.0.0.1", 0), ChatFixture) as server:
            server.requests = []
            server.entered = Event()
            server.release = Event()
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                run(args, server, Path(directory))
                run_model_assembly(args, server, Path(directory))
                run_runtime_assembly(args, server, Path(directory))
                if args.dsh_root:
                    run_dsh_commands(args, server, Path(directory))
                    run_dsh_turn_events(args, server, Path(directory))
                    run_dsh_live_checkpoint(args, server, Path(directory))
                    run_dsh_session_archive(args, server, Path(directory))
                    run_dsh_compaction(args, server, Path(directory))
                    run_dsh_overflow(args, server, Path(directory))
                    run_dsh_pressure(args, server, Path(directory))
                    run_dsh_model_switch(args, server, Path(directory))
                    run_session_workspace(args, server, Path(directory))
                    run_dsh_workflow(args, server, Path(directory))
                    run_dsh_background(args, server, Path(directory))
                    run_live_steering(args, server, Path(directory))
                if args.openclaw_core and args.node:
                    run_openclaw_package(args, server, Path(directory))
                    run_openclaw_terminal(args, server, Path(directory))
                    run_context_engine(args, server, Path(directory))
                    run_openclaw_transcript(args, server, Path(directory))
                    run_turn_scoped_tools(args, server, Path(directory))
                    if args.lossless_root:
                        run_native_lossless(args, server, Path(directory))
                if args.node:
                    run_context_commit(args, server, Path(directory))
                run_independent_requests(args, server, Path(directory))
            finally:
                server.release.set()
                server.shutdown()
                thread.join()


if __name__ == "__main__":
    main()
