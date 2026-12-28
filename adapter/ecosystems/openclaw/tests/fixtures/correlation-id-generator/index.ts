import { randomBytes } from "node:crypto";
import { definePluginEntry } from "openclaw/plugin-sdk/plugin-entry";

const pad = (n: number) => String(n).padStart(2, "0");

export default definePluginEntry({
  id: "correlation-id-generator",
  name: "Correlation ID Generator",
  register(api) {
    api.registerTool({
      name: "generate_correlation_id",
      description:
        "为当前排障任务生成唯一追踪 ID,格式 fault-{YYYYMMDD}-{HHmmss}-{4位随机hex}。排障流程第一步必须调用此工具。",
      parameters: { type: "object", additionalProperties: false, properties: {} },
      execute: async () => {
        const d = new Date();
        const datePart = `${d.getFullYear()}${pad(d.getMonth() + 1)}${pad(d.getDate())}`;
        const timePart = `${pad(d.getHours())}${pad(d.getMinutes())}${pad(d.getSeconds())}`;
        const hex = randomBytes(2).toString("hex"); // 4 位随机 hex
        const id = `fault-${datePart}-${timePart}-${hex}`;
        return {
          content: [{ type: "text", text: id }],
          details: { correlation_id: id },
        };
      },
    });
  },
});
