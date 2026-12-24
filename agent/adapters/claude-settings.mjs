// A trusted, explicitly selected Claude Code settings file. Each advertised
// phase has a host action. Unsupported config is rejected during preparation.
import { runHook } from "./claude-exec.mjs";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { serve } from "./peer.mjs";

const [, , settingsPath, workspace] = process.argv;
const cwd = workspace && resolve(workspace);
const phases = new Map([
  ["UserPromptSubmit", "before_prompt"],
  ["PreToolUse", "before_tool"],
  ["PostToolUse", "after_tool"],
  ["PostToolUseFailure", "after_tool"],
  ["Stop", "before_finish"],
]);
async function loadGroups() {
  if (!cwd) throw new Error("a workspace binding is required for Claude Code hooks");
  const settings = JSON.parse(await readFile(settingsPath, "utf8"));
  const groups = new Map();

  for (const [event, configured] of Object.entries(settings.hooks ?? {})) {
    if (!phases.has(event)) throw new Error("unsupported Claude Code event " + event);
    if (!Array.isArray(configured)) throw new Error("invalid hook groups for " + event);
    groups.set(event, configured.map(group => {
      const matcher = group.matcher;
      if (typeof matcher !== "string" && matcher !== undefined) throw new Error("invalid hook matcher");
      if (["UserPromptSubmit", "Stop"].includes(event) && matcher && matcher !== "*") {
        throw new Error(event + " does not match a tool");
      }
      const pattern = matcher && matcher !== "*" ? new RegExp(matcher) : null;
      if (!Array.isArray(group.hooks) || group.hooks.length === 0) throw new Error("empty hook group");
      for (const hook of group.hooks) {
        if (hook.type !== "command" || typeof hook.command !== "string"
            || Object.keys(hook).some(key => !["type", "command", "timeout"].includes(key))
            || (hook.timeout !== undefined && !(Number.isSafeInteger(hook.timeout) && hook.timeout > 0))
            || hook.command.includes("CLAUDE_PLUGIN_ROOT")) {
          throw new Error("unsupported Claude Code hook handler configuration for " + event);
        }
      }
      return { pattern, hooks: group.hooks };
    }));
  }
  return groups;
}

const setup = await loadGroups().then(groups => ({ groups }), error => ({ error }));

function input(event, context, fields) {
  return {
    hook_event_name: event,
    session_id: JSON.stringify([context.agent, context.session, context.epoch]),
    cwd,
    ...fields,
  };
}

function validateOutput(result) {
  if (typeof result !== "object" || !result || Array.isArray(result)) {
    throw new Error("Claude Code hook output must be a JSON object");
  }
  const supported = ["continue", "decision", "reason", "hookSpecificOutput", "suppressOutput"];
  const unsupported = Object.keys(result).find(key => !supported.includes(key));
  if (unsupported) throw new Error("unsupported Claude Code hook output " + unsupported);
}

async function command(hook, payload, signal) {
  let stdout;
  try {
    // The same shell-form command from the settings runs only for an explicitly
    // trusted settings file. The captured tool payload is stdin, never shell text.
    ({ stdout } = await runHook("/bin/sh", ["-c", hook.command], {
      cwd, env: { PATH: "/usr/local/bin:/usr/bin:/bin", CLAUDE_PROJECT_DIR: cwd },
      timeout: (hook.timeout ?? 4) * 1000,
    }, JSON.stringify(payload) + "\n", signal));
  } catch (error) {
    if (error.code === 2) return { decision: "block", reason: error.stderr.trim() };
    throw error;
  }
  const response = stdout.trim();
  if (!response) return {};
  if (payload.hook_event_name === "UserPromptSubmit" && !response.startsWith("{")) {
    return { hookSpecificOutput: { additionalContext: response } };
  }
  const parsed = JSON.parse(response);
  validateOutput(parsed);
  return parsed;
}

async function run(event, context, fields, signal) {
  const results = [];
  for (const group of setup.groups.get(event) ?? []) {
    if (group.pattern && !group.pattern.test(fields.tool_name)) continue;
    for (const hook of group.hooks) {
      const result = await command(hook, input(event, context, fields), signal);
      const specific = result.hookSpecificOutput ?? {};
      if (specific.hookEventName && specific.hookEventName !== event) {
        throw new Error("unexpected Claude Code hook response event");
      }
      const common = ["hookEventName", "additionalContext"];
      const permitted = {
        UserPromptSubmit: common,
        PreToolUse: [...common, "permissionDecision", "permissionDecisionReason", "updatedInput"],
        PostToolUse: [...common, "updatedToolOutput", "updatedMCPToolOutput"],
        PostToolUseFailure: common,
        Stop: common,
      };
      if (!specific || Array.isArray(specific) || typeof specific !== "object"
          || Object.keys(specific).some(key => !permitted[event].includes(key))) {
        throw new Error("unsupported " + event + " hook effect");
      }
      if (specific.additionalContext !== undefined && typeof specific.additionalContext !== "string") {
        throw new Error("Claude Code additionalContext must be text");
      }
      if (result.decision !== undefined
          && !((event === "PreToolUse" && result.decision === "approve") || result.decision === "block")) {
        throw new Error("unsupported " + event + " decision");
      }
      results.push({ ...result, specific });
    }
  }
  return results;
}

const reason = (result, fallback) => result.specific.permissionDecisionReason || result.reason || fallback;
const fragments = results => results.flatMap(({ specific }) =>
  specific.additionalContext ? [specific.additionalContext] : []);
const cancelled = results => results.some(result => result.continue === false);
const toolFields = call => ({ tool_name: call.name, tool_input: call.arguments, tool_use_id: call.id });

function agree(results, get, label) {
  const changes = results.map(get).filter(value => value !== undefined);
  if (changes.some(value => !isDeepStrictEqual(value, changes[0]))) {
    throw new Error("conflicting Claude Code " + label);
  }
  return changes[0];
}

await serve({
  describe: () => {
    if (setup.error) throw setup.error;
    return [...new Set([...setup.groups.keys()].map(event => phases.get(event)))];
  },
  "hook.before_prompt": async ({ context, input }, _host, { signal }) => {
    const results = await run("UserPromptSubmit", context, { prompt: input }, signal);
    const block = results.find(result => result.decision === "block");
    return {
      context: fragments(results),
      deny: block && reason(block, "Claude Code hook blocked prompt"),
      cancel: cancelled(results),
    };
  },
  "hook.before_finish": async ({ context, answer, continued }, _host, { signal }) => {
    const results = await run("Stop", context, {
      stop_hook_active: continued, last_assistant_message: answer,
    }, signal);
    const feedback = results.flatMap(result => {
      const fragments = result.specific.additionalContext ? [result.specific.additionalContext] : [];
      if (result.decision === "block") fragments.unshift(reason(result, "Claude Code Stop hook requested continuation"));
      return fragments;
    });
    return { feedback, cancel: cancelled(results) };
  },
  "hook.before_tool": async ({ context, call }, _host, { signal }) => {
    const results = await run("PreToolUse", context, toolFields(call), signal);
    const decision = result => result.specific.permissionDecision
      ?? ({ block: "deny", approve: "allow" })[result.decision];
    if (results.some(result => ![undefined, "allow", "ask", "deny"].includes(decision(result)))) {
      throw new Error("unsupported Claude Code PreToolUse permission decision");
    }
    const deny = results.find(result => result.decision === "block" || decision(result) === "deny");
    const ask = results.filter(result => decision(result) === "ask");
    let gate;
    if (cancelled(results)) gate = { kind: "cancel" };
    else if (deny) gate = { kind: "deny", value: reason(deny, "Claude Code hook denied") };
    else {
      const replacement = agree(results, result => result.specific.updatedInput, "tool arguments");
      if (ask.length && replacement !== undefined
          && ask.some(result => !isDeepStrictEqual(result.specific.updatedInput, replacement))) {
        throw new Error("tool rewrite differs from the arguments the Claude Code hook asked to approve");
      }
      gate = ask.length ? { kind: "ask_frozen", value: {
        reason: ask.map(result => reason(result, "Claude Code hook requested approval")).join("\n"),
        replacement,
      } } : replacement === undefined ? { kind: "pass" } : { kind: "replace", value: replacement };
    }
    return { context: fragments(results), gate };
  },
  "hook.after_tool": async ({ context, call, outcome, observed, handler_called }, _host, { signal }) => {
    if (!handler_called) return null;
    const event = observed.failed ? "PostToolUseFailure" : "PostToolUse";
    const fields = observed.failed
      ? { error: typeof observed.data === "string" ? observed.data : JSON.stringify(observed.data),
          is_interrupt: observed.code === "TOOL_CANCELLED" }
      : { tool_response: observed.data };
    const results = await run(event, context, { ...toolFields(call), ...fields }, signal);
    const block = results.find(result => result.decision === "block");
    const next = agree(results, result => {
      if (Object.hasOwn(result.specific, "updatedToolOutput")) {
        return result.specific.updatedToolOutput;
      }
      if (Object.hasOwn(result.specific, "updatedMCPToolOutput")) {
        throw new Error("MCP-specific rewrite requires a negotiated MCP alias");
      }
    }, "tool outcomes");
    const replacement = block
      ? { failed: true, code: "HOOK_BLOCKED_RESULT", data: reason(block, "Claude Code hook blocked result") }
      : next === undefined ? null : { ...outcome, data: next };
    return { outcome: replacement, context: fragments(results), cancel: cancelled(results) };
  },
}, undefined, [], { multiplex: true });
