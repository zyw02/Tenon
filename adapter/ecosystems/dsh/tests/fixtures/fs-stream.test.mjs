import assert from 'node:assert/strict';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath, pathToFileURL } from 'node:url';
import test from 'node:test';
import { connectEndpoint } from '../../../../interop/node/endpoint.mjs';
import { createValueCodec, endpointReferenceStats } from '../../../../interop/node/proxy.mjs';
import { TestHost } from '../../../../interop/node/test/host.mjs';
import { createServiceMirror } from '../../node/service-mirror.mjs';

const DSH_ROOT = fileURLToPath(new URL('../../../../../../dsh-releases/0.3.0-rc.4', import.meta.url));
const require = createRequire(resolve(DSH_ROOT, 'package.json'));
const { Context } = require('@deepseek-ai/cordis');
const fsLocalModule = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-fs-local')).href);
const { FsError } = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-fs')).href);
const TEST_OPTIONS = { timeout: 20_000, concurrency: false };

const FS_DESCRIPTOR = {
  service: 'dsh.fs', version: 1,
  methods: [
    { name: 'resolve', sync: false },
    { name: 'stat', sync: false },
    { name: 'readText', sync: false },
    { name: 'processPath', sync: true },
    { name: 'listDir', sync: false },
      { name: 'lstat', sync: false },
  ],
};
const FS_STREAM_DESCRIPTOR = {
  service: 'dsh.fs.stream', version: 1,
  methods: [
    { name: 'streamText', sync: false },
    { name: 'next', sync: false },
    { name: 'close', sync: false },
  ],
};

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

async function realPair(t, extraBHandlers) {
  const host = await TestHost.create();
  await host.addWorker('a', 11);
  await host.addWorker('b', 22);
  const directory = await mkdtemp(join(tmpdir(), 'unified-adapter-fs-stream-'));
  const ctxB = new Context();
  const fiberB = ctxB.plugin(fsLocalModule.default, { cwd: directory });
  await fiberB;
  const nativeFs = ctxB.reflect._getImpl('fs').value;
  const handlersB = new Map([['adapter.dsh.sync.report', () => ({ accepted: true })], ...(extraBHandlers ?? [])]);
  let mirrorB;
  let mirrorA;
  t.after(async () => {
    await mirrorA?.close().catch(() => {});
    await mirrorB?.close().catch(() => {});
    await fiberB.dispose().catch(() => {});
    await host.close();
    await rm(directory, { recursive: true, force: true });
  });
  mirrorB = await withEpoch(22, () => createServiceMirror({
    ctx: ctxB,
    handlers: handlersB,
    connection: host.options('b'),
    dshRoot: DSH_ROOT,
  }));
  const ctxA = new Context();
  const handlersA = new Map();
  mirrorA = await withEpoch(11, () => createServiceMirror({
    ctx: ctxA,
    handlers: handlersA,
    connection: host.options('a'),
    dshRoot: DSH_ROOT,
  }));
  host.provide('dsh.fs', 'b');
  host.provide('dsh.fs.stream', 'b');
  await mirrorA.replace({ services: [FS_DESCRIPTOR, FS_STREAM_DESCRIPTOR] });
  const fsProxy = ctxA.reflect.get('fs');
  return { host, directory, nativeFs, ctxA, mirrorA, mirrorB, fsProxy, handlersA, handlersB };
}

async function collect(stream) {
  let text = '';
  for await (const chunk of await stream) text += chunk;
  return text;
}

test('dedicated fs.stream mirrors real decoded chunks, boundary UTF-8, early return and baseline references', TEST_OPTIONS, async t => {
  const { directory, mirrorA, mirrorB, fsProxy } = await realPair(t);
  const file = join(directory, 'large-utf8.txt');
  // Node's createReadStream uses 64 KiB chunks: straddle byte 65535 with a
  // four-byte code point so one character spans two native read chunks.
  const lineA = 'a'.repeat(65_535 - 20);
  const text = `${lineA}🙂\n${'b'.repeat(200_000)}\n尾行\n`;
  await writeFile(file, text);
  const target = await fsProxy.resolve(file, {});

  const baselineStream = await fsProxy.streamText(target);
  assert.equal(typeof baselineStream[Symbol.asyncIterator], 'function');
  assert.equal(fsProxy.next, undefined);
  assert.equal(fsProxy.close, undefined);
  assert.equal(await collect(baselineStream), text);
  await mirrorA.drainReleases();
  await mirrorB.drainReleases();
  const warmA = endpointReferenceStats(mirrorA.endpoint);
  const warmB = endpointReferenceStats(mirrorB.endpoint);
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);

  let firstChunk;
  for await (const chunk of await fsProxy.streamText(target)) {
    firstChunk = chunk;
    break;
  }
  assert.equal(typeof firstChunk, 'string');
  assert.ok(firstChunk.length > 0);
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  await mirrorA.drainReleases();
  await mirrorB.drainReleases();
  assert.deepEqual(endpointReferenceStats(mirrorA.endpoint), warmA);
  assert.deepEqual(endpointReferenceStats(mirrorB.endpoint), warmB);
});

test('direct signal cancellation and native FsError codes clean streams and derived signals', TEST_OPTIONS, async t => {
  const { directory, mirrorA, mirrorB, fsProxy } = await realPair(t);
  const file = join(directory, 'cancel.txt');
  await writeFile(file, `${'x'.repeat(1024)}\n`.repeat(8192));
  const target = await fsProxy.resolve(file, {});
  await mirrorA.drainReleases();
  await mirrorB.drainReleases();
  const warmA = endpointReferenceStats(mirrorA.endpoint);
  const warmB = endpointReferenceStats(mirrorB.endpoint);

  const parent = new AbortController();
  const stream = await fsProxy.streamText(target, parent.signal);
  const iterator = stream[Symbol.asyncIterator]();
  assert.equal((await iterator.next()).done, false);
  assert.ok(mirrorB.describe().liveStreams >= 1);
  parent.abort();
  await assert.rejects(iterator.next(), error => {
    assert.ok(error instanceof FsError, `expected FsError, got ${error}`);
    assert.equal(error.code, 'FS_ABORTED');
    return true;
  });
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  await mirrorA.drainReleases();
  await mirrorB.drainReleases();
  assert.deepEqual(endpointReferenceStats(mirrorA.endpoint), warmA);
  assert.deepEqual(endpointReferenceStats(mirrorB.endpoint), warmB);

  const absent = await fsProxy.resolve(join(directory, 'absent.txt'), {});
  await assert.rejects(collect(fsProxy.streamText(absent)), error => error instanceof FsError && error.code === 'FS_NOT_FOUND');

  const binaryFile = join(directory, 'binary.dat');
  await writeFile(binaryFile, Buffer.concat([Buffer.from('hello'), Buffer.from([0]), Buffer.from('world')]));
  const binary = await fsProxy.resolve(binaryFile, {});
  await assert.rejects(collect(fsProxy.streamText(binary)), error => error instanceof FsError && error.code === 'FS_NOT_TEXT');
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
});

test('ToolExecution signal identity is preserved with derived abort propagation and mirror close cleanup', TEST_OPTIONS, async t => {
  const originalController = new AbortController();
  const holder = { controller: originalController };
  const extraBHandlers = new Map([
    ['test.exportSignal.run', () => holder.codec.encode(holder.controller.signal)],
  ]);
  const { directory, nativeFs, mirrorA, mirrorB, fsProxy, host } = await realPair(t, extraBHandlers);
  host.provide('test.exportSignal', 'b');
  holder.codec = createValueCodec(mirrorB.endpoint);
  const wire = await mirrorA.endpoint.request('test.exportSignal', 'run', {}, { parentRequestId: null }, '1');
  const file = join(directory, 'identity.txt');
  await writeFile(file, 'line content\n'.repeat(50_000));
  const target = await fsProxy.resolve(file, {});

  const aCodec = createValueCodec(mirrorA.endpoint);
  const toolSignalOnA = aCodec.decode(wire);
  const sameSignalReference = toolSignalOnA;
  const receivedSignals = [];
  const originalStreamText = nativeFs.streamText.bind(nativeFs);
  nativeFs.streamText = (value, signal) => {
    receivedSignals.push(signal);
    return originalStreamText(value, signal);
  };

  const stream = await fsProxy.streamText(target, toolSignalOnA);
  const iterator = stream[Symbol.asyncIterator]();
  assert.equal((await iterator.next()).done, false);
  assert.equal(toolSignalOnA, sameSignalReference, 'exec signal proxy identity unchanged');
  assert.notEqual(receivedSignals[0], originalController.signal);
  assert.ok(mirrorB.describe().liveStreams >= 1);
  await iterator.return();
  assert.equal(originalController.signal.aborted, false, 'closing stream does not abort ToolExecution signal');
  assert.equal(toolSignalOnA.aborted, false);
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);

  // An exec-signal abort propagates through the derived signal to the active B read.
  const second = await fsProxy.streamText(target, toolSignalOnA);
  const secondIterator = second[Symbol.asyncIterator]();
  await secondIterator.next();
  originalController.abort();
  if (!toolSignalOnA.aborted) {
    await new Promise(resolve => toolSignalOnA.addEventListener('abort', resolve, { once: true }));
  }
  await assert.rejects(secondIterator.next(), error => error instanceof FsError && error.code === 'FS_ABORTED');
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);

  const thirdController = new AbortController();
  holder.controller = thirdController;
  const thirdWire = await mirrorA.endpoint.request('test.exportSignal', 'run', {}, { parentRequestId: null }, '1');
  const thirdSignalOnA = aCodec.decode(thirdWire);
  const third = await fsProxy.streamText(target, thirdSignalOnA);
  const thirdIterator = third[Symbol.asyncIterator]();
  await thirdIterator.next();
  assert.equal(mirrorB.describe().liveStreams, 1);
  await mirrorA.close();
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  assert.equal(thirdController.signal.aborted, false, 'mirror close never aborts caller-owned ToolExecution signal');
});

test('A stream rejects invalid pull/close shapes, uses independent parents and retries failed close', TEST_OPTIONS, async t => {
  const host = await TestHost.create();
  await host.addWorker('a', 11);
  await host.addWorker('b', 22);
  const parents = [];
  let mode = 'valid';
  let closeAttempts = 0;
  let failCloseOnce = false;
  const handlersB = new Map([
    ['dsh.fs.stream.streamText', async (_payload, context) => {
      parents.push(['open', context.parentRequestId]);
      return 'stream-1';
    }],
    ['dsh.fs.stream.next', async (_payload, context) => {
      parents.push(['next', context.parentRequestId]);
      if (mode === 'bad-next') return { done: false, value: 42 };
      if (mode === 'bad-done') return { done: 'false', value: 'chunk' };
      return { done: false, value: 'chunk' };
    }],
    ['dsh.fs.stream.close', async (_payload, context) => {
      parents.push(['close', context.parentRequestId]);
      closeAttempts += 1;
      if (failCloseOnce) {
        failCloseOnce = false;
        throw new Error('injected close failure');
      }
      if (mode === 'bad-close') return { closed: true };
      return true;
    }],
  ]);
  const endpointB = await withEpoch(22, () => connectEndpoint({
    ...host.options('b'),
    handlers: handlersB,
  }));
  host.provide('dsh.fs.stream', 'b');
  host.provide('test.businessParent', 'a');
  let fsProxy;
  const handlersA = new Map([
    ['test.businessParent.run', async () => {
      parents.length = 0;
      const stream = await fsProxy.streamText({ targetKey: '/virtual' });
      for await (const chunk of stream) return chunk;
      return 'unreachable';
    }],
  ]);
  const ctxA = new Context();
  const mirrorA = await withEpoch(11, () => createServiceMirror({
    ctx: ctxA,
    handlers: handlersA,
    connection: host.options('a'),
    dshRoot: DSH_ROOT,
  }));
  t.after(async () => {
    await mirrorA.close().catch(() => {});
    await endpointB.close();
    await host.close();
  });
  await mirrorA.replace({ services: [FS_STREAM_DESCRIPTOR] });
  fsProxy = ctxA.reflect.get('fs');

  assert.equal(await mirrorA.endpoint.request('test.businessParent', 'run', {}, { parentRequestId: null }, '1'), 'chunk');
  assert.ok(parents.length >= 3);
  assert.ok(parents.every(([, parent]) => parent === undefined), `stream calls inherited business parent: ${JSON.stringify(parents)}`);

  for (const badMode of ['bad-next', 'bad-done']) {
    mode = badMode;
    const stream = await fsProxy.streamText({ targetKey: '/virtual' });
    await assert.rejects(stream[Symbol.asyncIterator]().next(), error => error.code === 'invalid_request');
  }

  mode = 'valid';
  failCloseOnce = true;
  const stream = await fsProxy.streamText({ targetKey: '/virtual' });
  const iterator = stream[Symbol.asyncIterator]();
  await iterator.next();
  await assert.rejects(iterator.return(), /injected close failure/);
  assert.equal(mirrorA.describe().liveLocalStreams, 1, 'failed close remains tracked for retry');

  mode = 'bad-close';
  const stream2 = await fsProxy.streamText({ targetKey: '/virtual' });
  const iterator2 = stream2[Symbol.asyncIterator]();
  await iterator2.next();
  await assert.rejects(iterator2.return(), error => error.code === 'invalid_request');
  assert.equal(mirrorA.describe().liveLocalStreams, 2);

  // Both failed closes stay retryable through mirror cleanup, with independent parents.
  mode = 'valid';
  parents.length = 0;
  const closeBefore = closeAttempts;
  await mirrorA.close();
  assert.equal(closeAttempts - closeBefore, 2);
  assert.ok(parents.every(([, parent]) => parent === undefined));
});

test('B iterator.return close failures are retryable and B mirror close disposes all native streams', TEST_OPTIONS, async t => {
  const { directory, nativeFs, mirrorB, handlersB } = await realPair(t);
  const file = join(directory, 'b-close.txt');
  await writeFile(file, 'data\n'.repeat(100_000));
  const target = { targetKey: file, displayPath: file };
  let returnAttempts = 0;
  let failReturn = true;
  let badNextShape = false;
  let badReturnShape = false;
  const originalStreamText = nativeFs.streamText.bind(nativeFs);
  nativeFs.streamText = async (value, signal) => {
    const inner = await originalStreamText(value, signal);
    const innerIterator = inner[Symbol.asyncIterator]();
    return {
      [Symbol.asyncIterator]() {
        return {
          next: (...args) => badNextShape
            ? Promise.resolve({ done: false, value: 7 })
            : innerIterator.next(...args),
          return: async value => {
            returnAttempts += 1;
            if (failReturn) throw new Error('B return failed once');
            if (badReturnShape) return { done: false };
            return innerIterator.return(value);
          },
        };
      },
    };
  };
  const context = { version: '1', sync: false };
  const id = await handlersB.get('dsh.fs.stream.streamText')({ args: [target, null] }, context);
  await handlersB.get('dsh.fs.stream.next')({ args: [id] }, context);
  assert.equal(mirrorB.describe().liveStreams, 1);

  await assert.rejects(
    handlersB.get('dsh.fs.stream.close')({ args: [id] }, context),
    /B return failed once/,
  );
  assert.equal(mirrorB.describe().liveStreams, 1);
  failReturn = false;
  assert.equal(await handlersB.get('dsh.fs.stream.close')({ args: [id] }, context), true);
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(returnAttempts, 2);

  // B validates native iterator shapes before encoding pull/close responses.
  badNextShape = true;
  const badNextId = await handlersB.get('dsh.fs.stream.streamText')({ args: [target, null] }, context);
  await assert.rejects(
    handlersB.get('dsh.fs.stream.next')({ args: [badNextId] }, context),
    error => error.code === 'invalid_request',
  );
  badNextShape = false;
  await handlersB.get('dsh.fs.stream.close')({ args: [badNextId] }, context);

  badReturnShape = true;
  const badCloseId = await handlersB.get('dsh.fs.stream.streamText')({ args: [target, null] }, context);
  await assert.rejects(
    handlersB.get('dsh.fs.stream.close')({ args: [badCloseId] }, context),
    error => error.code === 'invalid_request',
  );
  assert.equal(mirrorB.describe().liveStreams, 1);
  badReturnShape = false;
  await handlersB.get('dsh.fs.stream.close')({ args: [badCloseId] }, context);
  assert.equal(mirrorB.describe().liveStreams, 0);

  // Leave a fresh native stream open and let B mirror close return it.
  const returnsBeforeClose = returnAttempts;
  const id2 = await handlersB.get('dsh.fs.stream.streamText')({ args: [target, null] }, context);
  await handlersB.get('dsh.fs.stream.next')({ args: [id2] }, context);
  assert.equal(mirrorB.describe().liveStreams, 1);
  await mirrorB.close();
  assert.equal(returnAttempts - returnsBeforeClose, 1);
});

test('custom iterator return/throw clean before first next and preserve results and references', TEST_OPTIONS, async t => {
  const { directory, mirrorA, mirrorB, fsProxy } = await realPair(t);
  const file = join(directory, 'no-next.txt');
  const text = 'alpha\nbeta\n🙂\n'.repeat(30_000);
  await writeFile(file, text);
  const target = await fsProxy.resolve(file, {});
  await mirrorA.drainReleases();
  await mirrorB.drainReleases();
  const warmA = endpointReferenceStats(mirrorA.endpoint);
  const warmB = endpointReferenceStats(mirrorB.endpoint);

  const stream = await fsProxy.streamText(target);
  assert.equal(stream[Symbol.asyncIterator](), stream);
  assert.equal(typeof stream.return, 'function');
  assert.equal(typeof stream.throw, 'function');
  assert.ok(mirrorB.describe().liveStreams >= 1);
  assert.deepEqual(await stream.return('before-first-next'), { value: 'before-first-next', done: true });
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  await mirrorA.drainReleases();
  await mirrorB.drainReleases();
  assert.deepEqual(endpointReferenceStats(mirrorA.endpoint), warmA);
  assert.deepEqual(endpointReferenceStats(mirrorB.endpoint), warmB);
  assert.deepEqual(await stream.return('again'), { value: 'again', done: true });

  const stream2 = await fsProxy.streamText(target);
  const boom = new Error('throw before first next');
  await assert.rejects(stream2.throw(boom), error => error === boom);
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  await mirrorA.drainReleases();
  await mirrorB.drainReleases();
  assert.deepEqual(endpointReferenceStats(mirrorA.endpoint), warmA);
  assert.deepEqual(endpointReferenceStats(mirrorB.endpoint), warmB);

  const early = await fsProxy.streamText(target);
  await early.next();
  assert.deepEqual(await early.return('kept-value'), { value: 'kept-value', done: true });
  assert.equal(await collect(await fsProxy.streamText(target)), text);
});

test('close cleanup separates revoked routes/epochs from retryable failures and never repeats dead ids', TEST_OPTIONS, async t => {
  const host = await TestHost.create();
  await host.addWorker('a', 11);
  await host.addWorker('b', 22);
  let nextSeq = 0;
  const closeAttempts = new Map();
  let closeBehavior = () => true;
  const handlersB = new Map([
    ['dsh.fs.stream.streamText', async () => `stream-${++nextSeq}`],
    ['dsh.fs.stream.next', async () => ({ done: false, value: 'chunk' })],
    ['dsh.fs.stream.close', async payload => {
      const id = payload.args?.[0];
      closeAttempts.set(id, (closeAttempts.get(id) ?? 0) + 1);
      return closeBehavior(id);
    }],
  ]);
  const endpointB = await withEpoch(22, () => connectEndpoint({
    ...host.options('b'),
    handlers: handlersB,
  }));
  host.provide('dsh.fs.stream', 'b');
  const ctxA = new Context();
  const mirrorA = await withEpoch(11, () => createServiceMirror({
    ctx: ctxA,
    handlers: new Map(),
    connection: host.options('a'),
    dshRoot: DSH_ROOT,
  }));
  t.after(async () => {
    await mirrorA.close().catch(() => {});
    await endpointB.close();
    await host.close();
  });
  await mirrorA.replace({ services: [FS_STREAM_DESCRIPTOR] });
  const fsProxy = ctxA.reflect.get('fs');
  let wireCloseCalls = 0;
  const originalRequest = mirrorA.endpoint.request;
  mirrorA.endpoint.request = function (service, method, ...rest) {
    if (service === 'dsh.fs.stream' && method === 'close') wireCloseCalls += 1;
    return originalRequest.call(this, service, method, ...rest);
  };

  const routeGone = await fsProxy.streamText({ targetKey: '/virtual' });
  host.provide('dsh.fs.stream', undefined);
  assert.deepEqual(await routeGone.return('route-gone'), { value: 'route-gone', done: true });
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  assert.equal(wireCloseCalls, 1);
  assert.deepEqual(await routeGone.return('again'), { value: 'again', done: true });
  assert.equal(wireCloseCalls, 1, 'dead id close was not retried after route removal');

  host.provide('dsh.fs.stream', 'b');
  closeBehavior = () => { throw Object.assign(new Error('retired'), { code: 'binding_retired' }); };
  const retired = await fsProxy.streamText({ targetKey: '/virtual' });
  await retired.return();
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  await retired.return();
  assert.equal(closeAttempts.get('stream-2'), 1);

  closeBehavior = () => { throw Object.assign(new Error('transport lost'), { code: 'outcome_unknown', stage: 'transport' }); };
  const lost = await fsProxy.streamText({ targetKey: '/virtual' });
  await lost.return();
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  assert.equal(closeAttempts.get('stream-3'), 1);

  let failDeadline = true;
  closeBehavior = () => {
    if (failDeadline) throw Object.assign(new Error('close timed out'), { code: 'deadline_exceeded', stage: 'execution' });
    return true;
  };
  const timed = await fsProxy.streamText({ targetKey: '/virtual' });
  await assert.rejects(timed.return(), error => error.code === 'deadline_exceeded');
  assert.equal(mirrorA.describe().liveLocalStreams, 1, 'deadline failure retains retry state');
  failDeadline = false;
  await timed.return();
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  assert.equal(closeAttempts.get('stream-4'), 2);
  await timed.return();
  assert.equal(closeAttempts.get('stream-4'), 2, 'converged id never closed again');
  assert.equal(wireCloseCalls, 5);
});

test('replace and disposeCaller clean streams owned by the fs stream proxy and caller', TEST_OPTIONS, async t => {
  const { directory, ctxA, mirrorA, mirrorB, fsProxy } = await realPair(t);
  const file = join(directory, 'owned.txt');
  await writeFile(file, 'owned data\n'.repeat(50_000));
  const target = await fsProxy.resolve(file, {});

  const one = await fsProxy.streamText(target);
  const two = await fsProxy.streamText(target);
  assert.equal(mirrorB.describe().liveStreams, 2);
  assert.equal(mirrorA.describe().liveLocalStreams, 2);
  await mirrorA.disposeCaller({ uid: 987654321 });
  assert.equal(mirrorA.describe().liveLocalStreams, 2);

  await mirrorA.disposeCaller(ctxA.fiber);
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  await one.return();
  await two.return();
  assert.equal(mirrorB.describe().liveStreams, 0);

  const three = await fsProxy.streamText(target);
  assert.equal(mirrorB.describe().liveStreams, 1);
  await mirrorA.replace({ services: [FS_DESCRIPTOR] });
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  const replacementProxy = ctxA.reflect.get('fs');
  assert.equal(replacementProxy.streamText, undefined);
  await three.return();
  assert.equal(mirrorB.describe().liveStreams, 0);
});

test('mirror.close attempts every stream cleanup and endpoint.close after transient stream failure and converges on retry', TEST_OPTIONS, async t => {
  const host = await TestHost.create();
  await host.addWorker('a', 11);
  await host.addWorker('b', 22);
  let seq = 0;
  const attempts = [];
  let failS1 = true;
  const handlersB = new Map([
    ['dsh.fs.stream.streamText', async () => (seq++ === 0 ? 's1' : 's2')],
    ['dsh.fs.stream.next', async () => ({ done: false, value: 'chunk' })],
    ['dsh.fs.stream.close', async payload => {
      const id = payload.args[0];
      attempts.push(id);
      if (id === 's1' && failS1) throw new Error('injected transient close failure');
      return true;
    }],
  ]);
  const endpointB = await withEpoch(22, () => connectEndpoint({
    ...host.options('b'),
    handlers: handlersB,
  }));
  host.provide('dsh.fs.stream', 'b');
  const ctxA = new Context();
  const mirrorA = await withEpoch(11, () => createServiceMirror({
    ctx: ctxA,
    handlers: new Map(),
    connection: host.options('a'),
    dshRoot: DSH_ROOT,
  }));
  t.after(async () => {
    await mirrorA.close().catch(() => {});
    await endpointB.close();
    await host.close();
  });
  await mirrorA.replace({ services: [FS_STREAM_DESCRIPTOR] });
  const fsProxy = ctxA.reflect.get('fs');
  await fsProxy.streamText({});
  await fsProxy.streamText({});

  let endpointCloseCalls = 0;
  const originalEndpointClose = mirrorA.endpoint.close;
  mirrorA.endpoint.close = (...args) => {
    endpointCloseCalls += 1;
    return originalEndpointClose(...args);
  };

  await assert.rejects(mirrorA.close(), error => error instanceof AggregateError
    && error.errors.some(item => String(item?.message).includes('injected transient close failure')));
  assert.ok(attempts.includes('s1') && attempts.includes('s2'), 'both stream closes attempted');
  assert.equal(endpointCloseCalls, 1, 'endpoint.close attempted despite stream failure');
  assert.equal(mirrorA.describe().liveLocalStreams, 1, 'failed stream retained retry state');

  await mirrorA.close();
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
});

test('dsh.fs.stream.close bypasses nativeTarget and cleans iterators after native fs unload before replace removal', TEST_OPTIONS, async t => {
  const host = await TestHost.create();
  await host.addWorker('a', 11);
  await host.addWorker('b', 22);
  const handlersB = new Map([['adapter.dsh.sync.report', () => ({ accepted: true })]]);
  const ctxB = new Context();
  let mirrorB;
  let mirrorA;
  t.after(async () => {
    await mirrorA?.close().catch(() => {});
    await mirrorB?.close().catch(() => {});
    await host.close();
  });
  mirrorB = await withEpoch(22, () => createServiceMirror({
    ctx: ctxB,
    handlers: handlersB,
    connection: host.options('b'),
    dshRoot: DSH_ROOT,
    testNativeProvider: 'fs-local',
  }));
  const ctxA = new Context();
  mirrorA = await withEpoch(11, () => createServiceMirror({
    ctx: ctxA,
    handlers: new Map(),
    connection: host.options('a'),
    dshRoot: DSH_ROOT,
  }));
  host.provide('dsh.fs', 'b');
  host.provide('dsh.fs.stream', 'b');
  const controller = action => handlersB.get(`adapter.dsh.test.nativeProvider.${action}`);
  await controller('mount')({ cwd: process.cwd() });
  assert.equal(mirrorB.nativeSnapshot().some(item => item.service === 'dsh.fs.stream'), true);
  await mirrorA.replace({ services: [FS_DESCRIPTOR, FS_STREAM_DESCRIPTOR] });

  const file = join(host.directory, 'unload-close.txt');
  await writeFile(file, 'unload close stream\n'.repeat(20_000));
  const target = await ctxA.reflect.get('fs').resolve(file, {});
  const stream = await ctxA.reflect.get('fs').streamText(target);
  const iterator = stream[Symbol.asyncIterator]();
  assert.equal((await iterator.next()).done, false);
  assert.ok(mirrorB.describe().liveStreams >= 1);
  assert.equal(mirrorA.describe().liveLocalStreams, 1);

  // Unload native fs first so nativeTarget('fs') cannot succeed on B.
  await controller('unmount')();
  assert.equal(mirrorB.nativeSnapshot().some(item => item.service === 'dsh.fs.stream'), false);
  const bClosesBefore = mirrorB.describe().calls['dsh.fs.stream.close'] ?? 0;

  await mirrorA.replace({ services: [] });
  assert.equal(mirrorA.describe().liveLocalStreams, 0);
  assert.equal(mirrorB.describe().liveStreams, 0);
  assert.equal((mirrorB.describe().calls['dsh.fs.stream.close'] ?? 0) - bClosesBefore, 1);

  // Retired stream id is not closed again on repeat local return.
  await iterator.return();
  assert.equal((mirrorB.describe().calls['dsh.fs.stream.close'] ?? 0) - bClosesBefore, 1);
});
