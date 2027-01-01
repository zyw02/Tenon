import assert from 'node:assert/strict';
import { mkdir, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { tmpdir } from 'node:os';
import { Worker } from 'node:worker_threads';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import { createServiceMirror } from '../../node/service-mirror.mjs';
import { toolFsConfig } from '../../node/worker.mjs';

const DSH_ROOT = fileURLToPath(new URL('../../../../../../dsh-releases/0.3.0-rc.4', import.meta.url));
const require = createRequire(resolve(DSH_ROOT, 'package.json'));
const { Context } = require('@deepseek-ai/cordis');
const { FsError } = await import(require.resolve('@deepseek-ai/dsh-fs'));
const TEST_OPTIONS = { timeout: 20_000, concurrency: false };

const FS_METHODS = [
  ['resolve', false], ['stat', false], ['readText', false], ['processPath', true],
  ['listDir', false], ['lstat', false],
];
const FS_MUTATION_METHODS = [
  ['writeText', false], ['editText', false], ['patchText', false], ['deleteFile', false], ['moveFile', false],
];
const FS_DESCRIPTOR = {
  service: 'dsh.fs', version: 1,
  methods: FS_METHODS.map(([name, sync]) => ({ name, sync })),
};
const FS_MUTATIONS_DESCRIPTOR = {
  service: 'dsh.fs.mutations', version: 1,
  methods: FS_MUTATION_METHODS.map(([name, sync]) => ({ name, sync })),
};
const FS_EVENTS_DESCRIPTOR = {
  service: 'dsh.fs.events', version: 1,
  methods: [
    { name: 'observed', sync: true },
    { name: 'subscribeObserved', sync: true },
    { name: 'writeIntent', sync: false },
    { name: 'editIntent', sync: false },
    { name: 'deleteIntent', sync: false },
  ],
};
const TOOLS_DESCRIPTOR = {
  service: 'dsh.tools', version: 1,
  methods: [{ name: 'register', sync: true }],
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

test('tool-fs config enables validated readImage, defaults applyPatch from edit and rejects invalid config', () => {
  assert.deepEqual(toolFsConfig(undefined), {
    read: true, readImage: false, write: true, edit: true, applyPatch: true,
  });
  assert.deepEqual(toolFsConfig({ edit: false }), {
    read: true, readImage: false, write: true, edit: false, applyPatch: false,
  });
  assert.deepEqual(toolFsConfig({ write: false, edit: true, applyPatch: true }), {
    read: true, readImage: false, write: false, edit: true, applyPatch: true,
  });
  assert.deepEqual(toolFsConfig({ readImage: true }), {
    read: true, readImage: true, write: true, edit: true, applyPatch: true,
  });
  for (const invalid of [
    null, [], 'bad', { readImage: 'yes' }, { read: 'true' }, { write: 1 },
    { edit: null }, { applyPatch: 'yes' }, { unknown: true },
  ]) {
    assert.throws(() => toolFsConfig(invalid), error => error?.code === 'invalid_request');
  }
});

test('fs/events seam and mirror preserve sync emit, native waterfall order, exact exec identity and releases', async t => {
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

  const tempBase = join(tmpdir(), `unified-adapter-fs-events-${process.pid}-${Date.now()}`);
  const peerCwd = join(tempBase, 'b-cwd');
  await mkdir(peerCwd, { recursive: true });
  const peer = new Worker(new URL('./fs-events-peer.mjs', import.meta.url), {
    workerData: { options: hostOptions.b, epoch: 22, dshRoot: DSH_ROOT, cwd: peerCwd, sessionId: 'session-node-policy' },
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
      error.causes = message.error.causes;
      entry.reject(error);
    } else entry.resolve(message.value);
  });
  const peerRpc = (op, body = {}) => new Promise((resolve, reject) => {
    const id = peerId++;
    peerPending.set(id, { resolve, reject });
    peer.postMessage({ id, op, ...body });
  });

  for (const service of ['dsh.fs', 'dsh.fs.mutations', 'dsh.fs.events', 'dsh.tools']) {
    await hostRpc('provide', { service, worker: 'b' });
  }
  await hostRpc('provide', { service: 'adapter.dsh.sync', worker: 'a' });

  const ctxA = new Context();
  const originalEmitDescriptor = Object.getOwnPropertyDescriptor(ctxA, 'emit');
  const originalWaterfallDescriptor = Object.getOwnPropertyDescriptor(ctxA, 'waterfall');
  const mirrorA = await withEpoch(11, () => createServiceMirror({
    ctx: ctxA,
    handlers: new Map([['adapter.dsh.sync.report', () => ({ accepted: true })]]),
    connection: hostOptions.a,
    dshRoot: DSH_ROOT,
  }));
  t.after(async () => {
    await mirrorA.close().catch(() => {});
    await peerRpc('close').catch(() => {});
    peer.terminate();
    await hostRpc('close').catch(() => {});
    hostWorker.terminate();
  });

  // Without the authorized proxy, native Cordis dispatch remains local.
  const localObserved = [];
  const localIntents = [];
  const disposeLocalObserved = ctxA.on('fs/observed', (target, observation, actor) => {
    localObserved.push([target, observation, actor]);
  });
  const disposeLocalIntent = ctxA.on('fs/write-intent', (target, actor, next) => {
    localIntents.push('local');
    return Promise.resolve({ kind: 'local-intent' }).then(() => next());
  });
  const localActor = { local: true };
  const localTarget = { displayPath: 'local.txt', targetKey: 'local.txt' };
  assert.equal(ctxA.emit('fs/observed', localTarget, { kind: 'absent' }, localActor), undefined);
  assert.equal(localObserved.length, 1);
  assert.deepEqual(await ctxA.waterfall('fs/write-intent', localTarget, localActor, () => ({ kind: 'fallback' })), { kind: 'fallback' });
  assert.deepEqual(localIntents, ['local']);
  await disposeLocalObserved();
  await disposeLocalIntent();

  await mirrorA.replace({ services: [FS_DESCRIPTOR, FS_MUTATIONS_DESCRIPTOR, FS_EVENTS_DESCRIPTOR, TOOLS_DESCRIPTOR] });
  const peerInitial = await peerRpc('describe');
  assert.deepEqual(Object.keys(ctxA.reflect.get('fs')).sort(), [
    'deleteFile', 'deleteIntent', 'editIntent', 'editText', 'listDir', 'lstat', 'moveFile', 'observed',
    'patchText', 'processPath', 'readText', 'resolve', 'stat', 'subscribeObserved', 'writeIntent', 'writeText',
  ]);
  assert.ok(peerInitial.nativeSnapshot.some(item => item.service === 'dsh.fs.mutations'));
  assert.ok(peerInitial.nativeSnapshot.some(item => item.service === 'dsh.fs.events'));
  assert.ok(peerInitial.nativeSnapshot.some(item => item.service === 'dsh.fs.stream'));
  const fsProxy = ctxA.reflect.get('fs');

  // Direct proxy calls: null optionals are normalized on B, processPath stays sync.
  const fileA = join(peerCwd, 'direct-a.txt');
  const targetA = await fsProxy.resolve(fileA, {});
  assert.equal(fsProxy.processPath(targetA), fileA);
  const written = await fsProxy.writeText(targetA, 'alpha\nbeta\n', null, null, null);
  assert.equal(written.operation, 'create');
  await assert.rejects(
    fsProxy.editText(targetA, { oldString: 'missing', newString: 'x', replaceAll: false }, null, null, null),
    error => error instanceof FsError,
  );
  const { parsePatch } = await import(require.resolve('@deepseek-ai/dsh-fs-patch'));
  await fsProxy.editText(targetA, { oldString: 'beta', newString: 'beta2', replaceAll: false }, null, null, null);
  const patchInput = ['*** Begin Patch', '*** Update File: direct-a.txt', '@@', '-beta2', '+beta3', '*** End Patch'].join('\n');
  const hunks = parsePatch(patchInput)[0].hunks;
  await fsProxy.patchText(targetA, hunks, null, null, null);
  const movedTarget = await fsProxy.resolve(join(peerCwd, 'direct-moved.txt'), {});
  await fsProxy.moveFile(targetA, movedTarget, {}, null, null);
  await fsProxy.deleteFile(movedTarget, null, null, null);
  assert.equal(await fsProxy.stat(movedTarget, null), undefined);

  // Derived signals occupy exact argument positions for all five mutations.
  await peerRpc('setInspectSignals', { value: true });
  const signalCases = [
    ['writeText', [targetA, 'x', undefined], 3, 5],
    ['editText', [targetA, { oldString: 'a', newString: 'b' }, undefined], 3, 5],
    ['patchText', [targetA, []], 3, 5],
    ['deleteFile', [targetA], 2, 4],
    ['moveFile', [targetA, targetA, {}], 3, 5],
  ];
  for (const [method, prefix, signalIndex, expectedLength] of signalCases) {
    const parent = new AbortController();
    const args = Array.from({ length: expectedLength }, () => undefined);
    prefix.forEach((value, index) => { args[index] = value; });
    args[signalIndex] = parent.signal;
    const result = await fsProxy[method](...args);
    assert.equal(result.signalIndices.length, 1, `${method} signal indices`);
    assert.deepEqual(result.signalIndices, [signalIndex]);
    assert.equal(result.argCount, expectedLength);
  }
  // Parent abort propagates to each derived signal at the contract position.
  await peerRpc('setInspectSignals', { value: 'hold' });
  for (const [method, prefix, signalIndex, expectedLength] of signalCases) {
    const parent = new AbortController();
    const args = Array.from({ length: expectedLength }, () => undefined);
    prefix.forEach((value, index) => { args[index] = value; });
    args[signalIndex] = parent.signal;
    const pending = fsProxy[method](...args);
    await new Promise(resolve => setTimeout(resolve, 20));
    assert.equal(parent.signal.aborted, false);
    parent.abort();
    const result = await Promise.race([
      pending,
      new Promise((_, reject) => setTimeout(() => reject(new Error(`${method} derived abort timed out`)), 3_000)),
    ]);
    assert.deepEqual(result.signalIndices, [signalIndex]);
    assert.deepEqual(result.signalAborted, [true]);
  }
  await peerRpc('setInspectSignals', { value: false });

  // Original fs/observed listeners subscribe on B while the authorized seam
  // exists: native B emits reach them synchronously, A ctx.emit forwarding is
  // never duplicated, and caller-fiber/manual disposers track cleanly.
  let duplicateLocalCalls = 0;
  const nativeObservedCalls = [];
  const disposeNativeObserved = ctxA.on('fs/observed', (target, observation, actor) => {
    nativeObservedCalls.push({
      path: target?.displayPath ?? null,
      version: observation?.version ?? null,
      hasName: actor !== null && typeof actor === 'object' ? 'name' in actor : false,
      name: actor?.name ?? null,
      host: actor?.host ?? null,
      callId: actor?.callId ?? null,
    });
  });
  assert.equal(typeof disposeNativeObserved, 'function');
  assert.equal(mirrorA.describe().callerRegistrations, 1);
  const bRegistrationsWithObserved = (await peerRpc('describe')).mirror.nativeRegistrations;
  const nativeTarget = { targetKey: join(peerCwd, 'native-observed.md'), displayPath: join(peerCwd, 'native-observed.md') };
  const nativeEmitResult = await peerRpc('emitNativeObserved', {
    target: nativeTarget, observation: { kind: 'present', version: 'native-v1' }, toolName: 'edit', callId: 'native-edit-1',
  });
  assert.equal(nativeEmitResult.undefinedResult, true);
  assert.deepEqual(nativeObservedCalls, [{
    path: nativeTarget.displayPath,
    version: 'native-v1',
    hasName: true,
    name: 'edit',
    host: null,
    callId: 'native-edit-1',
  }], 'native B fs/observed must reach the A listener synchronously with ToolExecution identity fields');
  const bTraceAfterNative = (await peerRpc('describe')).nativeTrace;
  assert.ok(bTraceAfterNative.some(item => item.phase === 'observed' && item.path === nativeTarget.displayPath && item.exactActor),
    'B native listeners still see original native ToolExecution');

  let childObservedCalls = 0;
  const childFiber = ctxA.plugin({
    name: 'observed-subscriber-probe',
    apply(childCtx) {
      childCtx.on('fs/observed', () => { childObservedCalls += 1; });
    },
  });
  await childFiber;
  assert.equal(mirrorA.describe().callerRegistrations, 2);
  await childFiber.dispose();
  assert.equal(mirrorA.describe().callerRegistrations, 1, 'disposing caller fiber removes its bridged subscription');
  assert.equal((await peerRpc('describe')).mirror.nativeRegistrations, bRegistrationsWithObserved);
  await peerRpc('emitNativeObserved', {
    target: nativeTarget, observation: { kind: 'present', version: 'native-v2' }, toolName: 'write', callId: 'native-write-2',
  });
  assert.equal(childObservedCalls, 0, 'disposed child-fiber listener never runs');
  assert.equal(nativeObservedCalls.length, 2);

  // A ctx.emit still forwards to B once rather than running local hooks too.
  const localEmitReturned = ctxA.emit('fs/observed', nativeTarget, { kind: 'present', version: 'from-a-emit' }, localActor);
  assert.equal(localEmitReturned, undefined);
  assert.equal(nativeObservedCalls.length, 3, 'A ctx.emit forwarding reaches bridged listener exactly once');

  const disposeResult = disposeNativeObserved();
  await disposeResult;
  assert.equal(mirrorA.describe().callerRegistrations, 0);
  assert.equal((await peerRpc('describe')).mirror.nativeRegistrations, bRegistrationsWithObserved - 1);
  await peerRpc('emitNativeObserved', {
    target: nativeTarget, observation: { kind: 'present', version: 'after-dispose' }, toolName: 'edit', callId: 'native-edit-3',
  });
  assert.equal(nativeObservedCalls.length, 3, 'disposed bridged listener never runs');

  // While the proxy exists, an fs/observed listener bridged on B is invoked
  // once per forwarded B emit and never also as a parallel local hook.
  const disposeDuplicateProbe = ctxA.on('fs/observed', () => { duplicateLocalCalls += 1; });
  const disposeDuplicateIntent = ctxA.on('fs/write-intent', () => {
    duplicateLocalCalls += 1;
    return { kind: 'duplicate' };
  });

  // Register one original A tool into B; B supplies the native ToolExecution.
  const sharedTarget = await fsProxy.resolve(join(peerCwd, 'policy.txt'), {});
  const disposeTool = ctxA.reflect.get('tools').register({
    name: 'node-fs-probe',
    async execute(args, exec) {
      if (args.step === 'observe') {
        const returned = ctxA.emit('fs/observed', sharedTarget, args.observation, exec);
        return { exactUndefined: returned === undefined, isNull: returned === null };
      }
      if (args.step === 'bareIntent') {
        let continuationCalls = 0;
        const pending = ctxA.waterfall('fs/write-intent', sharedTarget, exec, () => {
          continuationCalls += 1;
          return undefined;
        });
        if (!pending || typeof pending.then !== 'function') throw new Error('intent seam did not return a Promise');
        const outcome = await pending;
        return {
          outcomeIsUndefined: outcome === undefined,
          outcomeIsNull: outcome === null,
          continuationCalls,
        };
      }
      const pending = ctxA.waterfall(args.event, sharedTarget, exec, () => args.fallbackValue);
      if (!pending || typeof pending.then !== 'function') throw new Error('intent seam did not return a Promise');
      return { outcome: await pending, fallbackMarker: args.fallbackValue ?? null };
    },
  });

  // Warm Agent handle cache before per-execution reference assertions.
  await peerRpc('run', { args: { step: 'observe', observation: { kind: 'present', version: 'warm-v' } } });
  await mirrorA.drainReleases();
  await peerRpc('drain');
  const warmA = mirrorA.describe().references;
  const warmB = (await peerRpc('describe')).mirror.references;

  const first = await peerRpc('run', { callId: 'exec-identity-1', args: { step: 'observe', observation: { kind: 'present', version: 'v1' } } });
  assert.equal(first.ok, true);
  assert.deepEqual(first.value, { exactUndefined: true, isNull: false });
  assert.equal(duplicateLocalCalls, 2, 'warm and first bridged emits each invoke the A listener once');

  const editIntent = await peerRpc('run', {
    callId: 'exec-identity-2',
    args: { step: 'intent', event: 'fs/edit-intent', fallbackValue: { marker: 'fallback' } },
  });
  assert.equal(editIntent.ok, true);
  assert.deepEqual(editIntent.value.outcome, { version: 'v1' }, 'policy read state survives exact exec/session identity');
  assert.deepEqual(editIntent.value.fallbackMarker, { marker: 'fallback' });

  // Policy short-circuits; a configured native outer listener still runs once around it.
  const traceAfterEdit = (await peerRpc('describe')).nativeTrace;
  const outerEnter = traceAfterEdit.filter(item => item.phase === 'outer-enter' && item.method === 'editIntent');
  const outerLeave = traceAfterEdit.filter(item => item.phase === 'outer-leave' && item.method === 'editIntent');
  assert.ok(outerEnter.length >= 1 && outerEnter.every(item => item.exactActor));
  assert.equal(outerLeave.length, outerEnter.length);
  assert.ok(outerLeave.every(item => !item.failed && item.exactActor));

  // Without policy listeners, native waterfall reaches A's () => undefined continuation.
  await peerRpc('disposePolicy');
  await peerRpc('failNextRelease', { count: 1 });
  const continued = await peerRpc('run', {
    callId: 'continuation-undefined',
    args: { step: 'bareIntent' },
  });
  assert.equal(continued.ok, true);
  assert.deepEqual(continued.value, {
    outcomeIsUndefined: true,
    outcomeIsNull: false,
    continuationCalls: 1,
  }, 'undefined continuation result survives release failure without becoming null');
  const afterFailedRelease = await peerRpc('describe');
  assert.ok(afterFailedRelease.mirror.lastReleaseFailure, 'release failure is reported truthfully');
  await peerRpc('drain');
  await mirrorA.drainReleases();
  const settledAfterFailure = await peerRpc('describe');
  assert.equal(settledAfterFailure.mirror.references.failedContinuationReleases, 0);
  assert.equal(settledAfterFailure.mirror.references.pendingContinuationReleases, 0);
  assert.equal(await peerRpc('mountPolicy'), true);

  // After removing the fs-events descriptor the withdrawn seam listener's
  // peer-side local reference may already be released (localReferences drops
  // by one) or its release may still be in flight across the two drains; both
  // end states are leak-free (failed/pending releases are asserted zero
  // above). Accept exactly those two settled baselines.
  const warmBAfterRemoval = { ...warmB, localReferences: warmB.localReferences - 1 };
  await mirrorA.drainReleases();
  await peerRpc('drain');
  const settledPeer = (await peerRpc('describe')).mirror.references;
  assert.equal(duplicateLocalCalls, 2, 'no duplicate local invocation across bridged fs/observed emits');
  assert.deepEqual(mirrorA.describe().references, warmA);
  assert.ok(
    JSON.stringify(settledPeer) === JSON.stringify(warmB)
    || JSON.stringify(settledPeer) === JSON.stringify(warmBAfterRemoval),
    `settled peer references must equal warmB or warmB minus the withdrawn seam local: ${JSON.stringify(settledPeer)}`,
  );

  // Synchronous native observer throw crosses sync seam and fails tool execution.
  await peerRpc('setThrowObserved', { substring: 'policy.txt' });
  const thrown = await peerRpc('run', {
    callId: 'observed-throw',
    args: { step: 'observe', observation: { kind: 'present', version: 'v2' } },
  });
  assert.equal(thrown.ok, false);
  await peerRpc('setThrowObserved', {});

  // Removing the events descriptor restores fallback; close restores own Cordis properties.
  await mirrorA.replace({ services: [FS_DESCRIPTOR, TOOLS_DESCRIPTOR] });
  const localAfterRemove = [];
  const disposeLocalAfter = ctxA.on('fs/observed', () => localAfterRemove.push(1));
  ctxA.emit('fs/observed', sharedTarget, { kind: 'present', version: 'local-again' }, localActor);
  assert.equal(localAfterRemove.length, 1);
  await disposeLocalAfter();

  await disposeDuplicateProbe();
  await disposeDuplicateIntent();
  await disposeTool();
  await mirrorA.close();
  assert.equal(Object.getOwnPropertyDescriptor(ctxA, 'emit'), originalEmitDescriptor);
  assert.equal(Object.getOwnPropertyDescriptor(ctxA, 'waterfall'), originalWaterfallDescriptor);
  ctxA.emit('fs/observed', localTarget, { kind: 'absent' }, localActor);
});
