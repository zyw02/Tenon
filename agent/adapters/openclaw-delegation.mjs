import { AsyncLocalStorage } from "node:async_hooks";
import { nativeHistory } from "./openclaw-context.mjs";
import { openClawRunIdentity, openClawSessionIdentity } from "./openclaw-identity.mjs";

export function openClawDelegation() {
  const invocation = new AsyncLocalStorage();
  const active = new Map();
  const key = (identity, callId) => JSON.stringify([identity.agent, identity.session, identity.epoch, identity.turn, callId]);
  const session = (state, sessionKey) => {
    const prefix = "agent:" + state.parent.agentId + ":subagent:";
    if (typeof sessionKey !== "string" || !sessionKey.startsWith(prefix)
        || !/^[a-zA-Z0-9_-]{1,128}$/.test(sessionKey.slice(prefix.length))) {
      throw new Error("delegation requires an isolated child of the current Agent");
    }
    return sessionKey;
  };
  const scoped = operation => async input => {
    const state = invocation.getStore();
    if (!state || state.closed) throw new Error("OpenClaw delegation requires an active parent tool");
    const reply = state.pending.then(() => {
      if (state.closed) throw new Error("OpenClaw delegation authority has ended");
      state.signal.throwIfAborted();
      return operation(state, input ?? {});
    });
    state.pending = reply.then(() => {}, () => {});
    return reply;
  };
  const rejectExtra = fields => {
    if (Object.keys(fields).length) throw new Error("unsupported OpenClaw delegation options: " + Object.keys(fields).join(", "));
  };
  const methods = Object.freeze({
    native: undefined,
    run: scoped(async (state, { sessionKey, message, provider, model, idempotencyKey, extraSystemPrompt,
      deliver, lane, disableTools, ...extra }) => {
      rejectExtra(extra);
      session(state, sessionKey);
      if ((deliver !== undefined && deliver !== false) || (lane !== undefined && lane !== "subagent")
          || (disableTools !== undefined && typeof disableTools !== "boolean")) {
        throw new Error("unsupported OpenClaw delegated delivery, lane or tools");
      }
      const reply = await state.host("delegate.run", {
        session_key: sessionKey, message, provider, model, idempotency_key: idempotencyKey,
        system_prompt: extraSystemPrompt, disable_tools: disableTools,
      }, state.signal);
      if (!state.children.has(sessionKey)) {
        state.children.set(sessionKey, {
          context: openClawRunIdentity(reply.identity),
          tools: undefined,
        });
      }
      return { runId: reply.runId, sessionKey };
    }),
    waitForRun: scoped((state, { runId, timeoutMs, ...extra }) => {
      rejectExtra(extra);
      return state.host("delegate.wait", { run_id: runId, timeout_ms: timeoutMs }, state.signal);
    }),
    getSessionMessages: scoped(async (state, { sessionKey, limit, ...extra }) => {
      rejectExtra(extra);
      const reply = await state.host("delegate.messages", { session_key: session(state, sessionKey), limit }, state.signal);
      return { messages: nativeHistory(reply.messages) };
    }),
    deleteSession: scoped(async (state, { sessionKey, deleteTranscript, ...extra }) => {
      rejectExtra(extra);
      if (deleteTranscript === false) throw new Error("retaining a delegated transcript is unsupported");
      // A native caller can request cleanup after a failed start. Only accepted
      // sessions can be deleted in Rust.
      session(state, sessionKey);
      if (!state.children.has(sessionKey)) return;
      await state.host("delegate.delete", { session_key: sessionKey }, state.signal);
      state.children.delete(sessionKey);
    }),
  });

  return {
    methods,
    readChildSession: scoped((state, { sessionKey, storePath }) => {
      if (storePath !== undefined) throw new Error("delegated session reads cannot select a store");
      const child = state.children.get(session(state, sessionKey));
      return child && { sessionId: child.context.sessionId };
    }),
    async parent(identity, callId, host, signal, execute) {
      const id = key(identity, callId);
      const state = { host, signal, parent: openClawSessionIdentity(identity), children: new Map(),
        pending: Promise.resolve(), closed: false };
      if (active.has(id)) throw new Error("delegation parent already active");
      active.set(id, state);
      try {
        return await invocation.run(state, execute);
      } finally {
        state.closed = true;
        active.delete(id);
      }
    },
    async child(identity, callId, sessionKey, makeTools, execute) {
      const state = active.get(key(identity, callId));
      const current = state?.children.get(sessionKey);
      if (!current || state.closed) throw new Error("delegated child is outside the current invocation");
      // Child tools have their own tool context and cannot borrow the parent
      // invocation's delegation interface.
      return invocation.run(undefined, async () => {
        current.tools ??= await makeTools(current.context);
        return execute(current.tools);
      });
    },
  };
}
