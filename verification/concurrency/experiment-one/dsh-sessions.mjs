// One real DSH runtime and one shared read implementation. Both the native
// driver and the AIOS adapter call the same run() on already open sessions.
import { createRequire } from "node:module";
import { join } from "node:path";
import { writeFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";
import { serve } from "../../../agent/adapters/peer.mjs";
import { isMix, mixed, late, offset } from "./native-mix.mjs";

const [, , root, file, count, mode, output, sourceMode] = process.argv;
const n = Number(count);
const require = createRequire(join(root, "package.json"));
const load = id => require("@deepseek-ai/dsh-" + id);
const { Context } = require("@deepseek-ai/cordis");
const { LlmAdapter, createUserMessage } = load("llm");
const { mountAgentLoopTestDependencies, mountAgentLoopTestHarness } = load("agent-loop-testkit");
const ctx = new Context();
const now = () => Number(process.hrtime.bigint());
const text = text => ({ type: "text", text });
const answer = id => "trace-line-" + String(id).padStart(5, "0");
const sessions = [], requests = new Uint8Array(n), steps = new Uint8Array(n);
const sequence = new Float64Array(n * 4);
const start = now();
await mountAgentLoopTestDependencies(ctx, { workingDirectory: true });
for (const [plugin, config] of [
  ["tool-fs", { read: true, readImage: false, edit: false, write: false, applyPatch: false }],
  ["tool-call-timeout-policy", {}],
]) {
  const fiber = await ctx.plugin(load(plugin), config);
  if (fiber.state !== 2) throw new Error("inactive DSH plugin: " + plugin);
}
if (ctx.tools.getAll().map(tool => tool.name).join(",") !== "read") throw new Error("unexpected tool registry");

// Only inference is deterministic. The second reply must come from the actual
// tool result for this session; a wrong line or a lost call must fail the run.
ctx.llm.registerAdapter(["fixture"], new class extends LlmAdapter {
  async *stream({ messages, tools }) {
    const input = messages.find(m => m.role === "user" && m.source?.kind === "user");
    const id = Number(input?.content[0].text);
    if (!Number.isSafeInteger(id) || id < 0 || id >= n) throw new Error("bad request");
    const result = messages.filter(m => m.role === "tool");
    const step = ++steps[id];
    if (step === 1 && !result.length) {
      if (!tools?.some(t => t.name === "read")) throw new Error("read not available to model");
      const block = { type: "tool-call", id: "r-" + id, name: "read",
        arguments: JSON.stringify({ file_path: file, offset: id + 1, limit: 1 }) };
      yield { type: "block-start", index: 0, blockType: block.type };
      yield { type: "tool-call-delta", index: 0, id: block.id, name: block.name, argumentsDelta: block.arguments };
      yield { type: "block-end", index: 0, block };
      sequence[4 * id + 1] = now();
      yield { type: "finish", reason: { kind: "tool-calls" } };
      return;
    }
    sequence[4 * id + 2] = now();
    const line = result[0]?.content[0]?.text?.split("\n").find(v => v.startsWith((id + 1) + ": "));
    const reply = line?.slice(line.indexOf(": ") + 2);
    if (step !== 2 || result.length !== 1 || result[0].toolCallId !== "r-" + id || reply !== answer(id))
      throw new Error("invalid read result for " + id);
    yield { type: "block-start", index: 0, blockType: "text" };
    yield { type: "text-delta", index: 0, text: reply };
    yield { type: "block-end", index: 0, block: text(reply) };
    yield { type: "finish", reason: { kind: "stop" } };
  }
}());
const policy = mode === "worker" ? sourceMode : mode;
let channel;
const controlEntry = ["rustEntry4", "rustBoth4", "rust16Read4"].includes(policy);
if (policy?.startsWith("rust")) {
  const { nativeChannel, nativeToolGate } = await import("../../../agent/adapters/dsh-admission.mjs");
  channel = nativeChannel(process.stdin, process.stdout);
  if (policy !== "rustEntry4" && !isMix(policy)) {
    const gate = await ctx.plugin(nativeToolGate(channel, [["read", "files"]]));
    if (gate.state !== 2) throw new Error("native admission plugin failed");
  }
}
const observer = channel || isMix(policy) || ["stock", "step4", "perSource4", "shared4", "hook4", "flows4", "flowsOpen"].includes(policy)
  ? await (await import("./dsh-origins.mjs")).origins(ctx, load, n, policy, now)
  : null;
const harness = observer ?? await mountAgentLoopTestHarness(ctx);
for (let i = 0; i < n; ++i) {
  sessions.push(await harness.create("s-" + i, { provider: "fixture", model: "fixed" }));
}
const ready = now();
async function run(id) {
  if (!Number.isInteger(id) || !sessions[id] || ++requests[id] !== 1) throw new Error("duplicate session");
  const agent = sessions[id];
  sequence[4 * id] = now();
  agent.followup(createUserMessage({ content: [text(String(id))], source: { kind: "user" } }));
  await agent.whenIdle();
  const events = agent.session.snapshotEvents();
  const count = type => events.filter(e => e.type === type).length;
  const reply = agent.session.deriveMessages().at(-1)?.content[0]?.text;
  if (agent.session.id !== "s-" + id || steps[id] !== 2 || count("step/end") !== 2
      || count("tool/call") !== 1 || count("tool/result") !== 1 || count("turn/end") !== 1
      || events.at(-1)?.data?.reason?.kind !== "completed" || reply !== answer(id)) {
    throw new Error("failed session " + id + " " + JSON.stringify(events.at(-1)).slice(0, 220));
  }
  sequence[4 * id + 3] = now();
  return { request: id, answer: reply };
}
const close = async () => {
  writeFileSync(output + ".dsh", JSON.stringify({ setup_ns: ready - start, requests: [...requests],
    steps: [...steps], sequence: [...sequence], origins: observer?.record() }), { flag: "wx" });
  await ctx.fiber.dispose();
};
if (mode === "worker") {
  // The outer endpoint exposes a request/reply service; DSH owns the loop,
  // sessions, model adapter and tool. No read implementation lives in Rust.
  await serve({
    describe: () => ["tool"],
    "tool.list": () => [{name:"run_session",description:"Run one DSH session",input_schema:{}}],
    "tool.execute": async ({ name, arguments: args }) => {
      if (name !== "run_session") throw new Error("bad operation");
      return { failed: false, data: await run(args.request) };
    },
  }, close, [], { multiplex: true });
} else {
  // No transport, Rust host or external model in the direct control group.
  const width = mode === "native" || observer ? n : Math.min(n, Number(mode));
  if (!Number.isInteger(width) || width < 1) throw new Error("bad direct width");
  const rows = Array.from({ length: n }, (_, i) => ({ i }));
  console.log("READY", process.pid, 0);
  await sleep(200);
  const before = process.cpuUsage();
  const at = now();
  let next = 0;
  if (isMix(mode)) await mixed(mode, at, rows, run, channel, now);
  else await Promise.all(Array.from({ length: width }, async () => {
    for (;;) {
      const i = next++;
      if (i >= n) break;
      const reply = controlEntry
        ? await channel.run("entry", Buffer.byteLength(String(i)), () => run(i))
        : observer ? await observer.submit(i, run) : await run(i);
      rows[i].end = now();
      rows[i].valid = reply.request === i && reply.answer === answer(i);
    }
  }));
  const cpu = process.cpuUsage(before);
  const last = Math.max(...rows.map(row => row.end));
  if (channel) {
    console.log("COMPLETE");
    channel.close();
    process.stdin.unref();
  }
  writeFileSync(output, JSON.stringify({ at, last, n, rows, cpu_ns: (cpu.user + cpu.system) * 1000,
    late_count: isMix(mode) ? late : 0, late_ns: isMix(mode) ? offset : 0,
    child_cpu_ns: 0, hwm_kib: process.resourceUsage().maxRSS, correct: rows.filter(r => r.valid).length }), {flag:"wx"});
  await close();
}
