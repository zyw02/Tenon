import { existsSync, unlinkSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import { createValueCodec } from '../../../interop/node/proxy.mjs';

const EXPECTED_TOOL = 'mcp__dice-tool__roll';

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

export async function startWorker(options = {}) {
  let endpoint;
  let codec;
  let cleanup = 'inactive';
  let specification;
  let toolHook;
  let execute;
  let callSequence = 0;
  const source = options.plugin ?? process.env.AIOS_CLAUDE_PLUGIN;

  function describe() {
    return codec.encode({
      pid: process.pid,
      plugin: 'dice-tool',
      module: source,
      transport: 'claude-code-mod',
      cleanup,
      nativeDependencies: [],
      references: codec.referenceStats(),
      tools: specification && execute ? [{
        name: EXPECTED_TOOL,
        description: specification.description,
        parameters: specification.inputSchema,
        execute,
      }] : [],
    });
  }

  async function mount() {
    if (cleanup === 'active') throw invalidRequest('the Claude Mod is already mounted');
    if (typeof source !== 'string') throw invalidRequest('AIOS_CLAUDE_PLUGIN is required');
    const module = await import(pathToFileURL(source).href);
    if (typeof module.register !== 'function') throw invalidRequest('the Mod has no register function');
    const sessionHooks = [];
    const toolHooks = [];
    const on = (event, ...args) => {
      if (event === 'session.start' && args.length === 1 && typeof args[0] === 'function') {
        sessionHooks.push(args[0]);
        return;
      }
      if (event === 'tool.call' && args.length === 2 && typeof args[1] === 'function') {
        toolHooks.push({ matcher: args[0], handler: args[1] });
        return;
      }
      throw invalidRequest(`unsupported Claude Mod hook: ${event}`);
    };
    module.register(on);
    if (sessionHooks.length !== 1 || toolHooks.length !== 1
      || toolHooks[0].matcher?.tool !== EXPECTED_TOOL) {
      throw invalidRequest('the selected Mod must contain exactly its session.start and roll tool.call hooks');
    }
    toolHook = toolHooks[0].handler;

    const host = new Proxy(Object.create(null), {
      get(_target, property) {
        if (property === 'tool') {
          return {
            register: async spec => {
              if (specification) throw invalidRequest('only one Mod tool may be registered');
              if (spec?.name !== 'roll') throw invalidRequest(`unexpected Mod tool: ${spec?.name}`);
              specification = { ...spec };
              const fullName = EXPECTED_TOOL;
              return {
                tool: fullName,
                dispose: async () => { specification = undefined; },
              };
            },
          };
        }
        throw invalidRequest(`unsupported Claude Mod API used by dice-tool: ${String(property)}`);
      },
    });
    const next = event => event;
    await sessionHooks[0](host, { surface: 'terminal', isInteractive: true, cwd: process.cwd() }, next);
    if (!specification) throw invalidRequest('session.start did not register roll');

    execute = async (args, signal) => {
      const event = {
        ...args,
        tool: EXPECTED_TOOL,
        tool_use_id: `direct-mod-${++callSequence}`,
      };
      const callHost = new Proxy(Object.create(null), {
        get(_target, property) {
          throw invalidRequest(`dice-tool used an out-of-scope API during execution: ${String(property)}`);
        },
      });
      const continuation = () => {
        throw invalidRequest('dice-tool unexpectedly delegated its direct tool.call');
      };
      continuation.signal = signal;
      return toolHook(callHost, event, continuation);
    };
    cleanup = 'active';
    return describe();
  }

  async function unmount() {
    if (cleanup === 'inactive' || cleanup === 'disposed') return describe();
    try {
      const references = execute ? [codec.encode(execute).$aiosRef] : [];
      if (references.length > 0) {
        failReleaseOnce();
        await endpoint.request('interop.reference', 'release', { references }, {
          timeoutMs: 10_000,
        }, '1.0');
      }
      execute = undefined;
      toolHook = undefined;
      specification = undefined;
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
        execute = undefined;
        toolHook = undefined;
        specification = undefined;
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
