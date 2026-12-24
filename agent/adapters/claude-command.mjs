// Map explicitly configured PreToolUse command hooks. No shell expansion is implicit.
import { runHook } from "./claude-exec.mjs";
import { serve } from "./peer.mjs";

const [, , matcher, program, ...args] = process.argv;
const matches = new RegExp(matcher);
const methods = {
  describe: () => ["before_tool"],
  "hook.before_tool": async ({ context, call }, _host, { signal }) => {
    if (!matches.test(call.name)) return { kind: "pass" };
    const input = {
      hook_event_name: "PreToolUse", session_id: JSON.stringify([context.agent, context.session, context.epoch]),
      tool_name: call.name, tool_input: call.arguments, tool_use_id: call.id,
    };
    let stdout;
    try {
      ({ stdout } = await runHook(program, args, { timeout: 4000 }, JSON.stringify(input), signal));
    } catch (error) {
      if (error.code === 2) return { kind: "deny", value: error.stderr.trim() || "Claude Code hook denied" };
      throw error;
    }
    if (!stdout.trim()) return { kind: "pass" };
    const result = JSON.parse(stdout);
    if (result.continue === false) return { kind: "cancel" };
    const output = result.hookSpecificOutput ?? {};
    if (output.hookEventName && output.hookEventName !== "PreToolUse") {
      throw new Error("unexpected Claude Code hook response event");
    }
    if (output.additionalContext || result.systemMessage) {
      throw new Error("Claude Code context or UI output requires an explicit binding");
    }
    const decision = output.permissionDecision ?? { block: "deny", approve: "allow" }[result.decision];
    const reason = output.permissionDecisionReason ?? result.reason ?? "Claude Code hook";
    if (decision === "deny") return { kind: "deny", value: reason };
    if (decision === "ask") return { kind: "ask", value: { reason, replacement: output.updatedInput ?? null } };
    if (decision !== undefined && decision !== "allow") throw new Error("unsupported Claude Code decision");
    // An allow never lifts the AIOS host's own policy or a later deny.
    if (output.updatedInput !== undefined) return { kind: "replace", value: output.updatedInput };
    return { kind: "pass" };
  },
};
await serve(methods, undefined, [], { multiplex: true });
