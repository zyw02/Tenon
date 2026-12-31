import { createHash } from 'node:crypto';
import { resolve } from 'node:path';
import { createRequire } from 'node:module';
import { parentPort, workerData } from 'node:worker_threads';
import { createServiceMirror } from '../../node/service-mirror.mjs';

process.env.AIOS_INTEROP_EPOCH = String(workerData.epoch);
const require = createRequire(resolve(workerData.dshRoot, 'package.json'));
const { Context } = require('@deepseek-ai/cordis');
const fsLocalModule = await import(require.resolve('@deepseek-ai/dsh-fs-local'));
const attachmentLocalModule = await import(require.resolve('@deepseek-ai/dsh-attachment-local'));
const llmModule = await import(require.resolve('@deepseek-ai/dsh-llm'));

const ctx = new Context();
const fsFiber = ctx.plugin(fsLocalModule.default, { cwd: workerData.cwd });
await fsFiber;
const attachmentFiber = ctx.plugin(attachmentLocalModule.default, {
  dshHome: workerData.dshHome,
});
await attachmentFiber;
const llmFiber = ctx.plugin(llmModule.default);
await llmFiber;

class VisionCatalogAdapter extends llmModule.LlmAdapter {
  async resolveModel(provider, model, signal) {
    signal?.throwIfAborted();
    return {
      provider,
      id: model,
      name: model,
      inputModalities: model === 'scripted-vision' ? ['text', 'image'] : ['text'],
    };
  }

  async *stream() {
    throw new Error('image-services-peer catalog adapter must not stream');
  }
}
ctx.llm.registerAdapter(['mock'], new VisionCatalogAdapter());

const tools = new Map();
ctx.provide('tools', {
  register(tool) {
    tools.set(tool.name, tool);
    return () => tools.delete(tool.name);
  },
  get(name) { return tools.get(name); },
  getAll() { return [...tools.values()]; },
});

const session = {
  id: workerData.sessionId ?? 'session-image-services-node',
  header: { id: workerData.sessionId ?? 'session-image-services-node' },
  requestHeader() {
    return { config: { provider: 'mock', model: 'scripted-vision' } };
  },
};
const agent = { id: 'agent-image-node', options: { provider: 'mock', model: 'scripted-vision' }, session };

const mirror = await createServiceMirror({
  ctx,
  handlers: new Map([['adapter.dsh.sync.report', () => ({ accepted: true })]]),
  connection: workerData.options,
  dshRoot: workerData.dshRoot,
});

function errorWire(error) {
  return {
    name: error?.name ?? null,
    message: String(error?.message ?? error),
    code: error?.code ?? null,
    domainCode: error?.domainCode ?? null,
  };
}

function reply(id, value) {
  parentPort.postMessage({ id, value });
}

parentPort.on('message', async message => {
  try {
    if (message.op === 'runTool') {
      const tool = tools.get(message.name);
      if (!tool) throw new Error(`tool ${message.name} is not registered on B`);
      const controller = new AbortController();
      if (message.abortImmediately) controller.abort();
      const exec = {
        token: Symbol('execution'),
        callId: `image-call-${message.id}`,
        rootCallId: `image-root-${message.id}`,
        name: tool.name,
        signal: controller.signal,
        agent,
        arguments: message.args ?? {},
        deferContext() {},
      };
      try {
        const value = await tool.execute(message.args ?? {}, exec);
        reply(message.id, { ok: true, value });
      } catch (error) {
        reply(message.id, { ok: false, error: errorWire(error) });
      }
      return;
    }
    if (message.op === 'readStored') {
      const store = ctx.reflect._getImpl('attachments').value;
      const loaded = await store.readImage(message.ref);
      const bytes = Buffer.from(loaded.data);
      reply(message.id, {
        ref: loaded.ref,
        byteLength: loaded.data.byteLength,
        bytesBase64: bytes.toString('base64'),
        sha256Hex: createHash('sha256').update(bytes).digest('hex'),
      });
      return;
    }
    if (message.op === 'drain') {
      await mirror.drainReleases();
      reply(message.id, true);
      return;
    }
    if (message.op === 'describe') {
      reply(message.id, {
        nativeSnapshot: mirror.nativeSnapshot(),
        mirror: mirror.describe(),
        toolNames: [...tools.keys()].sort(),
      });
      return;
    }
    if (message.op === 'close') {
      await mirror.close();
      await ctx.fiber.dispose();
      reply(message.id, true);
      process.exit(0);
    }
  } catch (error) {
    parentPort.postMessage({ id: message.id, error: errorWire(error) });
  }
});
parentPort.postMessage({ type: 'ready' });
