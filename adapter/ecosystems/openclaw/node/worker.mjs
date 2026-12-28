import { existsSync, unlinkSync } from 'node:fs';
import { createRequire, registerHooks } from 'node:module';
import { resolve } from 'node:path';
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

async function loadDefinition(root, source) {
  if (typeof root !== 'string' || typeof source !== 'string') {
    throw invalidRequest('AIOS_OPENCLAW_ROOT and AIOS_OPENCLAW_PLUGIN are required');
  }
  const entryUrl = pathToFileURL(source).href;
  const require = createRequire(resolve(root, 'package.json'));
  const sdkUrl = pathToFileURL(require.resolve('openclaw/plugin-sdk/plugin-entry')).href;
  const hooks = registerHooks({
    resolve(specifier, context, nextResolve) {
      if (specifier === 'openclaw/plugin-sdk/plugin-entry' && context.parentURL === entryUrl) {
        return { url: sdkUrl, shortCircuit: true };
      }
      return nextResolve(specifier, context);
    },
  });
  try {
    return (await import(entryUrl)).default;
  } finally {
    hooks.deregister();
  }
}

export async function startWorker(options = {}) {
  let endpoint;
  let codec;
  let definition;
  let cleanup = 'inactive';
  let tools = [];
  const source = options.plugin ?? process.env.AIOS_OPENCLAW_PLUGIN;
  const root = options.openclawRoot ?? process.env.AIOS_OPENCLAW_ROOT;

  function describe() {
    return codec.encode({
      pid: process.pid,
      plugin: definition?.id ?? 'correlation-id-generator',
      module: source,
      cleanup,
      nativeDependencies: [],
      references: codec.referenceStats(),
      tools: tools.map(({ tool, options }) => ({
        name: tool.name,
        description: tool.description,
        parameters: tool.parameters,
        options: options ?? null,
        execute: tool.execute,
      })),
    });
  }

  async function mount() {
    if (cleanup === 'active') throw invalidRequest('the OpenClaw plugin is already mounted');
    definition = await loadDefinition(root, source);
    if (!definition || typeof definition.register !== 'function') {
      throw invalidRequest('the OpenClaw entry has no register function');
    }
    const registered = [];
    const api = new Proxy(Object.create(null), {
      get(_target, property) {
        if (property === 'registerTool') {
          return (tool, options) => {
            if (!tool || typeof tool.name !== 'string' || tool.name.length === 0
              || typeof tool.execute !== 'function') {
              throw invalidRequest('OpenClaw registerTool requires one concrete executable tool');
            }
            if (options !== undefined) {
              throw invalidRequest('OpenClaw registerTool options are outside the concrete-tool subset');
            }
            if (registered.some(entry => entry.tool.name === tool.name)) {
              throw invalidRequest(`duplicate OpenClaw tool: ${tool.name}`);
            }
            const entry = {
              tool: { ...tool, execute: tool.execute.bind(tool) },
              options: null,
            };
            const description = codec.encode({ tools: [entry.tool] });
            endpoint.requestSync('openclaw.directTool', 'register', { description }, {
              timeoutMs: 30_000,
              parentRequestId: null,
            }, '1');
            registered.push(entry);
          };
        }
        throw invalidRequest(`unsupported OpenClaw API used by the selected plugin: ${String(property)}`);
      },
    });
    await definition.register(api);
    tools = registered;
    cleanup = 'active';
    return describe();
  }

  async function unmount() {
    if (cleanup === 'inactive' || cleanup === 'disposed') return describe();
    try {
      const references = tools.map(({ tool }) => codec.encode(tool.execute).$aiosRef);
      if (references.length > 0) {
        failReleaseOnce();
        await endpoint.request('interop.reference', 'release', { references }, {
          timeoutMs: 10_000,
        }, '1.0');
      }
      tools = [];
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
        tools = [];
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
    process.stderr.write(`OpenClaw worker startup failed: ${error.stack ?? error}\n`);
    process.exitCode = 1;
  }
}
