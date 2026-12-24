// Each mounted plugin gets its own native composition inside a retained Node worker.
import { activate, disposeAll as dispose } from "../../sdk/cordis/host.mjs";
import { createRequire } from "node:module";
import { isAbsolute, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { serve } from "./peer.mjs";
import { describeDshControls, invokeDshControl } from "./dsh-control.mjs";
import { mountDshSubagents } from "./dsh-subagents.mjs";

const require = createRequire(resolve(process.argv[2], "package.json"));
const load = specifier => import(pathToFileURL(require.resolve(specifier)));
const { Context } = require("@deepseek-ai/cordis");
const { createScope, scopeTarget } = await load("@deepseek-ai/dsh-scope");
const { default: SystemPrompt } = await load("@deepseek-ai/dsh-system-prompt");
const { default: ToolsService } = await load("@deepseek-ai/dsh-tools");
// DSH 0.3 selects a root registry instead of installing a tool executor.
// Select the matching companion package from the same installation. A failed
// import must not silently fall back to another version.
const registryRoot = typeof ToolsService.prototype.setRoot === "function";
const nativeTools = await load(registryRoot
  ? "@deepseek-ai/dsh-tool-registry-native" : "@deepseek-ai/dsh-tool-executor-native");

function callableTools(tools) {
  return registryRoot ? tools.getAll() : tools.definitions().filter(tool => tools.executable(tool.name));
}

const events = {
  before_tool: "tools/pre-execute",
  around_tool: "tools/execute",
  after_tool: "tools/post-execute",
};
const mounted = new Map();
let nextInstance = 0;
const text = value => [{ type: "text", text: typeof value === "string" ? value : JSON.stringify(value) }];
const nativeSessionEvents = new Set(["session/created", "session/event", "system-prompt/assemble"]);
const settledSessionEvents = new Set(["session/created", "session/event", "session/disposed"]);
const workspaceSource = "dsh:working-directory";

async function mountPackage(ctx, fibers, module, config) {
  const entry = await load(module);
  fibers.push(await activate(ctx, entry.apply ? entry : entry.default, config ?? {}, module));
}

async function mount({ module, config, dependencies = [], capabilities, expose_tools }) {
  if (capabilities.includes("session_archive")) {
    if (module !== "@deepseek-ai/dsh-session-persistence-jsonl" || dependencies.length || expose_tools != null) {
      throw new Error("unsupported DSH archive composition");
    }
    const { root, compression = "zstd", ...unknown } = config ?? {};
    if (typeof root !== "string" || !isAbsolute(root) || Object.keys(unknown).length
        || !["none", "zstd"].includes(compression)) {
      throw new Error("DSH archive needs an absolute root and a supported encoding");
    }
    const archiveRoot = resolve(root);
    const ctx = new Context();
    const fibers = [];
    try {
      const [{ dshSessionArchive }, session, persistence, llm] = await Promise.all([
        import("./dsh-session-archive.mjs"), load("@deepseek-ai/dsh-session"),
        load("@deepseek-ai/dsh-session-persistence"), load("@deepseek-ai/dsh-llm"),
      ]);
      await mountPackage(ctx, fibers, module, { root: archiveRoot, compression });
      const archive = dshSessionArchive(ctx.sessionPersistence, session, persistence, llm);
      const consumer = "dsh-jsonl-v1:" + JSON.stringify([archiveRoot, compression]);
      const instance = ++nextInstance;
      mounted.set(instance, { archive, close: () => dispose(fibers) });
      return { instance, capabilities, consumer };
    } catch (error) {
      await dispose(fibers);
      throw error;
    }
  }
  if (capabilities.includes("context_engine")) {
    if (module !== "@deepseek-ai/dsh-compaction-basic" || dependencies.length || expose_tools != null) {
      throw new Error("unsupported DSH context composition");
    }
    const { mountDshContext } = await import("./dsh-context.mjs");
    const plugin = await mountDshContext(Context, load, dispose, config ?? {},
      capabilities.includes("context_compaction"), capabilities.includes("context_model_switch"));
    const instance = ++nextInstance;
    mounted.set(instance, { contextOperations: plugin.operations, close: plugin.close });
    return { instance, capabilities, controls: plugin.controls, context: plugin.context };
  }
  const ctx = new Context();
  const fibers = [];
  const workspace = capabilities.includes("session_workspace");
  const observesSettlement = capabilities.includes("session_turn_events");
  const control = capabilities.includes("control");
  const delegation = capabilities.includes("tool_delegation");
  const background = capabilities.includes("background_delegation");
  const backgroundControl = capabilities.includes("background_control");
  const backgroundInbox = capabilities.includes("background_inbox");
  const subagents = delegation || backgroundControl || backgroundInbox;
  try {
    if (registryRoot) {
      // The 0.3 system prompt depends on sessionProjections. No persistent
      // backend or session is created for a standalone tool invocation.
      await mountPackage(ctx, fibers, "@deepseek-ai/dsh-session-data-persisted");
      await mountPackage(ctx, fibers, "@deepseek-ai/dsh-session-projection");
    }
    for (const [name, plugin, builtinConfig] of [
      ["systemPrompt", SystemPrompt, workspace ? { includeHarnessIdentity: false } : {}],
      ["tools", ToolsService],
      ["native tools", nativeTools],
    ]) {
      fibers.push(await activate(ctx, plugin, builtinConfig ?? {}, name));
    }
    if (workspace || control || observesSettlement) await mountPackage(ctx, fibers, "@deepseek-ai/dsh-session");
    let turnEvents;
    if (observesSettlement) {
      const [{ openDshTurnEvents }, { Session }, llm] = await Promise.all([
        import("./dsh-turn-events.mjs"), load("@deepseek-ai/dsh-session"), load("@deepseek-ai/dsh-llm"),
      ]);
      turnEvents = openDshTurnEvents(ctx.sessions, Session, llm);
    }
    if (control) await mountPackage(ctx, fibers, "@deepseek-ai/dsh-commands");
    const runWithSubagents = subagents ? await mountDshSubagents(ctx, {
      load,
      background,
      backgroundControl,
      delegation,
      mount: module => mountPackage(ctx, fibers, module),
      async activate(plugin, name) { fibers.push(await activate(ctx, plugin, {}, name)); },
    }) : undefined;
    const before = new Map(Object.entries(ctx.events._hooks).map(([name, hooks]) => [name, hooks.length]));
    for (const dependency of dependencies) {
      await mountPackage(ctx, fibers, dependency.module, dependency.config);
    }
    await mountPackage(ctx, fibers, module, config);
    const controls = control ? describeDshControls(module, ctx.commands) : [];
    const executable = new Set(callableTools(ctx.tools).map(tool => tool.name));
    const exposedTools = expose_tools == null ? null : new Set(expose_tools);
    if (exposedTools && [...exposedTools].some(name => !executable.has(name))) {
      throw new Error("DSH plugin did not register every tool selected for export");
    }
    if (module === "@deepseek-ai/dsh-tool-subagent-control") {
      const supported = [
        ...(backgroundControl ? ["interrupt_agent", "list_agents"] : []),
        ...(backgroundInbox ? ["wait_agent"] : []),
      ];
      const unsupported = [...(exposedTools ?? executable)].find(name => !supported.includes(name));
      if (unsupported) throw new Error("unsupported DSH subagent control tool: " + unsupported);
    }
    const hasTools = (exposedTools ?? executable).size > 0;
    if (hasTools !== capabilities.includes("tool")) throw new Error("DSH tool export does not match the declaration");
    // Verify the mounted plugin actually registered the declared tool phases.
    const registered = Object.entries(events).filter(([, name]) => ctx.events._hooks[name]?.length)
      .map(([capability]) => capability);
    if ([...ctx.tools.guards.global.guards.values()].length) registered.push("guard_tool");
    if (workspace) {
      if (!ctx.workingDirectory || !ctx.sessionProjections) {
        throw new Error("DSH session workspace requires workingDirectory and sessionProjections");
      }
      registered.push("session_workspace");
    }
    if (delegation) registered.push("tool_delegation");
    if (background && delegation) registered.push("background_delegation");
    if (backgroundControl && subagents) registered.push("background_control");
    if (backgroundInbox) registered.push("background_inbox");
    if (control) registered.push("control");
    if (observesSettlement && ctx.events._hooks["session/event"]?.length > (before.get("session/event") ?? 0)) {
      registered.push("session_turn_events");
    }
    for (const [name, hooks] of Object.entries(ctx.events._hooks)) {
      if (hooks.length > (before.get(name) ?? 0) && /^(agent|tools|llm|session|system-prompt)\//.test(name)
          && !Object.values(events).includes(name) && !((workspace || subagents) && nativeSessionEvents.has(name))
          && !(observesSettlement && settledSessionEvents.has(name))) {
        throw new Error("DSH plugin registered an unprojected hook: " + name);
      }
    }
    if (registered.some(capability => !capabilities.includes(capability))
        || capabilities.some(capability => !registered.includes(capability)
          && !["tool", "cancellable_tool"].includes(capability))) {
      throw new Error("DSH hook registration does not match the declaration");
    }
    const instance = ++nextInstance;
    mounted.set(instance, { ctx, fibers, capabilities, runWithSubagents, exposedTools, turnEvents });
    return { instance, capabilities, controls };
  } catch (error) {
    await dispose(fibers);
    throw error;
  }
}

async function unmount(instance) {
  // Run already-enqueued synchronous observers before detaching their sessions.
  await Promise.resolve();
  const plugin = mounted.get(instance);
  if (!plugin) throw new Error("unknown DSH plugin instance");
  mounted.delete(instance);
  if (plugin.close) await plugin.close();
  else {
    try { plugin.turnEvents?.close(); } finally { await dispose(plugin.fibers); }
  }
}

function native(outcome) {
  const content = text(outcome.data);
  if (!outcome.failed) return { isError: false, value: outcome.data, content };
  return {
    isError: true, content,
    error: { message: content[0].text, info: { name: "AiosToolFailure", code: outcome.code ?? "TOOL_FAILED" } },
  };
}

function normalized(result) {
  const content = result.content ?? [];
  const data = Object.hasOwn(result, "value") ? result.value
    : content.length === 1 && content[0].type === "text" ? content[0].text : content;
  return { failed: result.isError === true, data, code: result.error?.info?.code };
}

function projectTool(ctx, tool) {
  ctx.tools.register({
    name: tool.name,
    description: tool.description,
    parameters: tool.input_schema,
    timeoutMs: tool.timeout_ms,
    output: { schema: {}, render: (_args, value) => text(value) },
    execute: () => { throw new Error("AIOS tool execution requires the current host continuation"); },
  });
}

async function withToolView(ctx, { context, call, tools }, signal, invoke) {
  // Cordis uses object identity for scoped tool selection. Each window receives
  // the authorized catalog from Rust and disposes it when its callback settles.
  const agent = { id: context.agent };
  const scope = createScope(ctx, agent);
  try {
    await activate(scope.ctx, {
      inject: ["tools"],
      apply(ctx) { for (const tool of tools) projectTool(ctx, tool); },
    }, {}, "AIOS scoped tool projection");
    const exec = execution(call, signal, agent);
    // 0.3 timeout hooks read the definition chosen for this call, not a global
    // lookup. Keep the scoped registration alive until all callbacks settle.
    if (registryRoot) exec.definition = ctx.tools.get(call.name, agent);
    return await invoke(scopeTarget(ctx.tools, agent), exec);
  } finally {
    await scope.dispose();
  }
}

async function withWorkspace(ctx, { context, workspace }, signal, invoke) {
  const initial = workspace?.initial ?? ctx.workingDirectory.defaultDirectory;
  const cwd = workspace?.cwd ?? initial;
  const event = (directory) => ({ type: "working-directory/change", data: { cwd: directory } });
  const seed = cwd === initial ? undefined : [{ ...event(cwd), seq: 0, time: 0 }];
  const id = JSON.stringify([context.agent, context.session, context.epoch]);
  const notices = [];
  let unexpectedMessage = false;
  const agent = {
    id,
    inject(message) {
      if (message.source?.kind !== "working-directory" || message.content.some(item => item.type !== "text")) {
        unexpectedMessage = true;
        throw new Error("DSH message is outside the negotiated workspace contract");
      }
      notices.push(...message.content.map(item => ({ source: workspaceSource, text: item.text })));
    },
  };
  const scope = createScope(ctx, agent);
  agent.ctx = scope.ctx;
  let detach;
  let firstLiveEvent;
  try {
    await activate(scope.ctx, {
      inject: ["sessions"],
      apply(ctx) {
        const store = ctx.sessions;
        const session = store.prepare(id, { meta: { cwd: initial }, seed });
        firstLiveEvent = session.seq;
        agent.session = session;
        detach = store.enter(session);
        store.announce(session);
      },
    }, {}, "AIOS scoped session projection");
    const result = await invoke(agent);
    signal.throwIfAborted();
    if (unexpectedMessage) throw new Error("DSH emitted a message outside the negotiated workspace contract");
    const changes = agent.session.snapshotEvents(firstLiveEvent);
    const unsupported = changes.find(change => change.type !== "working-directory/change");
    if (unsupported) {
      throw new Error("DSH appended an event outside the negotiated workspace contract: " + unsupported.type);
    }
    return {
      result,
      workspace: { initial, cwd: ctx.workingDirectory.get(agent.session) },
      context: notices,
    };
  } finally {
    try { detach?.(); } finally { await scope.dispose(); }
  }
}

async function executeTool({ ctx, exposedTools }, call, signal, agent) {
  if (exposedTools && !exposedTools.has(call.name)) throw new Error("DSH tool is not exported: " + call.name);
  const result = await ctx.tools.execute({
    calls: [{ type: "tool-call", id: call.id, name: call.name, arguments: JSON.stringify(call.arguments) }],
    signal, agent,
  });
  if (result.concluded || result.additionalContexts.length) {
    throw new Error("DSH tool returned effects outside the negotiated tool contract");
  }
  if (result.results.length !== 1 || result.results[0].callId !== call.id) throw new Error("invalid DSH tool result");
  return normalized(result.results[0].result);
}

const operations = {
  "control.invoke": ({ ctx }, input, _host, { signal }) => invokeDshControl(ctx, createScope, input, signal),
  "tool.list": ({ ctx, capabilities, exposedTools }) => callableTools(ctx.tools)
    .filter(tool => !exposedTools || exposedTools.has(tool.name)).map(tool => ({
    name: tool.name, description: tool.description, input_schema: tool.parameters, timeout_ms: tool.timeoutMs,
    cooperative_cancel: capabilities.includes("cancellable_tool"),
  })),
  "tool.execute": (plugin, call, _host, { signal }) => executeTool(plugin, call, signal),
  "tool.execute_with_subagents": (plugin, { call }, host, { signal }) =>
    plugin.runWithSubagents(host, signal, agent => executeTool(plugin, call, signal, agent)),
  "tool.wait_with_notice": (plugin, { call, notice }, host, { signal }) => {
    if (!plugin.capabilities.includes("background_inbox") || call.name !== "wait_agent" || !notice) {
      throw new Error("background inbox delivery requires the wait_agent binding");
    }
    return plugin.runWithSubagents(host, signal, agent => executeTool(plugin, call, signal, agent), notice);
  },
  "tool.execute_workspace": (plugin, request, _host, { signal }) =>
    withWorkspace(plugin.ctx, request, signal, agent => executeTool(plugin, request.call, signal, agent)),
  "hook.workspace_context": ({ ctx }, request, _host, { signal }) =>
    withWorkspace(ctx, request, signal, async agent => {
      const assembly = await ctx.systemPrompt.assemble({ agent, scope: agent, signal });
      if (assembly.sections.some(section => section.text) || assembly.contexts.length !== 1
          || assembly.contexts[0].name !== "working-directory:current") {
        throw new Error("DSH prompt contribution is outside the negotiated workspace contract");
      }
      return assembly.contexts.map(context => ({ source: workspaceSource, text: context.text }));
    }),
  "hook.before_tool": async ({ ctx }, request, _host, { signal }) => {
    const decision = await withToolView(ctx, request, signal, (target, exec) =>
      ctx.waterfall(target, events.before_tool, exec, () => ({ kind: "allow" })));
    if (decision.kind === "allow") return { kind: "pass" };
    if (decision.kind === "cancel") return { gate: { kind: "pass" }, cancel_call: true };
    if (decision.kind === "deny") return { kind: "deny", value: decision.reason };
    if (decision.kind === "ask") return { kind: "ask", value: {
      reason: decision.reason ?? "DSH requested approval", replacement: null,
    } };
    throw new Error("unsupported DSH tool decision " + decision.kind);
  },
  "hook.guard_tool": async ({ ctx }, request, _host, { signal }) => {
    const denial = await withToolView(ctx, request, signal, (_target, exec) => ctx.tools.checkGuards(exec));
    return denial && { failed: true, data: denial.reason, code: denial.info?.code };
  },
  "hook.around_tool": async ({ ctx }, request, host, control) => {
    let original;
    let projected;
    const result = await withToolView(ctx, request, control.signal, (target, exec) =>
      ctx.waterfall(target, events.around_tool, exec, async () => {
        const signal = AbortSignal.any([control.signal, exec.signal]);
        const cancel = () => control.cancelHost();
        if (signal.aborted) cancel();
        else signal.addEventListener("abort", cancel, { once: true });
        try {
          original = await host("hook.next", null);
          projected = native(original);
          return projected;
        } finally {
          signal.removeEventListener("abort", cancel);
        }
      }));
    if (result.concludesTurn || result.additionalContexts?.length) {
      throw new Error("DSH wrapper returned effects outside the negotiated tool outcome");
    }
    return result === projected ? original : normalized(result);
  },
  "hook.after_tool": async ({ ctx }, request, _host, { signal }) => {
    const { outcome } = request;
    const decision = await withToolView(ctx, request, signal, (target, exec) =>
      ctx.waterfall(target, events.after_tool, exec, native(outcome), () => ({ kind: "accept" })));
    if (decision.additionalContexts?.length) {
      throw new Error("DSH sourced context requires a source-preserving projection");
    }
    if (decision.kind === "accept") {
      if (Object.hasOwn(decision, "value")) return { ...outcome, data: decision.value };
      if (Object.hasOwn(decision, "content")) return { ...outcome, data: decision.content };
      return null;
    }
    if (decision.kind === "block") return { failed: true, data: decision.feedback };
    throw new Error("unsupported DSH result decision " + decision.kind);
  },
};

function execution(call, signal, agent) {
  return {
    callId: call.id, rootCallId: call.id, name: call.name, arguments: call.arguments,
    signal, agent, token: Symbol(call.id),
  };
}

await serve({
  "runtime.describe": () => 1,
  "plugin.mount": mount,
  "plugin.unmount": unmount,
  "plugin.session_turn_events": ({ instance, event }) => {
    const plugin = mounted.get(instance);
    if (!plugin?.turnEvents) throw new Error("unmounted DSH session observer");
    plugin.turnEvents.settle(event);
  },
  "plugin.call": ({ instance, method, input }, host, control) => {
    const plugin = mounted.get(instance);
    if (plugin?.archive) {
      if (method !== "archive.store") throw new Error("unauthorized method for DSH session archive");
      return plugin.archive(input, host, control.signal);
    }
    if (plugin?.contextOperations) {
      if (!Object.hasOwn(plugin.contextOperations, method)) {
        throw new Error("unauthorized method for DSH context component: " + method);
      }
      return plugin.contextOperations[method](input, host, control);
    }
    const capability = method === "tool.execute_workspace" || method === "hook.workspace_context"
      ? "session_workspace" : method.startsWith("tool.") ? "tool"
        : method === "control.invoke" ? "control" : method.slice("hook.".length);
    if (!plugin?.capabilities.includes(capability) || !Object.hasOwn(operations, method)
        || (method === "tool.execute_with_subagents" && !plugin.runWithSubagents)) {
      throw new Error("unmounted DSH component or unauthorized method " + method);
    }
    return operations[method](plugin, input, host, control);
  },
}, async () => {
  for (const instance of mounted.keys()) await unmount(instance);
}, ["plugin.session_turn_events"], { multiplex: true });
