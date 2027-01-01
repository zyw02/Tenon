import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { Worker } from 'node:worker_threads';
import test from 'node:test';
import { createServiceMirror } from '../../node/service-mirror.mjs';
import { toolFsConfig } from '../../node/worker.mjs';

const DSH_ROOT = fileURLToPath(new URL('../../../../../../dsh-releases/0.3.0-rc.4', import.meta.url));
const require = createRequire(resolve(DSH_ROOT, 'package.json'));
const { Context } = require('@deepseek-ai/cordis');
const { FsError } = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-fs')).href);
const { AttachmentError } = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-attachment')).href);
const sharp = (await import(pathToFileURL(require.resolve('sharp')).href)).default;
const TEST_OPTIONS = { timeout: 25_000, concurrency: false };

const FS_METHODS = [
  ['resolve', false], ['stat', false], ['readText', false], ['processPath', true],
  ['listDir', false], ['lstat', false],
];
const descriptor = (service, pairs) => ({
  service, version: 1, methods: pairs.map(([name, sync]) => ({ name, sync })),
});
const FS_DESCRIPTOR = descriptor('dsh.fs', FS_METHODS);
const FS_BYTES_DESCRIPTOR = descriptor('dsh.fs.bytes', [['readBytes', false]]);
const ATTACHMENTS_DESCRIPTOR = descriptor('dsh.attachments', [['imageLimits', true], ['saveImage', false]]);
const LLM_DESCRIPTOR = descriptor('dsh.llm', [['resolveModelInfo', false]]);
const TOOLS_DESCRIPTOR = descriptor('dsh.tools', [['register', true]]);
const ALL_IMAGE_SERVICES = [
  FS_DESCRIPTOR, FS_BYTES_DESCRIPTOR, ATTACHMENTS_DESCRIPTOR, LLM_DESCRIPTOR, TOOLS_DESCRIPTOR,
];

async function withEpoch(epoch, operation) {
  const previous = process.env.AIOS_INTEROP_EPOCH;
  process.env.AIOS_INTEROP_EPOCH = String(epoch);
  try {
    return await operation();
  } finally {
    if (previous === undefined) delete process.env.AIOS_INTEROP_EPOCH;
    else process.env.AIOS_INTEROP_EPOCH = previous;
  }
}

function tinyPng() {
  return sharp({ create: { width: 5, height: 4, channels: 3, background: { r: 180, g: 20, b: 30 } } })
    .png().toBuffer();
}

async function fixture(t) {
  const hostWorker = new Worker(new URL('../../../../interop/node/test/host-worker.mjs', import.meta.url));
  const hostOptions = await new Promise((resolve, reject) => {
    hostWorker.once('message', message => resolve({ a: message.optionsA, b: message.optionsB }));
    hostWorker.once('error', reject);
  });
  let hostId = 1;
  const hostPending = new Map();
  hostWorker.on('message', message => {
    const entry = hostPending.get(message?.id);
    if (!entry) return;
    hostPending.delete(message.id);
    entry(message);
  });
  const hostRpc = (op, body = {}) => new Promise(resolve => {
    const id = hostId++;
    hostPending.set(id, resolve);
    hostWorker.postMessage({ id, op, ...body });
  });

  const base = await mkdtemp(join(tmpdir(), 'unified-adapter-image-services-'));
  const cwd = join(base, 'work');
  const dshHome = join(base, 'home');
  await mkdir(cwd, { recursive: true });
  const peer = new Worker(new URL('./image-services-peer.mjs', import.meta.url), {
    workerData: { options: hostOptions.b, epoch: 22, dshRoot: DSH_ROOT, cwd, dshHome },
  });
  await new Promise((resolve, reject) => {
    peer.once('message', message => message?.type === 'ready' ? resolve() : reject(new Error(String(message))));
    peer.once('error', reject);
  });
  let peerId = 1;
  const peerPending = new Map();
  peer.on('message', message => {
    const entry = peerPending.get(message?.id);
    if (!entry) return;
    peerPending.delete(message.id);
    if (message.error) {
      const error = new Error(message.error.message);
      error.code = message.error.code;
      entry.reject(error);
    } else entry.resolve(message.value);
  });
  const peerRpc = (op, body = {}) => new Promise((resolve, reject) => {
    const id = peerId++;
    peerPending.set(id, { resolve, reject });
    peer.postMessage({ id, op, ...body });
  });

  for (const spec of ALL_IMAGE_SERVICES) {
    await hostRpc('provide', { service: spec.service, worker: 'b' });
  }
  await hostRpc('provide', { service: 'adapter.dsh.sync', worker: 'a' });

  const ctxA = new Context();
  const mirrorA = await withEpoch(11, () => createServiceMirror({
    ctx: ctxA,
    handlers: new Map(),
    connection: hostOptions.a,
    dshRoot: DSH_ROOT,
  }));
  t.after(async () => {
    await ctxA.fiber.dispose().catch(() => {});
    await mirrorA.close().catch(() => {});
    await peerRpc('close').catch(() => {});
    peer.terminate();
    await hostRpc('close').catch(() => {});
    hostWorker.terminate();
    await rm(base, { recursive: true, force: true });
  });
  await peerRpc('describe');
  return { ctxA, mirrorA, peerRpc, base, cwd };
}

test('toolFsConfig enables readImage only with validated boolean config', () => {
  assert.deepEqual(toolFsConfig({ readImage: true }), {
    read: true, readImage: true, write: true, edit: true, applyPatch: true,
  });
  assert.equal(toolFsConfig({ readImage: true, write: false, edit: false }).readImage, true);
  for (const bad of [{ readImage: 'true' }, { readImage: 1 }, { readImage: null }]) {
    assert.throws(() => toolFsConfig(bad), error => error?.code === 'invalid_request');
  }
});

test('dsh-tool-fs read_image execute re-check rejects when attachments service disappears', TEST_OPTIONS, async t => {
  const { ctxA, mirrorA } = await fixture(t);
  const toolFsModule = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-tool-fs')).href);
  const registered = new Map();
  ctxA.provide('tools', {
    register(tool) {
      registered.set(tool.name, tool);
      return () => registered.delete(tool.name);
    },
    get(name) { return registered.get(name); },
    getAll() { return [...registered.values()]; },
  });
  ctxA.provide('systemPrompt', { section() { return () => {}; }, getSectionOrder() { return 1; } });
  ctxA.provide('workingDirectory', { async ensure() { return process.cwd(); } });

  await mirrorA.replace({ services: [FS_DESCRIPTOR, ATTACHMENTS_DESCRIPTOR] });
  const fiber = ctxA.plugin(toolFsModule, {
    read: false, readImage: true, write: false, edit: false, applyPatch: false,
  });
  await fiber;
  assert.equal(registered.has('read_image'), true, 'read_image registers while attachments is mirrored');
  const readImageTool = registered.get('read_image');

  await mirrorA.replace({ services: [] });
  assert.equal(ctxA.get('attachments'), undefined);
  await assert.rejects(
    Promise.resolve().then(() => readImageTool.execute({ file_path: 'image.png' }, { signal: undefined })),
    error => {
      assert.match(String(error?.message), /no attachment service is mounted/);
      return true;
    },
  );
  await fiber.dispose();
});

test('dsh.fs.bytes.readBytes returns pure Uint8Array, byte cap, signal and stays ToolFs-only on fs', TEST_OPTIONS, async t => {
  const { ctxA, mirrorA, cwd } = await fixture(t);
  const png = await tinyPng();
  const binary = Buffer.concat([png, Buffer.from([0, 255, 1, 254, 0])]);
  await writeFile(join(cwd, 'sample.bin'), binary);

  await mirrorA.replace({ services: [FS_DESCRIPTOR] });
  assert.equal(ctxA.get('fs').readBytes, undefined, 'plain dsh.fs never exposes readBytes');

  await mirrorA.replace({ services: [FS_DESCRIPTOR, FS_BYTES_DESCRIPTOR] });
  const fs = ctxA.get('fs');
  const target = await fs.resolve(join(cwd, 'sample.bin'), {});
  const data = await fs.readBytes(target, undefined, binary.length);
  assert.ok(data instanceof Uint8Array);
  assert.equal(Buffer.isBuffer(data), false);
  assert.equal(Object.getPrototypeOf(data), Uint8Array.prototype);
  assert.deepEqual(Buffer.from(data), binary);
  assert.equal(fs.processPath(target), join(cwd, 'sample.bin'));

  await assert.rejects(fs.readBytes(target, undefined, binary.length - 1), error => {
    assert.ok(error instanceof FsError);
    assert.equal(error.code, 'FS_TOO_LARGE');
    return true;
  });
  await assert.rejects(fs.readBytes(target, undefined, 0), error => {
    assert.equal(error.code, 'invalid_request');
    return true;
  });

  const missing = await fs.resolve(join(cwd, 'missing.bin'), {});
  await assert.rejects(fs.readBytes(missing, undefined, 1024), error => {
    assert.ok(error instanceof FsError);
    assert.equal(error.code, 'FS_NOT_FOUND');
    return true;
  });

  const aborted = new AbortController();
  aborted.abort();
  await assert.rejects(fs.readBytes(target, aborted.signal, binary.length), error => {
    assert.ok(error instanceof FsError);
    assert.equal(error.code, 'FS_ABORTED');
    return true;
  });

  // Duplicate concurrent reads each return independent exact byte arrays.
  const batch = await Promise.all(Array.from({ length: 16 }, () => fs.readBytes(target, undefined, binary.length)));
  for (const item of batch) {
    assert.ok(item instanceof Uint8Array && Object.getPrototypeOf(item) === Uint8Array.prototype);
    assert.deepEqual(Buffer.from(item), binary);
  }
  assert.equal(new Set(batch.map(item => item.buffer)).size, 16);

  await mirrorA.drainReleases();
  assert.equal(mirrorA.describe().references.failedContinuationReleases, 0);
});

test('dsh.attachments exposes sync imageLimits, supports ctx.inject and stores real bytes on B', TEST_OPTIONS, async t => {
  const { ctxA, mirrorA, peerRpc } = await fixture(t);
  const injections = [];
  ctxA.inject(['attachments'], scope => {
    injections.push(scope.attachments.imageLimits);
  });

  await mirrorA.replace({ services: [LLM_DESCRIPTOR] });
  assert.equal(injections.length, 0, 'inject must wait for mirrored attachments');

  await mirrorA.replace({ services: [ATTACHMENTS_DESCRIPTOR] });
  assert.equal(injections.length, 1, 'inject must activate once attachments proxy is provided');
  const attachments = ctxA.get('attachments');
  assert.ok(attachments);
  assert.notEqual(typeof attachments.imageLimits, 'function');
  assert.ok(Object.isFrozen(attachments.imageLimits));
  assert.ok(attachments.imageLimits.mediaTypes.includes('image/png'));
  assert.equal(typeof attachments.imageLimits.maxImageBytes, 'number');
  assert.equal(typeof attachments.imageLimits.maxMessageImageBytes, 'number');

  assert.equal(injections[0], attachments.imageLimits);

  const png = await tinyPng();
  const ref = await attachments.saveImage({ data: new Uint8Array(png), mediaType: 'image/png', name: 'tiny.png' });
  assert.equal(Object.getPrototypeOf(ref), Object.prototype);
  assert.equal(ref.mediaType, 'image/png');
  assert.equal(ref.width, 5);
  assert.equal(ref.height, 4);
  assert.equal(ref.bytes, png.length);
  assert.equal(typeof ref.attachmentId, 'string');
  assert.match(ref.attachmentId, /^sha256:[0-9a-f]{64}$/);

  const stored = await peerRpc('readStored', { ref });
  assert.equal(stored.ref.attachmentId, ref.attachmentId);
  assert.equal(stored.byteLength, png.length);
  assert.equal(stored.bytesBase64, png.toString('base64'));
  assert.equal(stored.sha256Hex, ref.attachmentId.slice('sha256:'.length));
  assert.equal(createHash('sha256').update(Buffer.from(stored.bytesBase64, 'base64')).digest('hex'), ref.attachmentId.slice('sha256:'.length));

  // Invalid bytes cross back as the real AttachmentError class so tool-fs saveFailure restores remedies.
  await assert.rejects(
    attachments.saveImage({ data: new Uint8Array([1, 2, 3, 4]), mediaType: 'image/png', name: 'bad.png' }),
    error => {
      assert.ok(error instanceof AttachmentError, `expected AttachmentError, got ${error?.name} ${error?.message}`);
      assert.equal(typeof error.code, 'string');
      return true;
    },
  );

  // Non-Uint8Array input is rejected on A without substituting Buffer/handles.
  await assert.rejects(attachments.saveImage({ data: 'not-bytes', mediaType: 'image/png' }), error => error?.code === 'invalid_request');

  // Removing the service retires injection and proxy; re-adding fetches fresh static limits per replacement.
  await mirrorA.replace({ services: [] });
  assert.equal(ctxA.get('attachments'), undefined);

  await mirrorA.replace({ services: [ATTACHMENTS_DESCRIPTOR] });
  const reattached = ctxA.get('attachments');
  assert.notEqual(reattached, attachments);
  assert.deepEqual(reattached.imageLimits, attachments.imageLimits);
  assert.equal(injections.length, 2, 'ctx.inject reactivates once attachments is re-provided');
  await mirrorA.drainReleases();
});

test('dsh.llm.resolveModelInfo resolves real model info through B LlmRuntime', TEST_OPTIONS, async t => {
  const { ctxA, mirrorA } = await fixture(t);
  assert.equal(ctxA.get('llm'), undefined);
  await mirrorA.replace({ services: [LLM_DESCRIPTOR] });
  const llm = ctxA.get('llm');
  assert.equal(typeof llm.resolveModelInfo, 'function');
  const vision = await llm.resolveModelInfo('mock', 'scripted-vision', undefined);
  assert.deepEqual(vision.inputModalities, ['text', 'image']);
  const textOnly = await llm.resolveModelInfo('mock', 'scripted-text', undefined);
  assert.deepEqual(textOnly.inputModalities, ['text']);
  await assert.rejects(llm.resolveModelInfo('', 'scripted-text', undefined), error => error?.code === 'invalid_request');
});

test('session.requestHeader stays synchronous through the shared tools codec for remote exec.agent', TEST_OPTIONS, async t => {
  const { ctxA, mirrorA, peerRpc } = await fixture(t);
  await mirrorA.replace({ services: [TOOLS_DESCRIPTOR] });
  const probe = {
    name: 'header-sync-probe',
    description: 'Probe synchronous session.requestHeader',
    parameters: {},
    execute: async (args, exec) => {
      const header = exec.agent.session.requestHeader();
      assert.notEqual(typeof header?.then, 'function', 'requestHeader must not return a Promise');
      assert.equal(header?.config?.provider, 'mock');
      assert.equal(header?.config?.model, 'scripted-vision');
      assert.equal(exec.agent.session.id, 'session-image-services-node');
      return { provider: header.config.provider, model: header.config.model };
    },
  };
  ctxA.tools.register(probe);
  const run = await peerRpc('runTool', { name: 'header-sync-probe', args: {} });
  assert.equal(run.ok, true, JSON.stringify(run.error));
  assert.deepEqual(run.value, { provider: 'mock', model: 'scripted-vision' });

  await mirrorA.drainReleases();
  await peerRpc('drain');
});
