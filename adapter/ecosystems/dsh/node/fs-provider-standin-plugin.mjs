import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import { createValueCodec, endpointReferenceStats } from '../../../interop/node/proxy.mjs';

export const name = 'aios-dsh-fs-provider-standin';
export const inject = [];

const FS_DESCRIPTOR = Object.freeze({
  service: 'dsh.fs',
  version: '1',
  methods: Object.freeze([
    Object.freeze({ name: 'resolve', sync: false }),
    Object.freeze({ name: 'stat', sync: false }),
    Object.freeze({ name: 'readText', sync: false }),
    Object.freeze({ name: 'processPath', sync: true }),
  ]),
});

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

function connectionConfig(config) {
  for (const key of ['worker', 'socketPath', 'syncSocketPath', 'token']) {
    if (typeof config[key] !== 'string' || config[key].length === 0) {
      throw new Error(`fs-provider-standin: config.${key} must be a non-empty string`);
    }
  }
  return {
    worker: config.worker,
    socketPath: config.socketPath,
    syncSocketPath: config.syncSocketPath,
    token: config.token,
  };
}

function signalArgument(method, args) {
  if (method === 'resolve') return args[1]?.signal;
  if (method === 'stat' || method === 'readText') return args[1];
  return undefined;
}

/** Provide only ctx.fs; native B tool-fs and every other component stay intact. */
export async function apply(ctx, config = {}) {
  const connection = connectionConfig(config);
  const calls = new Map();
  const codecs = new Map();
  let endpoint;
  let closed = false;

  async function withSignalCleanup(codec, signal, operation) {
    if (!signal) return operation();
    const reference = codec.encode(signal).$aiosRef;
    let outcome;
    let failure;
    try {
      outcome = await operation();
    } catch (error) {
      failure = error;
    }
    let cleanupFailure;
    try {
      await endpoint.request('interop.reference', 'signalAbort', { reference }, {
        timeoutMs: 10_000,
      }, '1.0');
    } catch (error) {
      cleanupFailure = error;
    }
    try {
      await endpoint.request('interop.reference', 'release', { references: [reference] }, {
        timeoutMs: 10_000,
      }, '1.0');
    } catch (error) {
      cleanupFailure ??= error;
    }
    if (failure && cleanupFailure) {
      throw new AggregateError([failure, cleanupFailure], 'fs call and signal cleanup failed');
    }
    if (failure) throw failure;
    if (cleanupFailure) throw cleanupFailure;
    return outcome;
  }

  const handlers = {
    'adapter.dsh.standin.describe': () => ({
      pid: process.pid,
      identity: endpoint.identity,
      services: [FS_DESCRIPTOR],
      nativeDependencies: [],
      calls: Object.fromEntries(calls),
      references: endpointReferenceStats(endpoint),
    }),
  };
  endpoint = await connectEndpoint({
    ...connection,
    handlers,
    onClose: config.onClose,
  });
  ctx.effect(() => () => {
    closed = true;
    return endpoint?.close();
  }, 'aios-dsh-fs-provider-standin.endpoint');

  const proxy = Object.create(null);
  for (const method of FS_DESCRIPTOR.methods) {
    const address = `${FS_DESCRIPTOR.service}.${method.name}`;
    const codec = createValueCodec(endpoint, {
      isSync: method.sync,
      requestTimeoutMs: 30_000,
    });
    codecs.set(address, codec);
    if (method.sync) {
      proxy[method.name] = (...args) => {
        if (closed) throw invalidRequest('fs provider standin is shutting down');
        calls.set(address, (calls.get(address) ?? 0) + 1);
        const payload = { args: args.map((value, index) => codec.encode(value, ['args', index])) };
        const result = endpoint.requestSync(FS_DESCRIPTOR.service, method.name, payload, {
          timeoutMs: 30_000,
        }, FS_DESCRIPTOR.version);
        return codec.decode(result);
      };
    } else {
      proxy[method.name] = async (...args) => {
        if (closed) throw invalidRequest('fs provider standin is shutting down');
        calls.set(address, (calls.get(address) ?? 0) + 1);
        const payload = { args: args.map((value, index) => codec.encode(value, ['args', index])) };
        return withSignalCleanup(codec, signalArgument(method.name, args), async () => {
          const result = await endpoint.request(FS_DESCRIPTOR.service, method.name, payload, {
            timeoutMs: 30_000,
          }, FS_DESCRIPTOR.version);
          return codec.decode(result);
        });
      };
    }
  }
  ctx.provide('fs', proxy);
}
