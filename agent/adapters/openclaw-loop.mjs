import { pathToFileURL } from "node:url";
import { serve } from "./peer.mjs";

const { runAgentLoop } = await import(pathToFileURL(process.argv[2]));
const model = {
  id: "aios", name: "AIOS", api: "aios", provider: "aios", input: ["text"],
  baseUrl: "", reasoning: false, contextWindow: 100000, maxTokens: 256,
  cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
};
const packet = (kind, value) => ({ kind, value });
const text = text => ({ type: "text", text });
const usage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
  cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } };
const stringify = value => typeof value === "string" ? value : JSON.stringify(value);

function assistant(content, stopReason) {
  return { role: "assistant", timestamp: Date.now(), api: model.api, model: model.id,
    provider: model.provider, usage, content, stopReason };
}

function toOpenClaw(message, index) {
  const value = message.value;
  switch (message.kind) {
    case "user": return { role: "user", content: [text(value)], timestamp: Date.now() };
    case "assistant": return assistant([text(value)], "stop");
    case "calls": return assistant(value.map(call => ({
      type: "toolCall", id: call.id, name: call.name, arguments: call.arguments,
    })), "toolUse");
    case "tool_result": return { role: "toolResult", toolCallId: value.id, toolName: "tool",
      content: [text(stringify(value.outcome.data))], isError: value.outcome.failed, timestamp: index };
    default: throw new Error("unsupported AIOS message " + message.kind);
  }
}

async function run(request, callHost, { signal }) {
  const steering = new WeakMap();
  const steeringMessage = feedback => {
    const row = { role: "user", content: [text(JSON.stringify(feedback))], timestamp: Date.now() };
    steering.set(row, feedback);
    return row;
  };
  const prior = request.messages.map((message, index) => message.kind === "steering"
    ? steeringMessage(message.value) : toOpenClaw(message, index));
  const input = prior.pop();
  if (input?.role !== "user") throw new Error("expected a user message at the end of the request");
  const executed = new Map();
  const tools = request.tools.map(tool => ({
    name: tool.name, label: tool.name, description: tool.description, parameters: tool.input_schema,
    execute: async (id, args) => {
      const outcome = await callHost("tool.execute", { id, name: tool.name, arguments: args });
      executed.set(id, outcome);
      if (outcome.failed) throw new Error(stringify(outcome.data));
      return { content: [text(stringify(outcome.data))], details: {} };
    },
  }));

  function fromOpenClaw(row) {
    const chunks = typeof row.content === "string" ? [text(row.content)] : row.content;
    const joined = chunks.filter(part => part.type === "text").map(part => part.text).join("");
    if (row.role === "user") {
      return steering.has(row) ? packet("steering", steering.get(row)) : packet("user", joined);
    }
    if (row.role === "toolResult") return packet("tool_result", {
      id: row.toolCallId,
      outcome: executed.get(row.toolCallId) ?? { failed: row.isError, data: joined },
    });
    if (row.role !== "assistant") throw new Error("unsupported OpenClaw role " + row.role);
    const calls = chunks.filter(part => part.type === "toolCall")
      .map(part => ({ id: part.id, name: part.name, arguments: part.arguments }));
    return calls.length ? packet("calls", calls) : packet("assistant", joined);
  }

  // Keep full AIOS argument/result shapes for prior tool messages on each model call.
  for (const message of request.messages) {
    if (message.kind === "tool_result") executed.set(message.value.id, message.value.outcome);
  }

  let requests = 0;
  let candidate;
  async function stream(_model, context) {
    signal.throwIfAborted();
    if (++requests > 16) throw new Error("OpenClaw Loop exceeded the proof request limit");
    const step = await callHost("model.infer", { messages: context.messages.map(fromOpenClaw),
      tools: request.tools });
    let message;
    candidate = step.kind === "answer" ? step.value : undefined;
    if (step.kind === "answer") {
      message = assistant([text(step.value)], "stop");
    } else if (step.kind === "calls" && step.value.length) {
      message = toOpenClaw(step);
    } else {
      throw new Error("unsupported model step");
    }
    return {
      async *[Symbol.asyncIterator]() { yield { type: "done", reason: message.stopReason, message }; },
      result: async () => message,
    };
  }

  const messages = await runAgentLoop([input], { systemPrompt: "", messages: prior, tools },
    {
      model, convertToLlm: rows => rows, toolExecution: "sequential",
      // The native runner checks follow-up input at its actual ending boundary.
      async getFollowUpMessages() {
        if (candidate === undefined) return [];
        const answer = candidate;
        candidate = undefined;
        const decision = await callHost("loop.before_finish", answer);
        if (decision.kind === "continue") return [steeringMessage(decision.value)];
        if (decision.kind === "continue_user") {
          return decision.value.map(value => toOpenClaw(packet("user", value)));
        }
        return [];
      },
    },
    () => {}, signal, stream);
  signal.throwIfAborted();
  const last = messages.at(-1);
  if (last?.role !== "assistant" || last.stopReason !== "stop") {
    throw new Error("OpenClaw did not complete a text response: " + (last?.errorMessage ?? last?.stopReason));
  }
  const appended = messages.slice(messages[0]?.role === "user" ? 1 : 0).map(fromOpenClaw);
  return { appended, answer: fromOpenClaw(last).value };
}
await serve({ describe: () => ["loop"], "loop.run": run }, undefined, [], { multiplex: true });
