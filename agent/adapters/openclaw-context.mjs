import { isDeepStrictEqual } from "node:util";
import { openClawSessionIdentity } from "./openclaw-identity.mjs";
import { boundOpenClawCompletion } from "./openclaw-model-completion.mjs";
import { openClawTranscript } from "./openclaw-transcript.mjs";

const text = text => ({ type: "text", text });

export function nativeHistory(messages) {
  const tools = new Map();
  return messages.map(({ kind, value }, timestamp) => {
    switch (kind) {
      case "user": return { role: "user", content: [text(value)], timestamp };
      case "steering": return { role: "user", content: [text(JSON.stringify(value))], timestamp };
      case "assistant": return assistant([text(value)], timestamp, "stop");
      case "calls": return assistant(value.map(call => {
        tools.set(call.id, call.name);
        return { type: "toolCall", id: call.id, name: call.name, arguments: call.arguments };
      }), timestamp, "toolUse");
      case "tool_result": return { role: "toolResult", toolCallId: value.id, toolName: tools.get(value.id),
        content: [text(typeof value.outcome.data === "string" ? value.outcome.data : JSON.stringify(value.outcome.data))],
        isError: value.outcome.failed, timestamp };
      default: throw new Error("unsupported AIOS context-engine message " + kind);
    }
  });
}

function assistant(content, timestamp, stopReason) {
  return { role: "assistant", timestamp, content, stopReason, api: "aios", provider: "aios", model: "aios",
    usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } } };
}

function projectedMessage(row) {
  const content = typeof row.content === "string" ? [text(row.content)] : row.content;
  if (!Array.isArray(content)) throw new Error("invalid OpenClaw context message");
  if (row.role === "assistant" && content.length && content.every(part => part.type === "toolCall")) {
    return { kind: "calls", value: content.map(({ id, name, arguments: args }) => ({ id, name, arguments: args })) };
  }
  if (content.some(part => part.type !== "text")) throw new Error("unsupported OpenClaw context content");
  const value = content.map(part => part.text).join("");
  if (row.role === "user" || row.role === "assistant") return { kind: row.role, value };
  if (row.role === "toolResult") return { kind: "tool_result",
    value: { id: row.toolCallId, outcome: { failed: row.isError, data: value } } };
  throw new Error("unsupported OpenClaw context role " + row.role);
}

function project(assembled, native, history, currentLength = 0) {
  const strategy = assembled.contextProjection === undefined ? "per_turn" : assembled.contextProjection?.mode;
  if (!Array.isArray(assembled.messages) || !["per_turn", "thread_bootstrap"].includes(strategy)
      || (strategy === "thread_bootstrap" && (typeof assembled.contextProjection.epoch !== "string"
        || !assembled.contextProjection.epoch))
      || ![undefined, "assembled", "preassembly_may_overflow"].includes(assembled.promptAuthority)) {
    throw new Error("unsupported OpenClaw context projection strategy");
  }
  // Rust sends the returned prefix on every stateless model request. The
  // bootstrap epoch only governs reuse when a backend has a persistent thread.
  const end = assembled.messages.length - currentLength;
  if (currentLength && !isDeepStrictEqual(assembled.messages.slice(end), native.original.slice(-currentLength))) {
    throw new Error("OpenClaw context engine modified the active turn");
  }
  return { previous: assembled.messages.slice(0, end).map(message => {
    const index = native.indices.get(message) ?? native.messageKeys.get(message.idempotencyKey);
    return index !== undefined && isDeepStrictEqual(message, native.original[index])
      ? history[index] : projectedMessage(message);
  }), context: assembled.systemPromptAddition ? [assembled.systemPromptAddition] : [] };
}

function snapshot(messages) {
  return {
    original: structuredClone(messages),
    indices: new Map(messages.map((message, index) => [message, index])),
    messageKeys: new Map(messages.flatMap((message, index) =>
      message.idempotencyKey ? [[message.idempotencyKey, index]] : [])),
  };
}

function projectionOnly(engine) {
  return async ({ identity, committed, cursor, current, tools }, _host, { signal }) => {
    if (cursor !== committed.length || current[0]?.kind !== "user") throw new Error("invalid AIOS context input");
    const history = [...committed, ...current];
    const messages = nativeHistory(history);
    const native = snapshot(messages);
    const { sessionId, sessionKey } = openClawSessionIdentity(identity);
    const assembled = await engine.assemble({ sessionId, sessionKey, messages,
      prompt: current[0].value, availableTools: new Set(tools.map(tool => tool.name)) });
    signal.throwIfAborted();
    return project(assembled, native, history, current.length);
  };
}

function lifecycle(engine, transcript, consumer, maintains, compacts, completionScope, id) {
  const runtime = (target, host, signal, tokenBudget) => ({
    sessionId: target.sessionId, sessionKey: target.sessionKey, sessionTarget: target, tokenBudget,
    runtimeContext: { transcriptStorage: { kind: "sqlite" }, sessionTarget: target, tokenBudget,
      ...(completionScope && { llm: boundOpenClawCompletion(host, signal, {
        id, agentId: target.agentId, sessionKey: target.sessionKey,
      }) }),
    },
  });
  const invoke = (params, operation) => completionScope
    ? completionScope.run(params.runtimeContext.llm, operation) : operation();
  return {
    "context.describe": () => ({ consumer, project_once_per_turn: true }),
    async "context.project"({ identity, committed, cursor, current, tools, token_budget }, host, { signal }) {
      if (cursor !== committed.length || current[0]?.kind !== "user") {
        throw new Error("invalid OpenClaw pre-prompt context");
      }
      const { target, messages } = await transcript.sync(identity, committed, nativeHistory(committed));
      const params = runtime(target, host, signal, token_budget);
      signal.throwIfAborted();
      if (engine.bootstrap) await invoke(params, () => engine.bootstrap({ ...params, sessionFile: target.sessionKey }));
      signal.throwIfAborted();
      const native = snapshot(messages);
      const assembled = await invoke(params, () => engine.assemble({ ...params, messages,
        prompt: current[0].value, availableTools: new Set(tools.map(tool => tool.name)) }));
      signal.throwIfAborted();
      return project(assembled, native, committed);
    },
    async "context.commit"({ identity, cursor, messages }, host, { signal }) {
      if (messages[0]?.kind !== "user" || messages.at(-1)?.kind !== "assistant") {
        throw new Error("invalid accepted OpenClaw transcript turn");
      }
      const turn = await transcript.commit(identity, cursor, messages, nativeHistory(messages));
      signal.throwIfAborted();
      const params = runtime(turn.sessionTarget, host, signal);
      const result = await invoke(params, () => engine.commitTurn({ ...params, ...turn }));
      signal.throwIfAborted();
      return result?.status;
    },
    ...(compacts && {
      async "context.compact"({ identity, committed, token_budget, reason, instructions, estimated_tokens }, host, { signal }) {
        if (!Number.isSafeInteger(token_budget) || token_budget <= 0 || !["manual", "overflow"].includes(reason)) {
          throw new Error("invalid OpenClaw compaction request");
        }
        const { target } = await transcript.sync(identity, committed, nativeHistory(committed));
        const params = runtime(target, host, signal, token_budget);
        signal.throwIfAborted();
        if (engine.bootstrap) await invoke(params, () => engine.bootstrap({ ...params, sessionFile: target.sessionKey }));
        signal.throwIfAborted();
        const result = await invoke(params, () => engine.compact({ ...params, agentId: target.agentId,
          force: true, abortSignal: signal,
          // OpenClaw's budget recovery expects the active turn in its transcript.
          // Here the current user message and tool results stay in the Rust Loop.
          ...(reason === "overflow" && { compactionTarget: "threshold", currentTokenCount: estimated_tokens }),
          ...(reason === "manual" && { customInstructions: instructions ?? undefined,
            runtimeContext: { ...params.runtimeContext, manualCompaction: true } }),
        }));
        signal.throwIfAborted();
        if (typeof result?.ok !== "boolean" || typeof result.compacted !== "boolean"
            || (!result.ok && result.compacted)
            || (result.reason !== undefined && typeof result.reason !== "string")) {
          throw new Error("invalid OpenClaw compaction result");
        }
        const details = result.result;
        if ((details?.sessionId && details.sessionId !== target.sessionId)
            || (details?.sessionTarget && !isDeepStrictEqual(details.sessionTarget, target))
            || (details?.sessionFile && details.sessionFile !== target.sessionKey)) {
          throw new Error("unsupported OpenClaw compaction transcript rotation");
        }
        return { ok: result.ok, compacted: result.compacted, reason: result.reason,
          tokens_before: details?.tokensBefore, tokens_after: details?.tokensAfter };
      },
    }),
    ...(maintains && {
      async "context.maintain"({ identity, cursor, messages }, host, { signal }) {
        const target = await transcript.committedTarget(identity, cursor, messages, nativeHistory(messages));
        signal.throwIfAborted();
        const params = runtime(target, host, signal);
        const result = await invoke(params, () => engine.maintain({ ...params, sessionFile: target.sessionKey,
          abortSignal: signal, runtimeContext: { ...params.runtimeContext,
            async rewriteTranscriptEntries() {
              throw new Error("unsupported OpenClaw transcript rewrite");
            },
          },
        }));
        signal.throwIfAborted();
        if (typeof result?.changed !== "boolean") throw new Error("invalid OpenClaw maintenance result");
      },
    }),
  };
}

export async function openClawContextOperations(registry, id, config, root, options, completionScope) {
  const registration = registry.contextEngines.get(id);
  if (!registration || registry.contextEngines.size !== 1) {
    throw new Error("expected one OpenClaw context engine at " + id);
  }
  const engine = await registration.factory({ config });
  try {
    const { info } = engine;
    if (info?.id !== id || typeof engine.assemble !== "function") throw new Error("invalid OpenClaw context engine " + id);
    const capabilities = new Set(["assemble-before-prompt"]);
    if (options) capabilities.add("bootstrap");
    const semantics = info.transcriptSemantics;
    const durable = semantics?.currentTurnFence === "before-current-turn-entry-v1"
      && semantics.turnAdvancementIdempotency === "atomic-idempotent-v1"
      && typeof engine.commitTurn === "function";
    const maintains = options?.maintain === true && typeof engine.maintain === "function";
    const compacts = options?.compact === true && info.ownsCompaction === true && typeof engine.compact === "function";
    if (options && durable) capabilities.add("after-turn");
    if (maintains) capabilities.add("maintain");
    if (completionScope) capabilities.add("runtime-llm-complete");
    if (compacts) capabilities.add("compact");
    const unsupported = new Set();
    if ((info.ownsCompaction || options?.compact) && !compacts) unsupported.add("compaction");
    if (engine.afterTurn && !(options && durable)) unsupported.add("afterTurn");
    if ((engine.maintain || options?.maintain) && !maintains) unsupported.add("maintain");
    if (options ? !durable : semantics || engine.bootstrap || engine.commitTurn) {
      unsupported.add("native transcript and commitTurn negotiation");
    }
    for (const [operation, requirement] of Object.entries(info.hostRequirements ?? {})) {
      // Subagent operations are unavailable in this host. Their requirements
      // apply at a spawn entry point, not to ordinary session execution.
      if (operation === "subagent-spawn" || (operation === "manual-compact" && !compacts)) continue;
      if (operation !== "agent-run" && operation !== "manual-compact") {
        unsupported.add(operation);
        continue;
      }
      for (const capability of requirement.requiredCapabilities) {
        if (!capabilities.has(capability)) unsupported.add(capability);
      }
    }
    if (unsupported.size) {
      throw new Error("unsupported OpenClaw context engine lifecycle: " + id + " (" + [...unsupported].join(", ") + ")");
    }
    const dispose = () => engine.dispose?.();
    if (!options) {
      return { capabilities: ["context_engine"], methods: { "context.project": projectionOnly(engine) }, dispose };
    }
    const transcript = await openClawTranscript(root, options.directory);
    const adapterCapabilities = ["context_engine", "context_commit"];
    if (maintains) adapterCapabilities.push("context_maintain");
    if (completionScope) adapterCapabilities.push("context_model_completion");
    if (compacts) adapterCapabilities.push("context_compaction");
    return { capabilities: adapterCapabilities, dispose, controlTarget: transcript.controlTarget,
      methods: lifecycle(engine, transcript, transcript.consumer([id, options.consumer]), maintains, compacts, completionScope, id) };
  } catch (error) {
    await engine.dispose?.();
    throw error;
  }
}
