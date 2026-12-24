// Connect one configured OpenClaw AgentTool factory to the AIOS tool slots.
import { pathToFileURL } from "node:url";
import { serve } from "./peer.mjs";

const [, , modulePath, factory, configJson, metadataJson] = process.argv;
const { timeoutMs, cancellable = false } = JSON.parse(metadataJson ?? "{}");
const module = await import(pathToFileURL(modulePath));
const tool = await module[factory](JSON.parse(configJson));
if (!tool?.name || !tool.parameters || typeof tool.execute !== "function") {
  throw new Error("invalid OpenClaw AgentTool");
}
if (timeoutMs !== undefined && (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0 || !cancellable)) {
  throw new Error("an OpenClaw tool deadline requires a positive timeout and cooperative cancellation");
}

function resultData(result) {
  const content = result.content ?? [];
  return content.length === 1 && content[0].type === "text" ? content[0].text : content;
}

await serve({
  describe: () => cancellable ? ["tool", "cancellable_tool"] : ["tool"],
  "tool.list": () => [{
    name: tool.name, description: tool.description, input_schema: tool.parameters, timeout_ms: timeoutMs, cooperative_cancel: cancellable,
  }],
  "tool.execute": async (call, _host, { signal }) => {
    if (call.name !== tool.name) throw new Error("unknown OpenClaw tool " + call.name);
    try {
      const result = await tool.execute(call.id, call.arguments, signal);
      const status = result.details?.status;
      if (status === "running") throw new Error("OpenClaw returned a running tool without confirmed settlement");
      const code = status === "cancelled" ? "TOOL_CANCELLED" : undefined;
      return { data: resultData(result), failed: Boolean(code || result.isError || status === "failed"), code };
    } catch (error) {
      // Opt in only for handlers whose returned promise settles after cancellation
      // has quiesced. A timeout of the carrier itself is reported as a transport error.
      if (cancellable && signal.aborted && error.name === "AbortError") {
        return { data: error.message, failed: true, code: "TOOL_CANCELLED" };
      }
      throw error;
    }
  },
});
