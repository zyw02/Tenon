import { activate, disposeAll } from "../../sdk/cordis/host.mjs";
// Use the official DSH Loop with a turn-local native session. Rust owns the
// admitted turn and canonical history. DSH tools and inference call back into it.
import { createRequire } from "node:module";
import { randomUUID } from "node:crypto";
import { statSync } from "node:fs";
import { isAbsolute, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { serve } from "./peer.mjs";

const require = createRequire(resolve(process.argv[2], "package.json"));
const load = name => import(pathToFileURL(require.resolve("@deepseek-ai/" + name)));
const { Context } = require("@deepseek-ai/cordis");
const { LlmAdapter, createUserMessage } = await load("dsh-llm");
const { default: AgentLoop } = await load("dsh-agent-loop");
// Follow the same API selection as the native DSH tool host. Never mix
// session services from two releases or synthesize an Agent Loop here.
const { default: Tools } = await load("dsh-tools");
const registryRoot = typeof Tools.prototype.setRoot === "function";
const plugins = await Promise.all([
  ...(registryRoot ? ["dsh-session-data-persisted", "dsh-session-store"] : ["dsh-session"]),
  "dsh-session-projection", "dsh-agent", "dsh-system-prompt",
  "dsh-tools", "dsh-llm", registryRoot ? "dsh-tool-registry-native" : "dsh-tool-executor-native",
].map(load));
const checkpointRoot = process.argv[3];
let checkpoint;
if (checkpointRoot !== undefined) {
  if (!isAbsolute(checkpointRoot) || process.argv.length !== 4) {
    throw new Error("DSH Loop checkpoint root must be an absolute directory path");
  }
  const existing = statSync(checkpointRoot, { throwIfNoEntry: false });
  if (existing && !existing.isDirectory()) throw new Error("DSH Loop checkpoint root is not a directory");
  checkpoint = await Promise.all(["dsh-session-persistence-jsonl", "dsh-session-checkpoint-policy"].map(load));
}

const packet = (kind, value) => ({ kind, value });
const text = text => ({ type: "text", text });
const presentation = value => [text(typeof value === "string" ? value : JSON.stringify(value))];

function project(messages, results, fragments = []) {
  const out = [];
  for (const message of messages) {
    const { role, content } = message;
    if (role === "system" && content.every(part => part.type === "text")) {
      for (const part of content) if (part.text) fragments.push({ source: "dsh-loop/system", text: part.text });
      continue;
    }
    if (role === "developer" && content.every(part => ["tool-addition", "tool-removal"].includes(part.type))) {
      continue;
    }
    if (role === "tool") {
      const outcome = results.get(message.toolCallId);
      if (!outcome) throw new Error("DSH tool result did not come through Rust");
      out.push(packet("tool_result", { id: message.toolCallId, outcome }));
      continue;
    }
    if (role === "assistant" && content.length && content.every(part => part.type === "tool-call")) {
      out.push(packet("calls", content.map(part => ({
        id: part.id, name: part.name, arguments: JSON.parse(part.arguments),
      }))));
      continue;
    }
    if (["user", "assistant"].includes(role) && content.every(part => part.type === "text")) {
      const value = content.map(part => part.text).join("");
      out.push(role === "user" && message.source?.kind === "aios-steering"
        ? packet("steering", JSON.parse(value)) : packet(role, value));
      continue;
    }
    throw new Error("DSH loop produced a message outside the negotiated text/tool profile: " + role);
  }
  return out;
}

async function run(request, host, { signal }) {
  const ctx = new Context();
  const fibers = [];
  const prior = request.messages.slice(0, -1);
  const input = request.messages.at(-1);
  if (input?.kind !== "user") throw new Error("expected a user prompt at the end of the request");
  const results = new Map();
  let handle;
  let calls = Promise.resolve();
  let steps = 0;
  let candidate;
  let dispatchFailure;
  try {
    for (const mod of plugins) fibers.push(await activate(ctx, mod.default ?? mod));
    if (checkpoint) {
      const [persistence, policy] = checkpoint;
      fibers.push(await activate(ctx, persistence, { root: checkpointRoot }));
      fibers.push(await activate(ctx, policy));
    }
    fibers.push(await activate(ctx, AgentLoop));
    fibers.push(await activate(ctx, {
      inject: ["llm", "tools"],
      apply(scope) {
        scope.on("agent/turn-stopping", async ({ agent }) => {
          if (candidate === undefined) return;
          const answer = candidate;
          candidate = undefined;
          const decision = await host("loop.before_finish", answer);
          if (decision.kind === "continue") {
            agent.steer(createUserMessage({
              content: [text(JSON.stringify(decision.value))], source: { kind: "aios-steering" },
            }));
          } else if (decision.kind === "continue_user") {
            for (const input of decision.value) {
              agent.steer(createUserMessage({ content: [text(input)], source: { kind: "user" } }));
            }
          }
        });
        scope.llm.registerAdapter(["aios"], new class extends LlmAdapter {
          async *stream(request_) {
            if (++steps > 16) throw new Error("DSH Loop exceeded the AIOS step limit");
            if (dispatchFailure) throw dispatchFailure;
            const context = [];
            const current = project(request_.messages, results, context);
            const step = await host("model.infer", {
              messages: [...prior, ...current], tools: request.tools, context,
            });
            candidate = step.kind === "answer" ? step.value : undefined;
            if (step.kind === "answer") {
              yield { type: "block-start", index: 0, blockType: "text" };
              yield { type: "text-delta", index: 0, text: step.value };
              yield { type: "block-end", index: 0, block: text(step.value) };
              yield { type: "finish", reason: { kind: "stop" } };
              return;
            }
            if (step.kind !== "calls" || !step.value.length) throw new Error("invalid AIOS model step");
            for (const [index, call] of step.value.entries()) {
              const block = { type: "tool-call", id: call.id, name: call.name, arguments: JSON.stringify(call.arguments) };
              yield { type: "block-start", index, blockType: block.type };
              yield { type: "tool-call-delta", index, id: block.id, name: block.name, argumentsDelta: block.arguments };
              yield { type: "block-end", index, block };
            }
            yield { type: "finish", reason: { kind: "tool-calls" } };
          }
        }());
        for (const tool of request.tools) {
          scope.tools.register({
            name: tool.name, description: tool.description, parameters: tool.input_schema,
            output: { schema: {}, render: (_args, value) => presentation(value) },
            async execute(args, execution) {
              const id = execution.callId;
              const result = calls.then(async () => {
                signal.throwIfAborted();
                if (results.has(id)) throw new Error("DSH tool call has a duplicated identifier");
                const outcome = await host("tool.execute", { id, name: tool.name, arguments: args }).catch(error => {
                  dispatchFailure = error;
                  throw error;
                });
                results.set(id, outcome);
                if (outcome.failed) throw new Error(presentation(outcome.data)[0].text);
                return outcome.data;
              });
              // DSH schedules tool siblings concurrently. The v1 Peer
              // allows one callback at once and Rust retains dispatch control.
              calls = result.catch(() => {});
              return result;
            },
          });
        }
      },
    }));
    const options = { agentOptions: { provider: "aios", model: "selected" } };
    // DSH 0.3 requires an ID even for a disposable, non-persisted session.
    // Do not add business identity to the channel protocol.
    if (registryRoot) options.sessionId = randomUUID();
    if (checkpoint) {
      const { agent, session, epoch, turn } = request.identity ?? {};
      if (typeof agent !== "string" || typeof session !== "string"
          || !Number.isSafeInteger(epoch) || !Number.isSafeInteger(turn)) {
        throw new Error("missing admitted Rust turn identity for a DSH checkpoint");
      }
      options.sessionId = JSON.stringify(["aios-dsh-turn", agent, session, epoch, turn]);
      options.signal = signal;
    }
    handle = await ctx.agents.create(options);
    const { agent } = handle;
    const cancel = () => agent.cancel({ kind: "user" }, { keepInbox: true });
    signal.throwIfAborted();
    signal.addEventListener("abort", cancel, { once: true });
    try {
      agent.followup(createUserMessage({ content: [text(input.value)], source: { kind: "user" } }));
      await agent.whenIdle();
    } finally {
      signal.removeEventListener("abort", cancel);
    }
    signal.throwIfAborted();
    const flushed = await ctx.sessions.flush(agent.session);
    if (checkpoint && !flushed) throw new Error("DSH checkpoint has no persistence listener");
    const terminal = agent.session.snapshotEvents().filter(event => event.type === "turn/end");
    if (terminal.length !== 1 || terminal[0].data.reason.kind !== "completed") {
      throw new Error("native DSH Loop failed: " + JSON.stringify(terminal.at(-1)?.data.reason));
    }
    const appended = project(agent.session.deriveMessages(), results);
    if (appended.shift()?.kind !== "user" || appended.at(-1)?.kind !== "assistant") {
      throw new Error("native DSH Loop did not produce a completed turn projection");
    }
    return { appended, answer: appended.at(-1).value };
  } finally {
    try {
      if (handle) await handle.dispose();
    } finally {
      await disposeAll(fibers);
    }
  }
}

// Each run owns its Context and callback chain. The optional shared
// checkpoint backend retains its original single-stream contract.
await serve({ describe: () => checkpoint ? ["loop", "loop_identity"] : ["loop"], "loop.run": run },
  undefined, [], { multiplex: !checkpoint });
