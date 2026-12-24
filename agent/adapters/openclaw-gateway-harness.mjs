import { once } from "node:events";
import { createConnection } from "node:net";
import { createInterface } from "node:readline";
import { AgentHarnessSessionCleanupError, setActiveEmbeddedRun } from "openclaw/plugin-sdk/agent-harness-runtime";
import { createAgentHarnessAssistantMessage } from "openclaw/plugin-sdk/agent-harness-attempt-runtime";
import { getSessionEntryAsync, loadTranscriptEvents, resolveStorePath } from "openclaw/plugin-sdk/session-store-runtime";
import { registerGatewayLifecycle } from "./openclaw-gateway-lifecycle.mjs";

const id = "aios-relay";
const noAssertion = () => {};

async function relay(request, assertCurrent, consume) {
  const socket = createConnection(process.env.AIOS_GATEWAY_SOCKET);
  const lines = createInterface({ input: socket, crlfDelay: Infinity });
  const frames = lines[Symbol.asyncIterator]();
  let failure;
  lines.on("error", (error) => { failure = error; });
  async function read() {
    const { done, value } = await frames.next();
    if (done) throw failure ?? new Error("AIOS relay closed before replying");
    const frame = JSON.parse(value);
    if (frame.error) throw new Error(frame.error);
    return frame;
  }
  try {
    await once(socket, "connect");
    assertCurrent();
    socket.write(JSON.stringify(request) + "\n");
    return await consume(read);
  } finally {
    lines.close();
    socket.destroy();
  }
}

function requireText(options) {
  if (options?.images?.length || options?.media?.length) {
    throw new Error("AIOS relay route supports text input only");
  }
}

function sessionAddress({ sessionId, sessionKey }) {
  return sessionId + "/" + sessionKey;
}

function sessionStore(params, config) {
  return {
    agentId: params.agentId,
    sessionKey: params.sessionKey,
    storePath: resolveStorePath(config?.session?.store, { agentId: params.agentId }),
  };
}

function resetState(params, assertCurrent) {
  return relay({
    operation: "pending_reset", session: sessionAddress(params),
  }, assertCurrent, (receive) => receive());
}

async function latestResetBoundary(store, sessionId) {
  const events = await loadTranscriptEvents({ ...store, sessionId });
  return events.findLast((event) => event?.type === "reset");
}

async function settleReset(params, config, reset, assertCurrent) {
  const store = sessionStore(params, config);
  assertCurrent();
  const entry = await getSessionEntryAsync({ ...store, readConsistency: "latest" });
  if (entry?.sessionId !== params.sessionId || !entry.lifecycleRevision || entry.lifecycleRevision === reset.request) {
    return false;
  }
  const boundary = await latestResetBoundary(store, params.sessionId);
  // The native entry update and reset boundary commit in the same provider transaction.
  if (boundary?.reason !== "reset" || boundary.firstKeptEntryId
      || typeof boundary.id !== "string" || boundary.id === reset.previous_boundary) {
    return false;
  }
  const committed = await relay({
    operation: "finish_reset", session: sessionAddress(params), request: reset.request,
  }, assertCurrent, (receive) => receive());
  if (!Number.isSafeInteger(committed.epoch)) throw new Error("AIOS did not confirm the reset");
  return true;
}

async function prepareReset(params, config) {
  if (params.reason !== "reset" || !params.sessionId || !params.sessionKey) return;
  try {
    const { managed, reset } = await resetState(params, noAssertion);
    if (!managed) return;
    const store = sessionStore(params, config);
    const entry = await getSessionEntryAsync({ ...store, readConsistency: "latest" });
    if (entry?.sessionId !== params.sessionId || !entry.lifecycleRevision) {
      throw new Error("OpenClaw reset does not identify the current session generation");
    }
    if (reset && reset.request !== entry.lifecycleRevision) {
      if (!await settleReset(params, config, reset, noAssertion)) {
        throw new Error("AIOS could not confirm the prior OpenClaw reset");
      }
    }
    const boundary = await latestResetBoundary(store, params.sessionId);
    const result = await relay({
      operation: "prepare_reset", session: sessionAddress(params), request: entry.lifecycleRevision,
      previous_boundary: boundary?.id ?? null,
    }, noAssertion, (receive) => receive());
    if (result.prepared !== true) throw new Error("AIOS did not confirm reset preparation");
  } catch (error) {
    throw new AgentHarnessSessionCleanupError(
      error instanceof Error ? error.message : String(error), { cause: error },
    );
  }
}

async function runAttempt(params, log, config) {
  const assertActive = params.hostCapabilities?.assertActive;
  const assertAdmission = () => {
    assertActive();
    params.abortSignal?.throwIfAborted();
  };
  const result = {
    sessionIdUsed: params.sessionId,
    sessionFileUsed: params.sessionFile,
    agentHarnessId: id,
    assistantTexts: [],
    messagesSnapshot: [],
    toolMetas: [],
    lastAssistant: undefined,
    didSendViaMessagingTool: false,
    messagingToolSentTexts: [],
    messagingToolSentMediaUrls: [],
    messagingToolSentTargets: [],
    cloudCodeAssistFormatError: false,
  };
  try {
    requireText(params);
    if (!assertActive) throw new Error("AIOS relay requires Gateway run authority");
    if (!params.agentId || !params.sessionId || !params.sessionKey || !params.runId) {
      throw new Error("missing Gateway run identity");
    }
    assertAdmission();
    const { reset } = await resetState(params, assertAdmission);
    if (reset && !await settleReset(params, config, reset, assertAdmission)) {
      throw new Error("AIOS session reset is awaiting OpenClaw confirmation");
    }
    const recorder = params.userTurnTranscriptRecorder;
    const input = await recorder?.resolveMessage();
    if (Array.isArray(input?.content) && input.content.some((item) => item.type !== "text")) {
      throw new Error("AIOS relay route supports text input only");
    }
    const text = Array.isArray(input?.content)
      ? input.content.map((item) => item.text).join("\n")
      : (input?.content ?? params.prompt);
    await recorder?.persistApproved({ expectedSessionId: params.sessionId });
    return await relay({
      operation: "start", session: sessionAddress(params), key: params.runId, native_agent: params.agentId, text,
    }, assertAdmission, async (read) => {
      const { run } = await read();
      if (typeof run !== "string") throw new Error("missing AIOS run handle");
      let open = true;
      let cancelled = false;
      let cancellation;
      const queued = new Set();
      const cancel = () => {
        if (!open || cancelled) return;
        cancelled = true;
        cancellation = relay({ operation: "cancel", run }, () => {}, (receive) => receive())
          .catch(() => {});
      };
      const isAvailable = () => open && !cancelled;
      async function queueMessage(text, options, assertCurrent) {
        requireText(options);
        const key = options?.queueIdentity;
        if (!key) throw new Error("missing Gateway input identity");
        const check = () => {
          assertAdmission();
          assertCurrent();
          options.abortSignal?.throwIfAborted();
          if (!isAvailable()) throw new Error("AIOS run no longer accepts input");
        };
        let accepted = false;
        const delivery = relay({ operation: "steer", run, key, text }, check, async (receive) => {
          const receipt = await receive();
          if (receipt.accepted !== true) throw new Error("AIOS did not accept the input");
          accepted = true;
          options.onQueueAccepted?.(true);
          const completion = await receive();
          if (completion.state !== "committed") {
            throw new Error(completion.detail ?? `AIOS input ${completion.state}`);
          }
          await options.userTurnTranscriptRecorder?.persistApproved({ expectedSessionId: params.sessionId });
        }).catch((error) => {
          if (!accepted) throw error;
          return { transcriptCommit: "unconfirmed", errorMessage: String(error) };
        }).finally(() => {
          options.onQueueSettled?.();
        });
        queued.add(delivery);
        try {
          return await delivery;
        } finally {
          queued.delete(delivery);
        }
      }
      const injection = {
        version: 2,
        isAvailable,
        queueMessage,
        queueMessageAsync: async (text, options, preparation) => {
          await preparation.prepareCurrent();
          return queueMessage(text, options, preparation.assertCurrent);
        },
      };
      const handle = {
        kind: "embedded",
        runId: params.runId,
        toolAuthorityFingerprint: params.toolAuthorityFingerprint,
        sourceReplyDeliveryMode: params.sourceReplyDeliveryMode,
        taskSuggestionDeliveryMode: params.taskSuggestionDeliveryMode,
        isStreaming: isAvailable,
        isStopped: () => !isAvailable(),
        isAborted: () => cancelled,
        isCompacting: () => false,
        supportsTranscriptCommitWait: true,
        supportsCrossProfileSteering: false,
        messageInjectionV2: injection,
        queueMessage: () => Promise.reject(new Error("AIOS input requires Gateway authority")),
        abort: cancel,
        cancel,
      };
      params.abortSignal?.addEventListener("abort", cancel, { once: true });
      if (params.abortSignal?.aborted) cancel();
      let detach;
      try {
        if (!cancelled) {
          assertActive();
          detach = setActiveEmbeddedRun(params.sessionId, handle, params.sessionKey, params.sessionFile, params.agentId);
          if (!detach) throw new Error("Gateway did not attach the AIOS run");
        }
        const completion = await read();
        open = false;
        await Promise.allSettled(queued);
        if (completion.state === "cancelled") {
          return { ...result, terminal: { kind: "aborted", source: "external" } };
        }
        if (completion.state !== "completed") throw new Error(completion.detail ?? `AIOS run ${completion.state}`);
        const answer = completion.detail;
        const assistant = createAgentHarnessAssistantMessage({
          api: params.model.api, provider: params.provider, modelId: params.modelId,
        }, answer, {});
        return {
          ...result, terminal: { kind: "ok" }, assistantTexts: [answer], messagesSnapshot: [assistant],
          lastAssistant: assistant, currentAttemptAssistant: assistant,
          currentAttemptCompletedAssistant: assistant,
        };
      } catch (error) {
        cancel();
        throw error;
      } finally {
        await cancellation;
        open = false;
        params.abortSignal?.removeEventListener("abort", cancel);
        detach?.();
      }
    });
  } catch (error) {
    log.warn?.(`AIOS Gateway attempt failed: ${error instanceof Error ? error.message : error}`);
    return { ...result, terminal: { kind: "failed", source: "prompt", error } };
  }
}

export default {
  id,
  register(api) {
    registerGatewayLifecycle(api);
    api.on("run_stopped", async ({ source, sessions, runIds }) => {
      if (!runIds.length) return;
      await relay({
        operation: "run_stopped", source, run_ids: runIds,
        sessions: sessions.map(({ agentId, sessionKey }) => ({ agent_id: agentId, session_key: sessionKey })),
      }, noAssertion, (receive) => receive());
    });
    api.on("session_end", async (event, ctx) => {
      if (event.reason !== "reset" || event.nextSessionId !== event.sessionId || !ctx.sessionKey) return;
      const { reset } = await resetState(ctx, noAssertion);
      if (reset) await settleReset(ctx, api.config, reset, noAssertion);
    });
    api.registerAgentHarness({
      id, label: "AIOS Agent", executionEnvironment: "host-only",
      autoSelection: { providerIds: [] },
      supports: ({ provider, requestedRuntime }) => ({ supported: provider === id && requestedRuntime === id }),
      runAttempt: (params) => runAttempt(params, api.logger, api.config),
      reset: (params) => prepareReset(params, api.config),
    });
  },
};
