import { serve } from "../adapters/peer.mjs";

await serve({
  describe: () => ["tool", "around_tool"],
  "tool.list": () => [{ name: "echo", description: "Echo", input_schema: { type: "object" } }],
  "tool.execute": ({ arguments: args }) => ({ failed: false, data: args.text }),
  "hook.around_tool": async (_args, host) => {
    const result = await host("hook.next", null);
    return { ...result, data: "same-worker:" + result.data };
  },
});
