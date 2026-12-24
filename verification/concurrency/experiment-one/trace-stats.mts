// DSH-native equivalent of instance_check::StatsTool, loaded without a Rust SDK.
import { readFileSync, writeFileSync } from "node:fs";
import type { Context } from "@deepseek-ai/cordis";
import type {} from "@deepseek-ai/dsh-tools";

type Job = { steps: { calls: { failed: boolean }[] }[] };
export const name = "trace-stats";
export const inject = ["tools"];

export function apply(ctx: Context, config: { input: string; records: string; count: number }) {
  const input = readFileSync(config.input, "utf8");
  const stamps = new BigInt64Array(2 * config.count);
  // Emit the independent execution record at unload, outside the timed batch.
  ctx.effect(() => () => {
    writeFileSync(config.records, JSON.stringify(Array.from(stamps, String)), { flag: "wx" });
  });
  ctx.tools.register({
    name: "trace_stats",
    description: "Read the archived JSON workload and count steps, tools and failed calls.",
    parameters: { type: "object", properties: { request: { type: "integer" } }, required: ["request"] },
    output: { schema: {}, render: (_args, value) => [{ type: "text", text: JSON.stringify(value) }] },
    async execute(args, exec) {
      exec.signal.throwIfAborted();
      const { request } = args as { request: number };
      const i = request * 2;
      if (i < 0 || i >= stamps.length || stamps[i] !== 0n) throw new Error("invalid or duplicate request");
      stamps[i] = process.hrtime.bigint();
      const jobs: Job[] = JSON.parse(input);
      let steps = 0, tools = 0, failed = 0;
      for (const job of jobs) {
        steps += job.steps.length;
        for (const step of job.steps) {
          tools += step.calls.length;
          for (const call of step.calls) if (call.failed) failed++;
        }
      }
      stamps[i + 1] = process.hrtime.bigint();
      return { request, tasks: jobs.length, steps, tools, failed };
    },
  });
}
