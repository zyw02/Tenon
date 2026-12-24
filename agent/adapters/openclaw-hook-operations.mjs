import { createHash } from "node:crypto";
import { openClawRunIdentity, openClawSessionIdentity } from "./openclaw-identity.mjs";

const capabilities = new Map([
  ["before_agent_run", "before_run"],
  ["before_model_request", "before_model_transport"],
  ["model_call_started", "model_call_started"],
  ["model_call_ended", "model_call_ended"],
  ["before_tool_call", "before_tool"],
  ["after_tool_call", "after_tool"],
  ["before_agent_finalize", "before_finish"],
  ["agent_end", "turn_end"],
  ["run_stopped", "run_stopped"],
  ["before_reset", "before_session_reset"],
  ["session_end", "session_end"],
  ["gateway_start", "gateway_start"],
  ["gateway_stop", "gateway_stop"],
]);
const projectPackageContext = identity => ({ ...openClawRunIdentity(identity), turnId: String(identity.turn) });
export const openClawNotifications = [
  "hook.model_call_started", "hook.model_call_ended", "hook.turn_end", "hook.run_stopped",
];

function projectModelCall(identity, call) {
  const { runId, agentId, sessionId, sessionKey } = identity;
  const { provider, model } = call.route;
  const session = { runId, sessionId, sessionKey,
    ...(call.token_budget == null ? {} : { contextTokenBudget: call.token_budget }) };
  return {
    context: Object.freeze({ ...session, agentId, modelProviderId: provider, modelId: model }),
    event: { ...session, callId: call.id, provider, model, api: call.api, transport: call.transport },
  };
}

function projectHistory(history) {
  const toolNames = new Map();
  return history.map(({ kind, value }) => {
    if (kind === "user" || kind === "assistant") {
      return { role: kind, content: [{ type: "text", text: value }] };
    }
    if (kind === "calls") {
      return { role: "assistant", content: value.map(({ id, name, arguments: args }) => {
        toolNames.set(id, name);
        return { type: "toolCall", id, name, arguments: args };
      }) };
    }
    if (kind === "tool_result") {
      return { role: "toolResult", toolCallId: value.id, isError: value.outcome.failed,
        ...(toolNames.has(value.id) ? { toolName: toolNames.get(value.id) } : {}),
        content: [{ type: "text", text: JSON.stringify(value.outcome.data) }] };
    }
    if (kind === "steering") {
      return { role: "user", content: [{ type: "text", text: JSON.stringify(value) }] };
    }
    throw new Error("cannot project OpenClaw history entry " + kind);
  });
}

function revisionMessage(decision, runId, retryBudget) {
  if (decision?.action !== "revise") return undefined;
  const reason = decision.reason?.trim();
  const retries = decision.retryCandidates?.length ? decision.retryCandidates : [decision.retry].filter(Boolean);
  if (!retries.length) return reason;
  for (const { instruction, idempotencyKey, maxAttempts } of retries) {
    const limit = Number.isFinite(maxAttempts) ? Math.max(1, Math.floor(maxAttempts)) : 1;
    const retryId = idempotencyKey?.trim() || "instruction:" + createHash("sha256").update(instruction).digest("hex");
    const key = JSON.stringify([runId, retryId]);
    const attempts = (retryBudget.get(key) ?? 0) + 1;
    retryBudget.delete(key);
    retryBudget.set(key, attempts);
    if (retryBudget.size > 2048) retryBudget.delete(retryBudget.keys().next().value);
    if (attempts <= limit) return reason?.includes(instruction) ? reason : [reason, instruction].filter(Boolean).join("\n\n");
  }
  return undefined;
}

export function openClawHookOperations(createHookRunner, typedHooks, {
  projectContext = projectPackageContext, attachEndedTranscript, gatewayConfig,
} = {}) {
  const names = [...new Set(typedHooks.map(({ hookName }) => hookName))];
  const unsupported = names.filter(name => !capabilities.has(name));
  if (unsupported.length) throw new Error("unsupported OpenClaw plugin hook " + unsupported.join(", "));
  const registered = names.map(name => capabilities.get(name));
  const runner = createHookRunner({ typedHooks }, { failurePolicyByHook: { before_tool_call: "fail-closed" } });
  const retryBudget = new Map();
  const gateways = new Map();
  return { capabilities: registered, methods: {
    "hook.before_prompt": async ({ context, input, history }) => {
      const outcome = await runner.runBeforeAgentRun({ prompt: input, messages: projectHistory(history) }, projectContext(context));
      if (outcome?.decision.outcome === "block") {
        return { deny: outcome.decision.reason ?? "OpenClaw blocked the agent run" };
      }
      return {};
    },
    "hook.before_model_transport": async ({ context, request }) => {
      const { route, kind, payload, messages, token_budget: contextTokenBudget } = request;
      const result = await runner.runBeforeModelRequest({
        runtime: "embedded", requestKind: kind, payload,
        provider: route.provider, model: route.model,
        messages: messages ? projectHistory(messages) : payload.messages.map(({ role, content }) => ({
          role, content: typeof content === "string" ? [{ type: "text", text: content }] : content,
        })),
      }, { ...projectContext(context), modelProviderId: route.provider, modelId: route.model,
        ...(contextTokenBudget ? { contextTokenBudget } : {}) });
      const replacement = result ? result.payload : payload;
      if (!replacement || typeof replacement !== "object" || Array.isArray(replacement)) {
        throw new Error("before_model_request must return a provider payload object");
      }
      return { replacement };
    },
    "hook.model_call_started": async ({ context, event: { call } }) => {
      const hook = projectModelCall(projectContext(context), call);
      await runner.runModelCallStarted(Object.freeze(hook.event), hook.context);
    },
    "hook.model_call_ended": async ({ context, event }) => {
      const hook = projectModelCall(projectContext(context), event.call);
      await runner.runModelCallEnded(Object.freeze({
        ...hook.event, outcome: event.outcome, durationMs: event.duration_ms,
        requestPayloadBytes: event.request_payload_bytes,
        ...(event.error_category ? { errorCategory: event.error_category } : {}),
        ...(event.failure_kind ? { failureKind: event.failure_kind } : {}),
      }), hook.context);
    },
    "hook.before_session_reset": async ({ agent, session, epoch, history }) => {
      const identity = openClawSessionIdentity({ agent, session, epoch });
      await runner.runBeforeReset({ reason: "reset", messages: projectHistory(history) }, identity);
    },
    "hook.session_end": async ({ agent, session, epoch, next_epoch, history }) => {
      const identity = openClawSessionIdentity({ agent, session, epoch });
      const next = openClawSessionIdentity({ agent, session, epoch: next_epoch });
      attachEndedTranscript?.(identity, projectHistory(history));
      await runner.runSessionEnd({ reason: "reset", sessionId: identity.sessionId, sessionKey: identity.sessionKey,
        nextSessionId: next.sessionId, nextSessionKey: next.sessionKey, messageCount: history.length }, identity);
    },
    "hook.gateway_start": async ({ id, port }, _host, { signal }) => {
      if (gateways.has(id)) throw new Error("Gateway already started for this plugin");
      const controller = new AbortController();
      gateways.set(id, { controller, port });
      const abortSignal = AbortSignal.any([signal, controller.signal]);
      await runner.runGatewayStart({ port }, { port, config: structuredClone(gatewayConfig), abortSignal });
    },
    "hook.gateway_drain": ({ id }) => {
      gateways.get(id)?.controller.abort();
    },
    "hook.gateway_stop": async ({ id, reason }) => {
      const gateway = gateways.get(id);
      if (!gateway) return;
      gateways.delete(id);
      gateway.controller.abort();
      await runner.runGatewayStop({ reason }, { port: gateway.port, config: structuredClone(gatewayConfig) });
    },
    "hook.before_tool": async ({ context, call }) => {
      const hookContext = { ...projectContext(context), toolName: call.name };
      const decision = await runner.runBeforeToolCall(
        { toolName: call.name, params: call.arguments, runId: hookContext.runId, toolCallId: call.id },
        hookContext,
      );
      if (decision?.block) return { kind: "deny", value: decision.blockReason ?? "OpenClaw blocked the tool call" };
      const approval = decision?.requireApproval;
      if (approval) {
        if (approval.onResolution || approval.scope || approval.timeoutMs !== undefined
            || approval.allowedDecisions?.some(item => !["allow-once", "deny"].includes(item))) {
          throw new Error("OpenClaw approval requires an unsupported native approval capability");
        }
        return { kind: "ask_frozen", value: {
          reason: approval.description ?? approval.title ?? "OpenClaw requested approval",
          replacement: decision.params ?? null,
        } };
      }
      return decision?.params ? { kind: "replace", value: decision.params } : { kind: "pass" };
    },
    "hook.after_tool": async ({ context, call, observed, handler_called }) => {
      if (!handler_called) return null;
      const hookContext = { ...projectContext(context), toolName: call.name };
      const value = observed.data;
      await runner.runAfterToolCall({
        toolName: call.name, params: call.arguments, toolCallId: call.id, runId: hookContext.runId,
        ...(observed.failed ? { error: typeof value === "string" ? value : JSON.stringify(value) } : { result: value }),
      }, hookContext);
      return null;
    },
    "hook.before_finish": async ({ context, answer, continued }) => {
      const hookContext = projectContext(context);
      const decision = await runner.runBeforeAgentFinalize({ ...hookContext,
        stopHookActive: continued, lastAssistantMessage: answer,
      }, hookContext);
      const feedback = revisionMessage(decision, hookContext.runId, retryBudget);
      return feedback ? { feedback: [feedback] } : {};
    },
    "hook.turn_end": async ({ identity, status, messages, duration_ms, model_route }) => {
      const context = projectContext(identity);
      if (model_route) {
        context.modelProviderId = model_route.provider;
        context.modelId = model_route.model;
      }
      const success = status.state === "completed";
      const error = success ? undefined : status.detail ?? "turn " + status.state;
      await runner.runAgentEnd({
        runId: context.runId, messages: projectHistory(messages), success, durationMs: duration_ms,
        ...(error === undefined ? {} : { error }),
      }, context);
    },
    "hook.run_stopped": async ({ source, runs }) => {
      const sessions = new Map();
      const runIds = [];
      for (const identity of runs) {
        const { agentId, sessionKey, runId } = projectContext(identity);
        sessions.set(sessionKey, { agentId, sessionKey });
        runIds.push(runId);
      }
      const unique = [...sessions.values()];
      await runner.runRunStopped({ source, sessions: unique, runIds }, unique.length === 1 ? unique[0] : {});
    },
  } };
}
