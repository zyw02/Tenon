import { existsSync, unlinkSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import { dirname, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import { createValueCodec } from '../../../interop/node/proxy.mjs';

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

function failReleaseOnce() {
  const file = process.env.AIOS_DIRECT_TOOL_TEST_RELEASE_FAIL_ONCE;
  if (file && existsSync(file)) {
    unlinkSync(file);
    throw Object.assign(new Error('injected release failure'), {
      code: 'dependency_unavailable',
      stage: 'transport',
      started: false,
    });
  }
}

function connectionOptions() {
  return {
    worker: process.env.AIOS_INTEROP_WORKER,
    socketPath: process.env.AIOS_INTEROP_CONTROL,
    syncSocketPath: process.env.AIOS_INTEROP_SYNC,
    token: process.env.AIOS_INTEROP_TOKEN,
  };
}

async function pluginIdentity(source) {
  const manifest = resolve(dirname(source), '../.claude-plugin/plugin.json');
  const value = JSON.parse(await readFile(manifest, 'utf8'));
  if (typeof value.name !== 'string' || !/^[a-z0-9][a-z0-9-]*$/.test(value.name)) {
    throw invalidRequest('the Claude Mod manifest has no valid plugin name');
  }
  return value.name;
}

export async function startWorker(options = {}) {
  let endpoint;
  let codec;
  let cleanup = 'inactive';
  let plugin = 'dice-tool';
  let acceptingHooks = false;
  let hookSequence = 0;
  const hooks = [];
  const tools = new Map();
  const source = options.plugin ?? process.env.AIOS_CLAUDE_PLUGIN;

  function describe() {
    return codec.encode({
      pid: process.pid,
      plugin,
      module: source,
      transport: 'claude-code-mod',
      cleanup,
      nativeDependencies: [],
      references: codec.referenceStats(),
      tools: [...tools.values()].map(entry => ({
        name: entry.name,
        description: entry.spec.description,
        parameters: entry.spec.inputSchema,
      })),
      hooks: hooks.map(hook => ({
        id: hook.id,
        event: hook.event,
        matcher: hook.matcher ?? null,
        handler: hook.handler,
        catchHandler: hook.catchHandler ?? null,
      })),
    });
  }

  async function registerTool(spec) {
    if (cleanup !== 'active' && cleanup !== 'inactive') {
      throw invalidRequest('the Claude Mod is not accepting tool registrations');
    }
    if (!spec || typeof spec.name !== 'string' || !/^[a-zA-Z0-9_-]+$/.test(spec.name)
      || typeof spec.description !== 'string' || !spec.inputSchema
      || typeof spec.inputSchema !== 'object' || Array.isArray(spec.inputSchema)) {
      throw invalidRequest('Claude tool.register requires name, description, and inputSchema');
    }
    if (Object.keys(spec).some(key => !['name', 'description', 'inputSchema'].includes(key))) {
      throw invalidRequest('Claude tool traits are outside the direct Mod tool subset');
    }
    const name = `mcp__${plugin}__${spec.name}`;
    const description = codec.encode({
      transport: 'claude-code-mod',
      sessionScoped: true,
      tools: [{ name, description: spec.description, parameters: spec.inputSchema }],
    });
    await endpoint.request('claudeCode.mod.directTool', 'register', { description }, {
      timeoutMs: 30_000,
      parentRequestId: null,
    }, '1');
    const entry = { name, spec: { ...spec }, active: true };
    const previous = tools.get(name);
    if (previous) previous.active = false;
    tools.set(name, entry);
    return {
      tool: name,
      dispose: async () => {
        if (!entry.active) return;
        entry.active = false;
        if (tools.get(name) !== entry) return;
        await endpoint.request('claudeCode.mod.directTool', 'unregister', { name }, {
          timeoutMs: 10_000,
          parentRequestId: null,
        }, '1');
        tools.delete(name);
      },
    };
  }

  function unsupportedHost(label) {
    return new Proxy(Object.create(null), {
      get(_target, property) {
        throw invalidRequest(`unsupported Claude Mod API ${label}.${String(property)}`);
      },
    });
  }

  function hostFor(event) {
    if (event === 'session.start') return { tool: { register: registerTool } };
    return unsupportedHost(event);
  }

  function continuation(callback, signal, event, state, failure) {
    let called = state?.called ?? false;
    let result;
    const fallbackSignal = signal ?? new AbortController().signal;
    const next = async updated => {
      if (called && !failure) {
        throw invalidRequest('repeated Claude next calls are outside the supported subset');
      }
      called = true;
      if (!callback) {
        if (event === 'session.start') return { cwd: event.cwd };
        throw invalidRequest('a direct Claude tool.call invocation has no downstream continuation');
      }
      if (typeof callback === 'string') {
        result = await endpoint.request('claudeCode.mod.directTool', 'continue', {
          token: callback,
          event: updated ?? event,
        }, { timeoutMs: 30_000 }, '1');
        return result;
      }
      result = await callback(updated ?? event);
      return result;
    };
    next.signal = fallbackSignal;
    next.event = event;
    next.error = state?.error;
    Object.defineProperty(next, 'called', { get: () => called });
    return { next, delegated: () => result };
  }

  function hookWrapper(hook, failure = false) {
    return async (event, nextCallback, signal, state) => {
      const { next, delegated } = continuation(nextCallback, signal, event, state, failure);
      const original = failure ? hook.failure : hook.original;
      const outcome = await original(hostFor(hook.event), event, next);
      if (outcome === delegated() && delegated() !== undefined) {
        return { __claudeCodeModDelegated: true, result: outcome };
      }
      return outcome;
    };
  }

  function on(event, ...args) {
    if (!acceptingHooks) throw invalidRequest('late Claude Mod hook registration is not supported');
    let hook;
    if (event === 'session.start' && args.length === 1 && typeof args[0] === 'function') {
      hook = { event, original: args[0], matcher: null };
    } else if (event === 'tool.call' && args.length === 2 && typeof args[1] === 'function') {
      const matcher = args[0];
      if (!matcher || typeof matcher.tool !== 'string' || matcher.tool.length === 0
        || Object.keys(matcher).some(key => key !== 'tool')) {
        throw invalidRequest('only an exact Claude tool.call tool matcher is supported');
      }
      hook = { event, original: args[1], matcher: { tool: matcher.tool } };
    } else {
      throw invalidRequest(`unsupported Claude Mod hook: ${event}`);
    }
    hook.id = `hook-${++hookSequence}`;
    hook.handler = hookWrapper(hook);
    const registration = {
      catch(handler) {
        if (hook.failure || !acceptingHooks) {
          throw invalidRequest('a Claude hook catch handler must be installed once during register');
        }
        if (typeof handler !== 'function') throw invalidRequest('hook catch requires a function');
        hook.failure = handler;
        hook.catchHandler = hookWrapper(hook, true);
      },
    };
    hooks.push(hook);
    return registration;
  }

  async function mount() {
    if (cleanup === 'active') throw invalidRequest('the Claude Mod is already mounted');
    if (typeof source !== 'string') throw invalidRequest('AIOS_CLAUDE_PLUGIN is required');
    plugin = await pluginIdentity(source);
    const module = await import(pathToFileURL(source).href);
    if (typeof module.register !== 'function') throw invalidRequest('the Mod has no register function');
    acceptingHooks = true;
    try {
      await module.register(on, {});
    } finally {
      acceptingHooks = false;
    }
    cleanup = 'active';
    return describe();
  }

  async function unmount() {
    if (cleanup === 'inactive' || cleanup === 'disposed') return describe();
    try {
      const references = hooks.flatMap(hook => [hook.handler, hook.catchHandler])
        .filter(Boolean)
        .map(handler => codec.encode(handler).$aiosRef);
      if (references.length > 0) {
        failReleaseOnce();
        await endpoint.request('interop.reference', 'release', { references }, {
          timeoutMs: 10_000,
          parentRequestId: null,
        }, '1.0');
      }
      hooks.length = 0;
      tools.clear();
      cleanup = 'disposed';
      return describe();
    } catch (error) {
      cleanup = 'failed';
      throw error;
    }
  }

  async function shutdown() {
    await unmount();
    setImmediate(() => { void endpoint.close(); });
    return describe();
  }

  const handlers = {
    'adapter.dsh.worker.mount': mount,
    'adapter.dsh.worker.unmount': unmount,
    'adapter.dsh.worker.describe': describe,
    'adapter.dsh.worker.shutdown': shutdown,
  };
  endpoint = await connectEndpoint({
    ...connectionOptions(),
    ...options.connection,
    handlers,
    onClose(error) {
      options.onClose?.(error);
      if (cleanup === 'active') {
        hooks.length = 0;
        tools.clear();
        cleanup = 'disposed';
      }
    },
  });
  codec = createValueCodec(endpoint);
  return { endpoint, mount, unmount, describe, shutdown };
}

const isMain = process.argv[1]
  && import.meta.url === pathToFileURL(resolve(process.argv[1])).href;
if (isMain) {
  try {
    await startWorker();
  } catch (error) {
    process.stderr.write(`Claude Mod worker startup failed: ${error.stack ?? error}\n`);
    process.exitCode = 1;
  }
}
