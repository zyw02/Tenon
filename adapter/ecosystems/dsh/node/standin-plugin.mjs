import { existsSync, unlinkSync } from 'node:fs';
import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import {
  createValueCodec,
  describeService,
  endpointReferenceStats,
} from '../../../interop/node/proxy.mjs';
import { toolRootValueSync } from './tool-root-sync.mjs';

export const name = 'aios-dsh-standin';
export const inject = ['fs', 'tools', 'systemPrompt', 'terminals', 'workingDirectory'];

const DEFAULT_VERSION = '1';
const SERVICE_SPECS = Object.freeze({
  'dsh.fs': {
    property: 'fs',
    methods: [
      ['resolve', false],
      ['stat', false],
      ['readText', false],
      ['processPath', true],
    ],
  },
  'dsh.tools': {
    property: 'tools',
    methods: [['register', true]],
  },
  'dsh.tools.root': {
    property: 'tools',
    methods: [['setRoot', true]],
  },
  'dsh.systemPrompt': {
    property: 'systemPrompt',
    methods: [['section', true], ['getSectionOrder', true]],
  },
  'dsh.terminals': {
    property: 'terminals',
    methods: [
      ['spawn', false],
      ['startSend', true],
      ['read', true],
      ['kill', false],
      ['list', true],
    ],
  },
  'dsh.workingDirectory': {
    property: 'workingDirectory',
    methods: [['ensure', false]],
  },
});

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

/** Restore B's exact ToolDefinition objects after A's native root selects them. */
function preserveToolIdentity(root) {
  let registrations;
  const canonical = (tool, scope) => {
    if (!tool || !registrations) return tool;
    return registrations.get(tool.name, scope) ?? tool;
  };
  return {
    register: (...args) => root.register(...args),
    include(registry) {
      registrations = registry;
      return root.include(registry);
    },
    get: (name, scope) => canonical(root.get(name, scope), scope),
    getAll: scope => root.getAll(scope).map(tool => canonical(tool, scope)),
  };
}

function connectionConfig(config) {
  for (const key of ['worker', 'socketPath', 'syncSocketPath', 'token']) {
    if (typeof config[key] !== 'string' || config[key].length === 0) {
      throw new Error(`dsh-standin: config.${key} must be a non-empty string`);
    }
  }
  if (config.version !== undefined && (typeof config.version !== 'string' || config.version.length === 0)) {
    throw new Error('dsh-standin: config.version must be a non-empty string');
  }
  return {
    worker: config.worker,
    socketPath: config.socketPath,
    syncSocketPath: config.syncSocketPath,
    token: config.token,
  };
}

function serviceDescriptors(ctx, version) {
  return Object.entries(SERVICE_SPECS).map(([service, spec]) => {
    const object = ctx[spec.property];
    const syncMethods = new Set(spec.methods.filter(([, sync]) => sync).map(([method]) => method));
    const described = describeService(service, object, { version, syncMethods });
    const available = new Set(described.methods.map(method => method.name));
    for (const [method] of spec.methods) {
      if (!available.has(method) || typeof object[method] !== 'function') {
        throw new Error(`dsh-standin: native ${spec.property}.${method} is unavailable`);
      }
    }
    return {
      service,
      version,
      methods: spec.methods.map(([method, sync]) => ({ name: method, sync })),
      props: {},
    };
  });
}

/** Export only the native DSH service methods used by the read-only worker. */
export async function apply(ctx, config = {}) {
  const version = config.version ?? DEFAULT_VERSION;
  const connection = connectionConfig(config);
  const descriptors = serviceDescriptors(ctx, version);
  let endpoint;
  let closed = false;

  ctx.effect(() => () => {
    closed = true;
    return endpoint?.close();
  }, 'aios-dsh-standin.endpoint');

  const codecs = new Map();
  const calls = new Map();
  const handlers = {
    'adapter.dsh.standin.describe': () => ({
      pid: process.pid,
      identity: endpoint.identity,
      services: descriptors,
      nativeDependencies: inject.slice(),
      calls: Object.fromEntries(calls),
      visibleTools: (() => {
        try {
          return ctx.tools.getAll().map(tool => tool.name).sort();
        } catch (error) {
          return { error: String(error?.message ?? error) };
        }
      })(),
      references: endpointReferenceStats(endpoint),
    }),
  };

  for (const [service, spec] of Object.entries(SERVICE_SPECS)) {
    for (const [method, sync] of spec.methods) {
      handlers[`${service}.${method}`] = (payload, requestContext) => {
        const address = `${service}.${method}`;
        if (closed) throw invalidRequest('standin is shutting down');
        if (requestContext.version !== version) {
          throw invalidRequest(`unsupported ${service} contract version: ${requestContext.version}`);
        }
        if (requestContext.sync !== sync) {
          throw invalidRequest(`${service}.${method} used the wrong transport channel`);
        }
        if (!payload || !Array.isArray(payload.args)) {
          throw invalidRequest(`${service}.${method} requires an args array`);
        }
        let codec = codecs.get(address);
        if (!codec) {
          const callbackTimeoutMs = address === 'dsh.tools.register'
            || address.startsWith('dsh.terminals.') ? 305_000 : 30_000;
          codec = createValueCodec(endpoint, {
            isSync: address === 'dsh.tools.root.setRoot' ? toolRootValueSync : sync,
            requestTimeoutMs: callbackTimeoutMs,
          });
          codecs.set(address, codec);
        }
        const args = payload.args.map(value => codec.decode(value));
        if (address === 'dsh.tools.root.setRoot') args[0] = preserveToolIdentity(args[0]);
        const target = ctx[spec.property];
        calls.set(address, (calls.get(address) ?? 0) + 1);
        if (address === 'dsh.fs.readText') {
          const stopFile = process.env.AIOS_DSH_TEST_STOP_BEFORE_READ;
          // Test-only fault injection. It is inert unless the scenario creates
          // this exact file, and stops only while that fs request is in flight.
          if (stopFile && existsSync(stopFile)) {
            unlinkSync(stopFile);
            process.kill(process.pid, 'SIGSTOP');
          }
        }
        if (address === 'dsh.terminals.startSend') {
          const stopFile = process.env.AIOS_DSH_TEST_STOP_BEFORE_TERMINAL_SEND;
          if (stopFile && existsSync(stopFile)) {
            unlinkSync(stopFile);
            process.kill(process.pid, 'SIGSTOP');
          }
        }
        const result = Reflect.apply(target[method], target, args);
        if (sync) {
          // Cordis AsyncDisposable is callable and PromiseLike; it is a
          // legitimate synchronous disposer, not a Promise result.
          if (result !== null && typeof result === 'object' && typeof result.then === 'function') {
            throw invalidRequest(`${service}.${method} returned a Promise on the sync contract`);
          }
          let outcome = address === 'dsh.tools.register' && typeof result === 'function'
            ? (...args) => {
              const failFile = process.env.AIOS_DSH_TEST_DISPOSE_ERROR;
              // Test-only disposal fault. It is inert without this exact file.
              if (failFile && existsSync(failFile)) {
                unlinkSync(failFile);
                throw new Error('injected disposer failure');
              }
              return result(...args);
            }
            : result;
          return codec.encode(outcome);
        }
        return Promise.resolve(result).then(value => codec.encode(value));
      };
    }
  }

  endpoint = await connectEndpoint({
    ...connection,
    handlers,
    onClose: config.onClose,
  });
}
