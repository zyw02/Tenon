import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { parentPort, workerData } from 'node:worker_threads';
import { createServiceMirror } from '../../node/service-mirror.mjs';
import { endpointReferenceStats } from '../../../../interop/node/proxy.mjs';

const { dshRoot, epoch, options } = workerData;
process.env.AIOS_INTEROP_EPOCH = String(epoch);
const require = createRequire(resolve(dshRoot, 'package.json'));
const { Context } = require('@deepseek-ai/cordis');
const { scopeTarget } = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-scope')).href);

const ctx = new Context();
const handlers = new Map();
const nativeTools = new Map();
const nativeSections = new Set();
const sends = new Map();
let nativeRoot;
let nativeDisposerCalls = 0;
let failNativeDisposeTimes = 0;
let retireNativeDisposeTimes = 0;

ctx.provide('tools', {
  setRoot(root) {
    const previous = nativeRoot;
    nativeRoot = root;
    return () => {
      if (nativeRoot === root) nativeRoot = previous;
    };
  },
  register(tool) {
    nativeTools.set(tool.name, tool);
    return () => {
      nativeDisposerCalls += 1;
      if (retireNativeDisposeTimes > 0) {
        retireNativeDisposeTimes -= 1;
        nativeTools.delete(tool.name);
        throw Object.assign(new Error('native owner epoch retired'), { code: 'binding_retired' });
      }
      if (failNativeDisposeTimes > 0) {
        failNativeDisposeTimes -= 1;
        throw new Error('injected native disposer failure');
      }
      return nativeTools.delete(tool.name);
    };
  },
  get(name) {
    return nativeTools.get(name);
  },
});

ctx.provide('systemPrompt', {
  section(section) {
    nativeSections.add(section.name);
    return () => {
      nativeSections.delete(section.name);
      return undefined;
    };
  },
  getSectionOrder() {
    return 1;
  },
});

class NativeSendOperation {
  constructor(id) {
    this.id = id;
    this.promise = new Promise((resolvePromise, rejectPromise) => {
      this.resolve = resolvePromise;
      this.reject = rejectPromise;
    });
  }

  get done() {
    return this.promise;
  }

  readOutput() {
    return { delta: `chunk:${this.id}`, truncated: false };
  }
}

ctx.provide('terminals', {
  spawn() {},
  startSend(_owner, id) {
    const operation = new NativeSendOperation(id);
    sends.set(id, operation);
    return operation;
  },
  read() {
    return { text: '' };
  },
  kill() {
    return true;
  },
  list() {
    return [];
  },
});

class FixtureAgent {
  constructor(id = 'fixture-agent') {
    this.id = id;
    this.options = { subagentDepth: 0 };
    this.session = {
      id: `session:${id}`,
      header: {
        version: 1,
        id: `session:${id}`,
        createdAt: 0,
      },
      appended: [],
    };
  }

  ping() {
    return `pong:${this.id}`;
  }
}

let projectionDisposeFailures = 0;
const webProviders = new Map();
ctx.provide('web', {
  registerFetchProvider(provider) {
    if (!provider || typeof provider.id !== 'string') throw new TypeError('provider id required');
    if (webProviders.has(provider.id)) throw new Error(`duplicate provider: ${provider.id}`);
    webProviders.set(provider.id, provider);
    return () => {
      webProviders.delete(provider.id);
    };
  },
});

ctx.provide('agents', {
  turnBoundaryOf() {
    return null;
  },
});

const projections = new Map();
ctx.provide('sessionProjections', {
  register(definition) {
    if (!definition || typeof definition.key !== 'string') {
      throw new TypeError('projection definition key required');
    }
    const dispose = () => {
      if (projectionDisposeFailures > 0) {
        projectionDisposeFailures -= 1;
        throw new Error('injected projection dispose failure');
      }
      projections.delete(definition.key);
      return Promise.resolve();
    };
    dispose.then = onFulfilled => Promise.resolve(onFulfilled({
      stateOf: () => ['fixture-projection'],
      readerFor: () => () => undefined,
      dispose: () => {
        projections.delete(definition.key);
        return Promise.resolve();
      },
    }));
    dispose.catch = onRejected => Promise.resolve().catch(onRejected);
    dispose.finally = onFinally => Promise.resolve().finally(onFinally);
    projections.set(definition.key, { definition });
    return dispose;
  },
});

const mirror = await createServiceMirror({
  ctx,
  handlers,
  connection: options,
  dshRoot,
});

function describePeer() {
  return {
    references: endpointReferenceStats(mirror.endpoint),
    nativeRegistrations: mirror.describe().nativeRegistrations,
    nativeTools: nativeTools.size,
    nativeSections: nativeSections.size,
    rootSet: nativeRoot === undefined ? 0 : 1,
    nativeDisposerCalls,
    liveSends: sends.size,
    webProviders: webProviders.size,
    projections: projections.size,
    preStepListeners: ctx.events._hooks['agent/pre-step']?.length ?? 0,
  };
}

parentPort.on('message', async message => {
  if (message?.type !== 'rpc') return;
  let result;
  let error;
  const body = message.body ?? {};
  try {
    switch (message.op) {
      case 'close':
        result = await mirror.close();
        break;
      case 'stats':
        result = describePeer();
        break;
      case 'drainReleases':
        result = await mirror.drainReleases();
        break;
      case 'emitPreStep': {
        const agent = new FixtureAgent();
        agent.session.append = (...args) => {
          agent.session.appended.push(args);
          return true;
        };
        const carrier = scopeTarget(agent, agent);
        const decision = await ctx.waterfall(
          carrier,
          'agent/pre-step',
          { agent, messages: [] },
          async () => ({ kind: 'enter', messages: [] }),
        );
        result = {
          ...decision,
          appended: agent.session.appended,
        };
        break;
      }
      case 'invokeTool': {
        const tool = nativeTools.get(body.name);
        if (!tool) throw new Error(`unknown tool ${body.name}`);
        if (body.present) result = await tool.presentCall?.(body.args);
        else result = await tool.execute?.(body.args, body.exec);
        break;
      }
      case 'foldProjection': {
        const entry = projections.get(body.key);
        if (!entry) throw new Error(`unknown projection ${body.key}`);
        const initial = body.initial;
        const parsedState = body.parseState === undefined
          ? undefined : entry.definition.stateSchema.parse(body.parseState);
        const same = entry.definition.apply(initial, body.sameEvent);
        const sameView = entry.definition.wire?.view?.(initial);
        const parsedView = body.parseState === undefined
          ? undefined : entry.definition.wire?.viewSchema?.parse(body.parseState);
        const changed = entry.definition.apply(initial, body.changeEvent);
        result = {
          parsedState,
          parsedView,
          sameIdentity: same === initial,
          viewIdentity: sameView === initial,
          changedIdentity: changed === initial,
          changed,
        };
        break;
      }
      case 'finishSend': {
        const operation = sends.get(body.id);
        if (!operation) throw new Error(`unknown native send ${body.id}`);
        sends.delete(body.id);
        if (body.reject) {
          operation.reject(body.reason ?? 'injected send failure');
        } else {
          operation.resolve({ viewport: `done:${body.id}`, sessionStatus: 'ok' });
        }
        result = true;
        break;
      }
      case 'failNativeDispose':
        failNativeDisposeTimes = body.count;
        result = true;
        break;
      case 'failProjectionDispose':
        projectionDisposeFailures = body.count;
        result = true;
        break;
      case 'retireNativeDispose':
        retireNativeDisposeTimes = body.count;
        result = true;
        break;
      default:
        throw new Error(`unsupported peer op ${message.op}`);
    }
  } catch (caught) {
    error = String(caught?.message ?? caught);
  }
  parentPort.postMessage({ id: message.id, type: 'rpc-result', result, error });
});
parentPort.postMessage({ type: 'ready' });
