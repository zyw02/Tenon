import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { parentPort, workerData } from 'node:worker_threads';
import { createServiceMirror } from '../../node/service-mirror.mjs';
import { endpointReferenceStats } from '../../../../interop/node/proxy.mjs';

const { dshRoot, epoch, options } = workerData;
process.env.AIOS_INTEROP_EPOCH = String(epoch);
const require = createRequire(resolve(dshRoot, 'package.json'));
const { Context } = require('@deepseek-ai/cordis');

const ctx = new Context();
const handlers = new Map();
const nativeTools = new Set();
const nativeSections = new Set();
const sends = new Map();
let nativeDisposerCalls = 0;
let failNativeDisposeTimes = 0;
let retireNativeDisposeTimes = 0;

ctx.provide('tools', {
  register(tool) {
    nativeTools.add(tool.name);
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
    nativeDisposerCalls,
    liveSends: sends.size,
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
