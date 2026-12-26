import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import {
  createServiceProxy,
  createValueCodec,
  endpointReferenceStats,
} from '../../../interop/node/proxy.mjs';
import { isSyncToolCallback, toolRootValueSync } from './tool-root-sync.mjs';

const COMPONENT_MODULES = Object.freeze({
  'tool-fs': '@deepseek-ai/dsh-tool-fs',
  'persistent-bash': '@deepseek-ai/dsh-tool-bash-persistent',
  filesystem: '@deepseek-ai/dsh-fs-local',
  'tool-registry-native': '@deepseek-ai/dsh-tool-registry-native',
});
const COMPONENT_SERVICES = Object.freeze({
  'tool-fs': ['dsh.fs', 'dsh.tools', 'dsh.systemPrompt', 'dsh.workingDirectory'],
  'persistent-bash': ['dsh.tools', 'dsh.terminals', 'dsh.workingDirectory'],
  filesystem: [],
  'tool-registry-native': ['dsh.tools.root'],
});
const CONTRACT_VERSION = '1';
const COMPONENT_EXPORTS = Object.freeze({
  filesystem: [{
    service: 'dsh.fs',
    version: 1,
    methods: [
      { name: 'resolve', sync: false },
      { name: 'stat', sync: false },
      { name: 'readText', sync: false },
      { name: 'processPath', sync: true },
    ],
  }],
});
const SERVICE_PROPERTIES = Object.freeze({
  'dsh.fs': 'fs',
  'dsh.tools': 'tools',
  'dsh.tools.root': 'tools',
  'dsh.systemPrompt': 'systemPrompt',
  'dsh.terminals': 'terminals',
  'dsh.workingDirectory': 'workingDirectory',
});
const READ_ONLY_CONFIG = Object.freeze({
  read: true,
  readImage: false,
  write: false,
  edit: false,
  applyPatch: false,
});
const PERSISTENT_BASH_CONFIG = Object.freeze({
  backendType: 'shell',
  timeoutMs: 300_000,
  maxOutputChars: 16_000,
  description: 'Run commands in a persistent bash shell.',
});
const TOOL_REGISTRY_CONFIG = Object.freeze({ allow: ['read'] });

function syncCallback(path, value) {
  if (path.length === 0 || (path[0] === 'dsh.tools.root' && path[1] === 'setRoot')) {
    return toolRootValueSync(path, value);
  }
  const [service, method, , , ...nested] = path;
  if (service === 'dsh.tools' && method === 'register') {
    return isSyncToolCallback(nested);
  }
  return service === 'dsh.systemPrompt' && method === 'section'
    && nested.length === 1 && nested[0] === 'text';
}

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

function connectionOptions() {
  return {
    worker: process.env.AIOS_INTEROP_WORKER,
    socketPath: process.env.AIOS_INTEROP_CONTROL,
    syncSocketPath: process.env.AIOS_INTEROP_SYNC,
    token: process.env.AIOS_INTEROP_TOKEN,
  };
}

async function loadDsh(root, moduleName) {
  if (typeof root !== 'string' || root.length === 0) {
    throw invalidRequest('mount requires AIOS_DSH_ROOT, a dshRoot argument, or payload.dshRoot');
  }
  const require = createRequire(resolve(root, 'package.json'));
  const { Context } = await Promise.resolve().then(() => require('@deepseek-ai/cordis'));
  const plugin = await import(pathToFileURL(require.resolve(moduleName)).href);
  return { Context, plugin };
}

function descriptorsFrom(payload, instance) {
  const required = COMPONENT_SERVICES[instance];
  if (!required) throw invalidRequest(`unsupported DSH component: ${instance}`);
  const descriptors = payload?.descriptors;
  if (!Array.isArray(descriptors)) throw invalidRequest('mount requires a descriptors array');
  const seen = new Set();
  for (const descriptor of descriptors) {
    if (!descriptor || typeof descriptor.service !== 'string'
      || !required.includes(descriptor.service)) {
      throw invalidRequest(`unsupported DSH service descriptor: ${descriptor?.service ?? '<missing>'}`);
    }
    if (seen.has(descriptor.service)) {
      throw invalidRequest(`duplicate DSH service descriptor: ${descriptor.service}`);
    }
    seen.add(descriptor.service);
  }
  for (const service of required) {
    if (!seen.has(service)) throw invalidRequest(`missing DSH service descriptor: ${service}`);
  }
  return descriptors;
}

function exportsFrom(payload, instance) {
  const required = COMPONENT_EXPORTS[instance] ?? [];
  const supplied = payload?.exports ?? [];
  if (!Array.isArray(supplied) || supplied.length !== required.length) {
    throw invalidRequest(`unexpected exports for DSH component: ${instance}`);
  }
  for (let index = 0; index < required.length; index += 1) {
    const expected = required[index];
    const actual = supplied[index];
    if (actual?.service !== expected.service || String(actual?.version) !== String(expected.version)
      || JSON.stringify(actual?.methods) !== JSON.stringify(expected.methods)) {
      throw invalidRequest(`invalid export descriptor for DSH component: ${instance}`);
    }
  }
  return required;
}

function mountDescription(instance, mounted) {
  return {
    instance,
    module: mounted.module,
    callback: mounted.fiber.runtime?.callback?.name,
    config: { ...mounted.config },
    services: mounted.services.slice(),
    exports: (mounted.exports ?? []).map(descriptor => ({
      service: descriptor.service,
      version: descriptor.version,
      methods: descriptor.methods,
    })),
    calls: Object.fromEntries(mounted.calls ?? []),
    fiberState: mounted.fiber.state,
    cleanup: mounted.cleanup,
    ...(mounted.disposeError ? { disposeError: mounted.disposeError } : {}),
  };
}

function isRevokedCleanup(error) {
  return ['dependency_unavailable', 'binding_retired', 'outcome_unknown'].includes(error?.code);
}

export async function startWorker(options = {}) {
  const mounts = new Map();
  let endpoint;
  let shuttingDown = false;
  let dshRoot = options.dshRoot ?? process.env.AIOS_DSH_ROOT ?? process.argv[2];

  async function disposeMounted(mounted) {
    if (!mounted) return;
    mounted.closed = true;
    for (const address of mounted.exportHandlers ?? []) handlers.delete(address);
    let failure;
    for (const disposer of mounted.disposers.splice(0).reverse()) {
      try {
        await disposer();
      } catch (error) {
        failure ??= error;
      }
    }
    try {
      await mounted.ctx.fiber.dispose();
    } catch (error) {
      failure ??= error;
    }
    if (failure) {
      // A dead provider has already removed its side of the registration. Only
      // accept that outcome when Cordis confirms the local fiber is DISPOSED.
      if (isRevokedCleanup(failure) && mounted.fiber.state === 4) {
        mounted.cleanup = 'revoked';
        return;
      }
      mounted.cleanup = 'failed';
      mounted.disposeError = String(failure?.message ?? failure);
      throw failure;
    }
    mounted.cleanup = 'disposed';
  }

  async function mount(payload = {}) {
    if (shuttingDown) throw invalidRequest('worker is shutting down');
    const instance = payload.instance ?? 'tool-fs';
    const descriptors = descriptorsFrom(payload, instance);
    const exports = exportsFrom(payload, instance);
    if (typeof instance !== 'string' || instance.length === 0) {
      throw invalidRequest('mount instance must be a non-empty string');
    }
    if (mounts.has(instance)) throw invalidRequest(`duplicate mount instance: ${instance}`);

    dshRoot = payload.dshRoot ?? dshRoot;
    const { Context, plugin } = await loadDsh(dshRoot, COMPONENT_MODULES[instance]);
    const config = instance === 'persistent-bash'
      ? PERSISTENT_BASH_CONFIG
      : instance === 'filesystem' ? {}
        : instance === 'tool-registry-native' ? TOOL_REGISTRY_CONFIG : READ_ONLY_CONFIG;
    const componentPlugin = instance === 'filesystem' ? plugin.default : plugin;
    const ctx = new Context();
    const services = [];
    const disposers = [];
    const exportHandlers = [];
    let fiber;
    try {
      for (const descriptor of descriptors) {
        const property = SERVICE_PROPERTIES[descriptor.service];
        const proxy = createServiceProxy(endpoint, descriptor, {
          version: CONTRACT_VERSION,
          isSync: syncCallback,
          requestTimeoutMs: instance === 'persistent-bash' ? 305_000 : 30_000,
        });
        if (['dsh.tools', 'dsh.tools.root', 'dsh.systemPrompt'].includes(descriptor.service)) {
          const method = descriptor.service === 'dsh.tools' ? 'register'
            : descriptor.service === 'dsh.tools.root' ? 'setRoot' : 'section';
          const register = proxy[method];
          proxy[method] = (...args) => {
            const disposer = Reflect.apply(register, proxy, args);
            if (typeof disposer === 'function') {
              // Native registration returns a disposer whose lifetime belongs
              // to this mount. Track and invoke it explicitly so failures stay
              // observable instead of disappearing through Cordis logging.
              disposers.push(disposer);
            }
            return disposer;
          };
        }
        ctx.provide(property, proxy);
        services.push(descriptor.service);
      }
      fiber = await ctx.plugin(componentPlugin, { ...config });
      if (fiber.state !== 2) {
        await fiber.dispose();
        throw new Error(`${instance} did not activate with the supplied native service proxies`);
      }
      const calls = new Map();
      const codecs = new Map();
      for (const descriptor of exports) {
        const target = ctx[SERVICE_PROPERTIES[descriptor.service]];
        for (const method of descriptor.methods) {
          const address = `${descriptor.service}.${method.name}`;
          if (typeof target?.[method.name] !== 'function') {
            throw invalidRequest(`native export is unavailable: ${address}`);
          }
          const codec = createValueCodec(endpoint, {
            isSync: method.sync,
            requestTimeoutMs: 30_000,
          });
          codecs.set(address, codec);
          exportHandlers.push(address);
          handlers.set(address, (payload, requestContext) => {
            if (requestContext.version !== String(descriptor.version)) {
              throw invalidRequest(`unsupported ${descriptor.service} contract version`);
            }
            if (requestContext.sync !== method.sync) {
              throw invalidRequest(`${address} used the wrong transport channel`);
            }
            if (!payload || !Array.isArray(payload.args)) {
              throw invalidRequest(`${address} requires an args array`);
            }
            calls.set(address, (calls.get(address) ?? 0) + 1);
            const args = payload.args.map(value => codec.decode(value));
            const result = Reflect.apply(target[method.name], target, args);
            if (method.sync) {
              if (result !== null && typeof result === 'object' && typeof result.then === 'function') {
                throw invalidRequest(`${address} returned a Promise on the sync contract`);
              }
              return codec.encode(result);
            }
            return Promise.resolve(result).then(value => codec.encode(value));
          });
        }
      }
      const mounted = {
        ctx,
        fiber,
        services,
        exports,
        calls,
        codecs,
        exportHandlers,
        module: COMPONENT_MODULES[instance],
        config: { ...config },
        supportPlugins: [],
        disposers,
        cleanup: 'active',
        closed: false,
      };
      mounts.set(instance, mounted);
      return mountDescription(instance, mounted);
    } catch (error) {
      for (const address of exportHandlers) handlers.delete(address);
      await ctx.fiber.dispose().catch(() => {});
      throw error;
    }
  }

  async function unmount(payload = {}) {
    const instance = typeof payload === 'string' ? payload : payload.instance;
    if (typeof instance !== 'string' || !mounts.has(instance)) {
      throw invalidRequest(`unknown mount instance: ${instance ?? '<missing>'}`);
    }
    const mounted = mounts.get(instance);
    await disposeMounted(mounted);
    mounts.delete(instance);
    return mountDescription(instance, mounted);
  }

  function describe() {
    return {
      pid: process.pid,
      mounts: [...mounts].map(([instance, mounted]) => mountDescription(instance, mounted)),
      nativeDependencies: [...mounts.values()].flatMap(mounted => mounted.supportPlugins.slice()),
      references: endpointReferenceStats(endpoint),
    };
  }

  async function disposeAll() {
    const instances = [...mounts.keys()].reverse();
    const results = await Promise.allSettled(instances.map(instance => unmount({ instance })));
    const errors = results.filter(result => result.status === 'rejected').map(result => result.reason);
    if (errors.length > 0) throw new AggregateError(errors, 'failed to dispose DSH mounts');
  }

  async function shutdown() {
    if (!shuttingDown) {
      shuttingDown = true;
      await disposeAll();
      setImmediate(() => {
        void endpoint.close();
      });
    }
    return describe();
  }

  const handlers = new Map(Object.entries({
    'adapter.dsh.worker.mount': mount,
    'adapter.dsh.worker.unmount': unmount,
    'adapter.dsh.worker.describe': describe,
    'adapter.dsh.worker.shutdown': shutdown,
  }));

  endpoint = await connectEndpoint({
    ...connectionOptions(),
    ...options.connection,
    handlers,
    onClose(error) {
      options.onClose?.(error);
      if (!shuttingDown) {
        shuttingDown = true;
        void disposeAll().catch(disposeError => {
          process.stderr.write(`DSH worker cleanup failed: ${disposeError.message}\n`);
        });
      }
    },
  });
  return { endpoint, mount, unmount, describe, shutdown };
}

const isMain = process.argv[1]
  && import.meta.url === pathToFileURL(resolve(process.argv[1])).href;
if (isMain) {
  try {
    await startWorker();
  } catch (error) {
    process.stderr.write(`DSH worker startup failed: ${error.stack ?? error}\n`);
    process.exitCode = 1;
  }
}
