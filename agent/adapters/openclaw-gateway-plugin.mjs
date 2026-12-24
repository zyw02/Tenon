import { randomUUID } from "node:crypto";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { registerGatewayLifecycle } from "./openclaw-gateway-lifecycle.mjs";

export default {
  id: "aios-cli",
  register(api) {
    api.registerCliBackend({
      id: "aios-cli", modelProvider: "aios-cli",
      config: { command: process.execPath, args: [process.env.AIOS_OPENCLAW_CLI_ADAPTER],
        sessionArgs: ["--backend", "{sessionId}"], systemPromptFileArg: "--system", systemPromptWhen: "always",
        sessionMode: "always", output: "json", input: "stdin", sessionIdFields: ["session_id"], serialize: true },
    });
    registerGatewayLifecycle(api);
    api.on("before_prompt_build", async (_event, ctx) => {
      if (!ctx.sessionId || !ctx.sessionKey || !ctx.runId) throw new Error("missing Gateway dispatch identity");
      const reference = randomUUID();
      const record = { session: ctx.sessionId + "/" + ctx.sessionKey, key: ctx.runId };
      await writeFile(join(process.env.AIOS_DISPATCH_DIRECTORY, reference), JSON.stringify(record),
        { flag: "wx", mode: 0o600 });
      return { appendSystemContext: "AIOS_DISPATCH " + reference };
    });
  },
};
