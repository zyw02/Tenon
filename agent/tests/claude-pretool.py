"""A Claude Code command hook using its native stdin/stdout shape."""
import json
import sys

request = json.load(sys.stdin)
assert request["hook_event_name"] == "PreToolUse"
assert request["session_id"] and request["tool_use_id"]
text = request["tool_input"]["text"]
if text == "claude-deny":
    print("Claude Code veto", file=sys.stderr)
    sys.exit(2)
if text == "claude-ask":
    decision = {"permissionDecision": "ask", "permissionDecisionReason": "requires human review"}
elif text == "rewrite":
    decision = {"updatedInput": {"text": "claude rewrite"}}
else:
    decision = {}
print(json.dumps({"hookSpecificOutput": {"hookEventName": "PreToolUse", **decision}}))
