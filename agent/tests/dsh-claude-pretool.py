"""Exercise the Claude Code PreToolUse command wire format on a DSH tool."""
import json
import sys

request = json.load(sys.stdin)
assert request["hook_event_name"] == "PreToolUse"
assert request["tool_name"] == "load_workspace_dependencies"
assert request["tool_use_id"] and request["session_id"]
mode = request["tool_input"]["cc_probe"]
if mode == "deny":
    print("Claude Code vetoed DSH tool", file=sys.stderr)
    sys.exit(2)
assert mode == "rewrite"
print(json.dumps({"hookSpecificOutput": {"hookEventName": "PreToolUse", "updatedInput": {}}}))
