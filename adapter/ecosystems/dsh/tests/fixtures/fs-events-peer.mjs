import { rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createRequire } from 'node:module';
import { parentPort, workerData } from 'node:worker_threads';
import { createServiceMirror } from '../../node/service-mirror.mjs';

process.env.AIOS_INTEROP_EPOCH = String(workerData.epoch);
const require = createRequire(resolve(workerData.dshRoot, 'package.json'));
const { Context } = require('@deepseek-ai/cordis');
const fsModule = await import(require.resolve('@deepseek-ai/dsh-fs-local'));
const policyModule = await import(require.resolve('@deepseek-ai/dsh-fs-observation-policy'));
const { FsError } = await import(require.resolve('@deepseek-ai/dsh-fs'));

const ctx = new Context();
const cwd = workerData.cwd;
const fsFiber = ctx.plugin(fsModule.default, { cwd });
await fsFiber;
const nativeFs = ctx.reflect._getImpl('fs').value;
const fs = ctx.reflect.get('fs');

const tools = new Map();
ctx.provide('tools', {
  register(tool) {
    tools.set(tool.name, tool);
    return () => tools.delete(tool.name);
  },
  get(name) { return tools.get(name); },
  getAll() { return [...tools.values()]; },
});

let policyFiber;
let throwObservedFor;
let inspectSignals = false;
let failReleases = 0;
let currentExec;
const signalCalls = [];
const nativeTrace = [];
const session = { id: workerData.sessionId ?? 'session-fs-events-node', header: { id: workerData.sessionId ?? 'session-fs-events-node' } };
const agent = { session };

function recordTrace(entry) {
  nativeTrace.push(entry);
}

for (const [event, method] of [
  ['fs/write-intent', 'writeIntent'],
  ['fs/edit-intent', 'editIntent'],
  ['fs/delete-intent', 'deleteIntent'],
]) {
  ctx.on(event, async (target, actor, next) => {
    recordTrace({ phase: 'outer-enter', method, exactActor: actor === currentExec });
    let outcome;
    let failure;
    try {
      outcome = await next();
    } catch (error) {
      failure = error;
    }
    recordTrace({
      phase: 'outer-leave',
      method,
      exactActor: actor === currentExec,
      failed: failure !== undefined,
      code: failure?.code ?? null,
    });
    if (failure !== undefined) throw failure;
    return outcome;
  }, { prepend: true });
}

ctx.on('fs/observed', (target, observation, actor) => {
  recordTrace({
    phase: 'observed',
    kind: observation?.kind ?? null,
    version: observation?.version ?? null,
    exactActor: actor === currentExec,
    path: target?.displayPath ?? null,
  });
  if (throwObservedFor !== undefined && target?.displayPath?.includes(throwObservedFor)) {
    throw new Error('injected synchronous fs/observed failure');
  }
});

async function mountPolicy() {
  if (policyFiber) return false;
  policyFiber = ctx.plugin(policyModule);
  await policyFiber;
  return true;
}
await mountPolicy();

const signalMethods = new Set(['writeText', 'editText', 'patchText', 'deleteFile', 'moveFile']);
for (const method of signalMethods) {
  const original = nativeFs[method];
  nativeFs[method] = function (...args) {
    signalCalls.push({
      method,
      undefinedArgs: args.map((value, index) => value === undefined ? index : -1).filter(index => index >= 0),
      signalIndices: args.map((value, index) => value instanceof AbortSignal ? index : -1).filter(index => index >= 0),
    });
    if (inspectSignals === 'hold') {
      const signalIndex = method === 'deleteFile' ? 2 : 3;
      const signal = args[signalIndex];
      const summary = () => ({
        method,
        argCount: args.length,
        undefinedArgs: args.map((value, index) => value === undefined ? index : -1).filter(index => index >= 0),
        signalIndices: args.map((value, index) => value instanceof AbortSignal ? index : -1).filter(index => index >= 0),
        signalAborted: signal?.aborted === true ? [true] : [false],
      });
      return new Promise(resolve => {
        const finish = () => resolve(summary());
        if (signal.aborted) finish();
        else signal.addEventListener('abort', finish, { once: true });
      });
    }
    if (inspectSignals) {
      return Promise.resolve({
        method,
        argCount: args.length,
        undefinedArgs: args.map((value, index) => value === undefined ? index : -1).filter(index => index >= 0),
        signalIndices: args.map((value, index) => value instanceof AbortSignal ? index : -1).filter(index => index >= 0),
        signalAborted: args.map(value => value instanceof AbortSignal ? value.aborted : null).filter(value => value !== null),
      });
    }
    return Reflect.apply(original, this, args);
  };
}

const mirror = await createServiceMirror({
  ctx,
  handlers: new Map(),
  connection: workerData.options,
  dshRoot: workerData.dshRoot,
});

const originalRequest = mirror.endpoint.request.bind(mirror.endpoint);
mirror.endpoint.request = (service, method, payload, ...rest) => {
  if (service === 'interop.reference' && method === 'release' && failReleases > 0) {
    failReleases -= 1;
    return Promise.reject(Object.assign(new Error('injected continuation release failure'), { code: 'transport' }));
  }
  return originalRequest(service, method, payload, ...rest);
};

const reply = (id, value) => parentPort.postMessage({ id, value });
parentPort.on('message', async message => {
  try {
    if (message.op === 'run') {
      const tool = tools.get(message.toolName ?? 'node-fs-probe');
      if (!tool) throw new Error('node-fs-probe tool is not registered');
      const controller = new AbortController();
      const exec = {
        token: Symbol('execution'),
        callId: message.callId ?? `call-${Date.now()}`,
        rootCallId: message.callId ?? 'root-call',
        name: tool.name,
        signal: controller.signal,
        agent,
        arguments: message.args ?? {},
        deferContext() {},
      };
      currentExec = exec;
      try {
        const value = await tool.execute(message.args ?? {}, exec);
        reply(message.id, { ok: true, value });
      } catch (error) {
        reply(message.id, {
          ok: false,
          error: {
            message: String(error?.message ?? error),
            code: error?.code ?? null,
            domainCode: error?.domainCode ?? null,
            isAggregate: Array.isArray(error?.errors),
            causes: Array.isArray(error?.errors) ? error.errors.map(item => String(item?.message ?? item)) : [],
          },
        });
      } finally {
        currentExec = undefined;
      }
    } else if (message.op === 'emitNativeObserved') {
      const controller = new AbortController();
      const exec = {
        token: Symbol('native-execution'),
        callId: message.callId ?? `native-${Date.now()}`,
        rootCallId: message.callId ?? 'native-root',
        name: message.toolName ?? 'edit',
        signal: controller.signal,
        agent,
        arguments: {},
        deferContext() {},
      };
      currentExec = exec;
      let returned;
      let failure;
      try {
        returned = ctx.emit('fs/observed', message.target, message.observation, exec);
      } catch (error) {
        failure = error;
      } finally {
        currentExec = undefined;
      }
      if (failure) throw failure;
      reply(message.id, { undefinedResult: returned === undefined });
    } else if (message.op === 'mountPolicy') {
      reply(message.id, await mountPolicy());
    } else if (message.op === 'disposePolicy') {
      if (policyFiber) {
        await policyFiber.dispose();
        policyFiber = undefined;
      }
      reply(message.id, true);

    } else if (message.op === 'setThrowObserved') {
      throwObservedFor = message.substring;
      reply(message.id, true);
    } else if (message.op === 'setInspectSignals') {
      inspectSignals = message.value;
      reply(message.id, true);
    } else if (message.op === 'failNextRelease') {
      failReleases = message.count ?? 1;
      reply(message.id, true);
    } else if (message.op === 'clearTrace') {
      nativeTrace.length = 0;
      signalCalls.length = 0;
      reply(message.id, true);
    } else if (message.op === 'drain') {
      await mirror.drainReleases();
      reply(message.id, mirror.describe().references);
    } else if (message.op === 'describe') {
      reply(message.id, {
        mirror: mirror.describe(),
        nativeSnapshot: mirror.nativeSnapshot(),
        nativeTrace,
        signalCalls,
        registeredTools: [...tools.keys()].sort(),
        fsMethods: Object.keys(fs).sort(),
      });
    } else if (message.op === 'close') {
      await mirror.close();
      await ctx.fiber.dispose();
      rmSync(cwd, { recursive: true, force: true });
      reply(message.id, true);
      process.exit(0);
    }
  } catch (error) {
    parentPort.postMessage({
      id: message.id,
      error: {
        message: String(error?.message ?? error),
        stack: error?.stack,
        code: error?.code ?? null,
        causes: Array.isArray(error?.errors) ? error.errors.map(item => String(item?.message ?? item)) : [],
      },
    });
  }
});
parentPort.postMessage({ type: 'ready', fsErrorName: FsError.name });
