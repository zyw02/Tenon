import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import { resolve } from "node:path";
import { serve } from "./peer.mjs";

const require = createRequire(resolve(process.argv[2], "package.json"));
const { Context } = require("@deepseek-ai/cordis");
const plugin = await import(pathToFileURL(resolve(process.argv[3])));
const ctx = new Context();
const instance = await ctx.plugin(plugin);
// DeepSeek Cordis 4.1 FiberState.ACTIVE. Its const enum is erased in JS.
const ACTIVE = 2;
if (instance.state !== ACTIVE) throw new Error("DSH plug-in did not activate; check required native services");

const unsupported = decision => {
  throw new Error("unsupported DSH decision " + decision?.kind);
};
const execution = (call, signal) => ({ id: call.id, toolCallId: call.id, name: call.name,
  args: call.arguments, input: call.arguments, signal });
const native = outcome => ({ isError: outcome.failed, value: outcome.data,
  content: [{ type: "text", text: typeof outcome.data === "string" ? outcome.data : JSON.stringify(outcome.data) }] });
const normalized = result => ({ failed: result.isError,
  data: Object.hasOwn(result, "value") ? result.value : result.content });

const methods = {
  describe: () => ["before_tool", "around_tool", "after_tool"],
  "hook.before_tool": async ({ call }, _host, { signal }) => {
    const decision = await ctx.waterfall("tools/pre-execute", execution(call, signal), () => ({ kind: "allow" }));
    if (decision?.kind === "allow") return { kind: "pass" };
    if (decision?.kind === "deny") return { kind: "deny", value: decision.reason };
    if (decision?.kind === "cancel") return { kind: "cancel" };
    if (decision?.kind === "ask") return { kind: "ask", value: {
      reason: decision.reason ?? "DSH requested approval", replacement: null,
    } };
    return unsupported(decision);
  },
  "hook.around_tool": async ({ call }, host, { signal }) => {
    const exec = execution(call, signal);
    const result = await ctx.waterfall("tools/execute", exec, async () => {
      if (signal !== exec.signal) throw new Error("DSH signal replacement requires cancellation forwarding");
      signal.throwIfAborted();
      return native(await host("hook.next", null));
    });
    return normalized(result);
  },
  "hook.after_tool": async ({ call, outcome }, _host, { signal }) => {
    const decision = await ctx.waterfall("tools/post-execute", execution(call, signal), native(outcome), () => ({ kind: "accept" }));
    if (decision?.additionalContexts?.length) throw new Error("DSH context contributions require an explicit context binding");
    if (decision?.kind === "accept") {
      if (Object.hasOwn(decision, "value")) return { failed: outcome.failed, data: decision.value };
      if (Object.hasOwn(decision, "content")) return { failed: outcome.failed, data: decision.content };
      return null;
    }
    if (decision?.kind === "block") return { failed: true, data: decision.feedback };
    return unsupported(decision);
  },
};
await serve(methods, () => instance.dispose(), [], { multiplex: true });
