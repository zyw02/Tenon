import { serve } from "../adapters/peer.mjs";

await serve({
  describe: () => ["tool", "turn_tools", "tool_delegation"],
  "tool.names": () => ["echo"],
  "delegate.describe": () => ["echo"],
  "tool.prepare": () => [{ name: "echo", description: "Echo", input_schema: { type: "object" } }],
  "tool.release": () => null,
  "tool.execute_turn": async ({ call }, host) => {
    const target = { session_key: "conversation" };
    const { runId } = await host("delegate.run", { ...target, message: call.arguments.text });
    const report = await host("delegate.wait", { run_id: runId });
    if (report.status !== "ok") throw new Error(JSON.stringify(report));
    const { messages } = await host("delegate.messages", target);
    await host("delegate.delete", target);
    return { failed: false, data: messages.at(-1).value };
  },
  "tool.execute_delegated": ({ call }) => ({ failed: false, data: "child executed:" + call.arguments.text }),
});
