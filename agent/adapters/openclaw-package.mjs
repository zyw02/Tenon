// Load an installed OpenClaw package through the pinned release's native registry.
import { AsyncLocalStorage } from "node:async_hooks";
import { Console } from "node:console";
import { readFile, realpath } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { openClawContextOperations } from "./openclaw-context.mjs";
import { openClawDelegation } from "./openclaw-delegation.mjs";
import { openClawControlOperations } from "./openclaw-control.mjs";
import { openClawNotifications, openClawHookOperations } from "./openclaw-hook-operations.mjs";
import { openClawToolOperations } from "./openclaw-tool-operations.mjs";
import { serve } from "./peer.mjs";

const [openclawRoot, descriptorPath] = process.argv.slice(2);
const version = "2026.12.4";
const supportedRegistryFields = new Set(["plugins", "pluginRuntimeArtifacts", "diagnostics", "tools", "typedHooks",
  "commands", "sessionActions"]);
const log = new Console(process.stderr);
globalThis.console = log;

const readJson = async path => JSON.parse(await readFile(path, "utf8"));

function unsupportedRegistrations(registry, contextProjection) {
  return Object.entries(registry).filter(([name, value]) => {
    if (supportedRegistryFields.has(name) || value == null || (name === "contextEngines" && contextProjection)) return false;
    if (value instanceof Map || value instanceof Set) return value.size > 0;
    return typeof value === "object" && Object.keys(value).length > 0;
  }).map(([name]) => name);
}

async function endedTranscriptReader(dist) {
  const [hooks, limits, serialization] = await Promise.all([
    import(dist("hooks-tX-xpZKw.mjs")),
    import(dist("session-accessor.sqlite-visible-cursor-CWhnCe4q.mjs")),
    import(dist("session-utils.fs-C1yfF-r-.mjs")),
  ]);
  const { n: attachSessionEndTranscriptSource } = hooks;
  const { i: maxMessageLimit, l: normalizeLimit, r: maxByteLimit } = limits;
  const { t: capArrayByJsonBytes } = serialization;
  return (context, messages) => attachSessionEndTranscriptSource(context, {
    available: true,
    async readTail(options) {
      const maxMessages = normalizeLimit(options.maxMessages, 1, maxMessageLimit, "maxMessages");
      const maxBytes = normalizeLimit(options.maxBytes, 1024, Math.min(maxByteLimit, 8 * 1024 * 1024), "maxBytes");
      const { items, bytes } = capArrayByJsonBytes(messages.slice(-maxMessages), maxBytes);
      const tail = bytes <= maxBytes ? structuredClone(items) : [];
      return { messages: tail, totalMessages: messages.length, truncated: tail.length < messages.length };
    },
  });
}

let instance;
let loading;

async function load() {
  const host = await readJson(join(openclawRoot, "package.json"));
  if (host.name !== "openclaw" || host.version !== version) throw new Error("unsupported OpenClaw host version");
  const { id, root, config: pluginConfig, optionalTools = [], allowConversationAccess = false, allowModelRequest = false,
    contextProjection, contextTranscript, turnTools = false, delegateTools = [],
    toolDelegation = false, ...unknown } =
    await readJson(descriptorPath);
  if (typeof id !== "string" || !id || typeof root !== "string" || !root || Object.keys(unknown).length
      || !Array.isArray(optionalTools) || optionalTools.some(name => typeof name !== "string")
      || (contextProjection !== undefined && (typeof contextProjection !== "string" || !contextProjection))
      || !Array.isArray(delegateTools) || new Set(delegateTools).size !== delegateTools.length
      || delegateTools.some(name => typeof name !== "string" || !name)
      || ((toolDelegation || delegateTools.length) && !turnTools)
      || typeof toolDelegation !== "boolean"
      || typeof allowModelRequest !== "boolean"
      || typeof turnTools !== "boolean"
      || typeof allowConversationAccess !== "boolean") {
    throw new Error("invalid OpenClaw package descriptor");
  }
  if (contextTranscript !== undefined
      && (!contextProjection || typeof contextTranscript?.directory !== "string" || !contextTranscript.directory
        || typeof contextTranscript.consumer !== "string" || !contextTranscript.consumer
        || (contextTranscript.maintain !== undefined && typeof contextTranscript.maintain !== "boolean")
        || (contextTranscript.complete !== undefined && typeof contextTranscript.complete !== "boolean")
        || (contextTranscript.compact !== undefined && typeof contextTranscript.compact !== "boolean")
        || Object.keys(contextTranscript).some(key => !["directory", "consumer", "maintain", "complete", "compact"].includes(key)))) {
    throw new Error("invalid OpenClaw transcript descriptor");
  }
  const rootDir = await realpath(resolve(dirname(descriptorPath), root));
  const manifest = await readJson(join(rootDir, "openclaw.plugin.json"));
  if (manifest.id !== id) throw new Error("OpenClaw package manifest identity differs from the descriptor");
  const dist = file => pathToFileURL(join(openclawRoot, "dist", file));
  const { acquirePluginRegistryWithInternalOverrides } = await import(dist("loader-runtime-load-B0nq11Lh.mjs"));
  const { t: createRuntimeLogging } = await import(dist("runtime-logging-zBQCRObg.mjs"));
  const config = { plugins: { allow: [id], load: { paths: [rootDir] },
    entries: { [id]: { enabled: true, config: pluginConfig, hooks: { allowConversationAccess, allowModelRequest } } },
    ...(contextProjection ? { slots: { contextEngine: contextProjection } } : {}),
  } };
  // Bind only AIOS-owned configuration. Host runtime families such as model
  // auth, Gateway and delegation must be projected before a package can use them.
  const unavailable = (family, offered = {}) => new Proxy(Object.freeze(offered), {
    get(target, key, receiver) {
      if (Object.hasOwn(target, key)) return Reflect.get(target, key, receiver);
      throw new Error(`unsupported OpenClaw runtime ${family}.${String(key)}`);
    },
  });
  const runtime = Object.fromEntries([
    "agent", "channel", "decisions", "events", "gateway", "hooks", "imageGeneration", "llm", "logging",
    "media", "mediaUnderstanding", "modelAuth", "modelConfig", "musicGeneration", "nodes", "sandbox",
    "skills", "state", "subagent", "system", "tts", "videoGeneration", "webSearch", "worktrees",
  ].map(family => [family, unavailable(family)]));
  const completionScope = contextTranscript?.complete ? new AsyncLocalStorage() : undefined;
  const delegation = toolDelegation || delegateTools.length ? openClawDelegation() : undefined;
  Object.assign(runtime, {
    ...(delegation && {
      subagent: unavailable("subagent", delegation.methods),
      agent: unavailable("agent", { session: unavailable("agent.session", {
        getSessionEntryAsync: delegation.readChildSession,
      }) }),
    }),
    version, capabilities: [], logging: createRuntimeLogging(),
    ...(completionScope && { llm: unavailable("llm", {
      async complete(params) {
        const completion = completionScope.getStore();
        if (!completion) throw new Error("OpenClaw model completion requires the active context engine capability");
        return completion.complete(params);
      },
    }) }),
    config: unavailable("config", { current: () => structuredClone(config) }),
  });
  const held = await acquirePluginRegistryWithInternalOverrides({
    config, onlyPluginIds: [id], cache: false, activate: false, runtimeSideEffects: true, throwOnLoadError: true,
    logger: { info: log.info, warn: log.warn, error: log.error, debug() {} },
  }, { runtime });
  let context;
  const release = async () => {
    try { await context?.dispose(); }
    finally { await held.release(); }
  };
  try {
    const { registry } = held;
    const record = registry.plugins.find(record => record.id === id);
    if (record?.status !== "loaded" || record.rootDir !== rootDir) {
      throw new Error("OpenClaw did not load the requested package: " + id);
    }
    const errors = registry.diagnostics.filter(item => item.pluginId === id &&
      (item.level === "error" || /typed hook .* (blocked by|ignores tool matcher)/.test(item.message)
        || /typed hook "(?:agent_end|before_model_request)" blocked because/.test(item.message)
        || /typed hook "before_model_request" ignored: it is off by default/.test(item.message)));
    if (errors.length) throw new Error(errors.map(item => item.message).join(" | "));
    const unsupported = unsupportedRegistrations(registry, contextProjection);
    if (unsupported.length) throw new Error("unsupported OpenClaw registrations: " + unsupported.join(", "));
    const { capabilities, methods } = await openClawToolOperations(registry.tools, config, optionalTools, turnTools, delegation, delegateTools);
    if (registry.typedHooks.length) {
      const { createHookRunner } = await import(dist("hooks-CV9dAfJu.mjs"));
      const attachEndedTranscript = allowConversationAccess
        && registry.typedHooks.some(hook => hook.hookName === "session_end")
        ? await endedTranscriptReader(dist) : undefined;
      const hooks = openClawHookOperations(createHookRunner, registry.typedHooks, {
        attachEndedTranscript, gatewayConfig: config,
      });
      capabilities.push(...hooks.capabilities);
      Object.assign(methods, hooks.methods);
    }
    context = contextProjection ? await openClawContextOperations(registry, contextProjection, config,
      openclawRoot, contextTranscript && { ...contextTranscript,
        directory: resolve(dirname(descriptorPath), contextTranscript.directory) }, completionScope) : undefined;
    if (context) {
      Object.assign(methods, context.methods);
      capabilities.push(...context.capabilities);
    }
    if (registry.commands.length || registry.sessionActions.length) {
      Object.assign(methods, await openClawControlOperations(registry, config, openclawRoot, context?.controlTarget));
      capabilities.push("control");
    }
    if (!capabilities.length) throw new Error("OpenClaw package provided no supported capabilities");
    return { capabilities, methods, release };
  } catch (error) {
    try { await release(); }
    catch (cleanup) { throw new Error(`${error.message}; release failed: ${cleanup.message}`, { cause: error }); }
    throw error;
  }
}

await serve({
  describe: async () => {
    instance = await (loading ??= load());
    return instance.capabilities;
  },
  ...Object.fromEntries(["tool.list", "tool.execute", "tool.names", "tool.prepare", "tool.execute_turn", "tool.release",
    "delegate.describe", "tool.execute_delegated",
    "hook.before_prompt", "hook.before_model_transport", "hook.before_tool", "hook.after_tool", "hook.before_finish",
    ...openClawNotifications,
    "hook.before_session_reset", "hook.session_end",
    "hook.gateway_start", "hook.gateway_drain", "hook.gateway_stop",
    "context.describe", "context.project", "context.commit", "context.maintain", "context.compact", "control.list", "control.invoke"].map(method => [method, (...args) => {
    if (!Object.hasOwn(instance.methods, method)) throw new Error("unsupported OpenClaw adapter method " + method);
    return instance.methods[method](...args);
  }])),
}, async () => await instance?.release(), openClawNotifications);
