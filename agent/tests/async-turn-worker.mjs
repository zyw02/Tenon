// Real v1 worker used to test a single component that wraps its own tool,
// cancellation exchange, authority and same-lane reentry.
import { appendFileSync } from "node:fs";
import assert from "node:assert/strict";
import { serve } from "../adapters/peer.mjs";

const [, , log, role] = process.argv;
const record = (kind, id) => appendFileSync(log, JSON.stringify([kind, id]) + "\n");
const tool = ["tool", "cancellable_tool"];
const caps = {
  leaf: tool,
  settlement: ["turn_end"],
  freeze: ["before_tool"],
  rewrite: ["before_tool"],
  own: [...tool, "before_prompt", "before_finish", "observe", "before_model", "around_model",
    "before_tool", "guard_tool", "around_tool", "after_tool"],
};

await serve({
  describe: () => caps[role],
  "hook.turn_end": ({ identity, status }) => record("terminal:" + status.state, identity.session),
  "tool.list": () => [{
    name: "probe", description: "Echo a user marker", input_schema: { type: "object" },
    ...(role === "leaf" ? { timeout_ms: 250, cooperative_cancel: true } : {}),
  }],
  "tool.execute": async ({ arguments: args }, _host, { signal }) => {
    record("execute", args.marker);
    if (args.marker === "timeout" || args.marker === "abort") {
      if (!signal.aborted) await new Promise(resolve => signal.addEventListener("abort", resolve, { once: true }));
      record("aborted", args.marker);
      await new Promise(resolve => setTimeout(resolve, 40));
      record("stopped", args.marker);
    }
    return { data: args.marker, failed: false };
  },
  "hook.before_prompt": ({ input }) => {
    record("prompt", input);
    return input === "no-prompt" ? { deny: "prompt denied" } : { context: ["prompt:" + input] };
  },
  "hook.observe": ({ context, event }) => record(event.kind, context.session),
  "hook.before_model": ({ context, request }) => {
    assert(request.context.some(c => c.text === "prompt:" + context.session));
    if (context.session === "no-model") return { kind: "deny", value: "model denied" };
    return { kind: "pass" };
  },
  "hook.around_model": async ({ request }, host) => {
    const value = await host("hook.next", request);
    await assert.rejects(host("hook.next", request), /used twice/);
    return value;
  },
  "hook.before_tool": ({ call }) => {
    if (role === "freeze") return { kind: "ask_frozen", value: { reason: "approval" } };
    if (role === "rewrite") return { kind: "replace", value: { marker: "unapproved" } };
    return { gate: { kind: "pass" }, context: ["before:" + call.arguments.marker] };
  },
  "hook.guard_tool": ({ call }) => call.arguments.marker === "no-tool"
    ? { failed: true, data: "guard denied" } : null,
  "hook.around_tool": async (_request, host) => {
    await assert.rejects(host("tool.execute", {}), /outside the hook grant/);
    const result = await host("hook.next", null);
    await assert.rejects(host("hook.next", null), /used twice/);
    return result;
  },
  "hook.after_tool": ({ handler_called, outcome, observed }) => {
    assert.equal(handler_called, true);
    assert.deepEqual(observed, outcome);
    return { outcome: { data: "after:" + outcome.data, failed: false },
      context: ["result:" + outcome.data] };
  },
  "hook.before_finish": ({ context, continued }) => {
    record("finish", context.session);
    return !continued && context.session === "retry" ? { feedback: ["check again"] } : {};
  },
}, undefined, role === "settlement" ? ["hook.turn_end"] : [], { multiplex: true });
