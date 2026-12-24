import { AsyncLocalStorage } from "node:async_hooks";
import { randomUUID } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";

function request(state, method, input, signal) {
  const reply = state.pending.then(() => state.host(method, input, signal));
  state.pending = reply.then(() => {}, () => {});
  return reply;
}

const backgroundId = /^aios-background-[1-9][0-9]*$/;

export async function mountDshSubagents(ctx, {
  mount, load, activate, delegation, background, backgroundControl,
}) {
  const invocation = new AsyncLocalStorage();
  for (const name of [
    "session", "session-projection", "fs-local", "working-directory",
    "agent", "llm", "agent-loop",
  ]) await mount("@deepseek-ai/dsh-" + name);
  const { SubagentRuntime, SubagentError, NO_START_CAPABILITIES, ROOT_AGENT_NAME } = await load("@deepseek-ai/dsh-subagent");
  const { createUserMessage } = await load("@deepseek-ai/dsh-llm");

  // The native manager owns foreground activations. The Rust ledger owns
  // detached activations and their delivery to the parent session.
  class ScopedSubagentRuntime extends SubagentRuntime {
    async startActivation(spec) {
      const state = invocation.getStore();
      if (!state || state.closed || spec.parent !== state.agent) {
        throw new SubagentError("delegation must use the live caller", "UNAUTHORIZED");
      }
      if (spec.provider !== "aios") {
        throw new SubagentError("AIOS delegation requires the aios provider", "UNSUPPORTED_CAPABILITY");
      }
      if (background && spec.delivery === "parent") {
        if (spec.childId !== undefined || spec.cwd !== undefined || spec.agentPreset !== undefined
            || spec.agentOptions !== undefined || spec.outputSchema !== undefined || spec.maxDepth !== undefined) {
          throw new SubagentError("AIOS background delegation accepts an independent text child", "UNSUPPORTED_CAPABILITY");
        }
        const receipt = await request(state, "delegate.background", {
          name: spec.name, label: spec.label, message: promptText(spec.prompt),
        }, spec.signal);
        return {
          childId: receipt.id, name: receipt.name,
          get result() { throw new SubagentError("background results are delivered to the Rust parent session", "UNSUPPORTED_CAPABILITY"); },
          async dispose() { throw new SubagentError("direct disposal of background activations is unsupported", "UNSUPPORTED_CAPABILITY"); },
        };
      }
      if (!delegation || spec.delivery !== "caller" || spec.childId !== undefined) {
        throw new SubagentError("AIOS foreground delegation requires caller delivery", "UNSUPPORTED_CAPABILITY");
      }
      return super.startActivation(spec);
    }

    async resolveName(caller, name, signal) {
      if (!backgroundControl) return super.resolveName(caller, name, signal);
      const state = controlInvocation(caller);
      if (name === ROOT_AGENT_NAME) return this.rootOf(caller).id;
      const members = await request(state, "delegate.background_members", null, signal);
      const member = members.find(member => member.name === name || member.id === name);
      if (member) return member.id;
      if (backgroundId.test(name)) {
        throw new SubagentError("background child is outside the calling session generation", "UNAUTHORIZED");
      }
      if (ctx.sessionQuery) return super.resolveName(caller, name, signal);
      throw new SubagentError("agent name was not found in this subagent tree", "AGENT_NAME_NOT_FOUND");
    }

    async listDescendants(rootId, signal) {
      if (!backgroundControl) return super.listDescendants(rootId, signal);
      const state = controlInvocation(invocation.getStore()?.agent);
      const root = this.rootOf(state.agent);
      if (root.id !== rootId) {
        throw new SubagentError("discovery requires the live caller's root", "UNAUTHORIZED");
      }
      const native = ctx.sessionQuery ? await super.listDescendants(rootId, signal) : [];
      const members = await request(state, "delegate.background_members", null, signal);
      return [...native, ...members.map(({ id, name, label }) => ({
        kind: "child", mode: "external", id, name, label, path: name,
        parentId: rootId, depth: 1, activity: "inactive", hasChildren: false,
      }))];
    }

    interrupt(id, authority) {
      if (!backgroundId.test(id)) return super.interrupt(id, authority);
      if (!backgroundControl || authority.kind !== "ancestor") {
        throw new SubagentError("background interruption requires the live ancestor", "UNAUTHORIZED");
      }
      const state = controlInvocation(authority.agent);
      // DSH's method is synchronous. Wait for admission before publishing the
      // tool's receipt, while the child continues its own orderly shutdown.
      state.interrupts.push(request(state, "delegate.interrupt_background", id, state.signal));
    }

    async sendMessage(sender, id, content, options) {
      if (backgroundId.test(id)) {
        throw new SubagentError("an external child cannot receive follow-up messages", "UNSUPPORTED_CAPABILITY");
      }
      return super.sendMessage(sender, id, content, options);
    }
  }

  function controlInvocation(caller) {
    const state = invocation.getStore();
    if (!state || state.closed || caller !== state.agent) {
      throw new SubagentError("background control requires the live caller", "UNAUTHORIZED");
    }
    return state;
  }

  await activate(ScopedSubagentRuntime, "subagents");
  if (delegation) await activate({
    inject: ["subagents", "workingDirectory"],
    apply(scope) {
      const unregister = scope.subagents.registerProvider({
        name: "aios",
        capabilities: NO_START_CAPABILITIES,
        inheritsParentContext: false,
        async start({ parent, prompt, signal, cwd }) {
          const state = invocation.getStore();
          if (!state || state.closed || parent !== state.agent) {
            throw new SubagentError("delegation must use the live caller", "UNAUTHORIZED");
          }
          if (cwd !== scope.workingDirectory.defaultDirectory) {
            throw new SubagentError("AIOS foreground delegation does not accept a child directory", "UNSUPPORTED_CAPABILITY");
          }
          const session_key = "dsh-child:" + randomUUID();
          const { runId, identity } = await request(state, "delegate.run", {
            session_key, message: promptText(prompt),
          }, signal);
          if (state.closed || signal.aborted) {
            await request(state, "delegate.delete", { session_key });
            throw new Error("DSH child caller closed during admission");
          }
          let disposed;
          state.children.add(session_key);
          const result = (async () => {
            try {
              let settled;
              do {
                settled = await request(state, "delegate.progress", { run_id: runId }, signal);
                if (settled.status === "running") await delay(15, undefined, { signal });
              } while (settled.status === "running");
              if (settled.status !== "ok") {
                return { output: [], stopReason: signal.aborted ? "aborted" : "error",
                  diagnostic: settled.error ?? "AIOS delegated run did not complete" };
              }
              const { messages } = await request(state, "delegate.messages", { session_key, limit: 1 }, signal);
              const answer = messages[0];
              if (answer?.kind !== "assistant") throw new Error("AIOS delegated run produced no final text");
              return { output: [{ type: "text", text: answer.value }], stopReason: "completed" };
            } catch (error) {
              return { output: [], stopReason: signal.aborted ? "aborted" : "error",
                diagnostic: String(error.message ?? error).slice(0, 1024) };
            }
          })();
          return {
            id: identity.session,
            result,
            dispose() {
              disposed ??= request(state, "delegate.delete", { session_key }).finally(() => {
                state.children.delete(session_key);
              });
              return disposed;
            },
          };
        },
      });
      scope.effect(() => unregister);
    },
  }, "AIOS native DSH subagent provider");

  function promptText(prompt) {
    if (!prompt.length || prompt.some(block => block.type !== "text")) {
      throw new SubagentError("AIOS delegation requires a text prompt", "UNSUPPORTED_CAPABILITY");
    }
    return prompt.map(block => block.text).join("\n");
  }

  function injectNotice(agent, notification) {
    if (notification.kind === "user") {
      // The native wait tool needs an inbox entry, while Rust's prompt hooks
      // still have to decide whether the model can receive the text.
      agent.inject(createUserMessage({
        content: [{ type: "text", text: "User input pending." }], source: { kind: "user" },
      }));
      return;
    }
    if (notification.kind !== "background") throw new Error("unsupported inbox notification");
    const notice = notification.value;
    const stopReason = notice.outcome.state === "completed" ? "completed"
      : notice.outcome.state === "cancelled" ? "aborted" : "error";
    const summary = "Background subagent settled.";
    agent.inject(createUserMessage({
      content: [{ type: "text", text: summary + "\n" + JSON.stringify(notice) }],
      source: { kind: "subagent-settled", form: "notice", summary, stopReason, senderSessionId: notice.id },
    }));
  }

  return async (host, signal, execute, notice) => {
    signal.throwIfAborted();
    const handle = await ctx.agents.create({ agentOptions: { provider: "aios", model: "selected" }, signal });
    const state = {
      agent: handle.agent, host, signal, children: new Set(),
      interrupts: [], pending: Promise.resolve(), closed: false,
    };
    try {
      if (notice) injectNotice(handle.agent, notice);
      const result = await invocation.run(state, () => execute(handle.agent));
      await Promise.all(state.interrupts);
      if (state.children.size) throw new Error("DSH tool returned before its foreground children settled");
      return result;
    } finally {
      state.closed = true;
      try { await ctx.subagents.drainDescendants([handle.agent]); }
      finally { await handle.dispose(); }
    }
  };
}
