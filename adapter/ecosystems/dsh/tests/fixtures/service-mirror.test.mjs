import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { setTimeout as delay } from 'node:timers/promises';
import { join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { Worker } from 'node:worker_threads';
import test from 'node:test';
import { connectEndpoint } from '../../../../interop/node/endpoint.mjs';
import { createValueCodec, endpointReferenceStats } from '../../../../interop/node/proxy.mjs';
import { TestHost } from '../../../../interop/node/test/host.mjs';
import { createServiceMirror } from '../../node/service-mirror.mjs';

const DSH_ROOT = fileURLToPath(new URL('../../../../../../dsh-releases/0.3.0-rc.4', import.meta.url));
const require = createRequire(resolve(DSH_ROOT, 'package.json'));
const { Context } = require('@deepseek-ai/cordis');
const { FsError } = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-fs')).href);
const { carrierKeyOf, isScopeCarrier } = await import(
  pathToFileURL(require.resolve('@deepseek-ai/dsh-scope')).href
);
const TEST_OPTIONS = { timeout: 10_000, concurrency: false };
const FS_DESCRIPTOR = {
  service: 'dsh.fs',
  version: 1,
  methods: [
    { name: 'resolve', sync: false },
    { name: 'stat', sync: false },
    { name: 'readText', sync: false },
    { name: 'processPath', sync: true },
    { name: 'listDir', sync: false },
    { name: 'lstat', sync: false },
  ],
};
const TOOLS_DESCRIPTOR = {
  service: 'dsh.tools',
  version: 1,
  methods: [{ name: 'register', sync: true }],
};
const TOOLS_LOOKUP_DESCRIPTOR = {
  service: 'dsh.tools.lookup',
  version: 1,
  methods: [{ name: 'get', sync: true }],
};
const FS_MUTATIONS_DESCRIPTOR = {
  service: 'dsh.fs.mutations',
  version: 1,
  methods: [
    { name: 'writeText', sync: false },
    { name: 'editText', sync: false },
    { name: 'patchText', sync: false },
    { name: 'deleteFile', sync: false },
    { name: 'moveFile', sync: false },
  ],
};
const FS_EVENTS_DESCRIPTOR = {
  service: 'dsh.fs.events',
  version: 1,
  methods: [
    { name: 'observed', sync: true },
    { name: 'subscribeObserved', sync: true },
    { name: 'writeIntent', sync: false },
    { name: 'editIntent', sync: false },
    { name: 'deleteIntent', sync: false },
  ],
};
const FS_STREAM_DESCRIPTOR = {
  service: 'dsh.fs.stream',
  version: 1,
  methods: [
    { name: 'streamText', sync: false },
    { name: 'next', sync: false },
    { name: 'close', sync: false },
  ],
};
const FS_BYTES_DESCRIPTOR = {
  service: 'dsh.fs.bytes',
  version: 1,
  methods: [{ name: 'readBytes', sync: false }],
};
const TOOLS_ROOT_DESCRIPTOR = {
  service: 'dsh.tools.root',
  version: 1,
  methods: [{ name: 'setRoot', sync: true }],
};
const SYSTEM_PROMPT_DESCRIPTOR = {
  service: 'dsh.systemPrompt',
  version: 1,
  methods: [
    { name: 'section', sync: true },
    { name: 'getSectionOrder', sync: true },
  ],
};
const TERMINALS_DESCRIPTOR = {
  service: 'dsh.terminals',
  version: 1,
  methods: [
    { name: 'spawn', sync: false },
    { name: 'startSend', sync: true },
    { name: 'read', sync: true },
    { name: 'kill', sync: false },
    { name: 'list', sync: true },
  ],
};
const WEB_DESCRIPTOR = {
  service: 'dsh.web',
  version: 1,
  methods: [{ name: 'registerFetchProvider', sync: true }],
};
const SESSION_PROJECTIONS_DESCRIPTOR = {
  service: 'dsh.sessionProjections',
  version: 1,
  methods: [
    { name: 'register', sync: true },
    { name: 'ready', sync: false },
    { name: 'dispose', sync: false },
  ],
};
const AGENT_PRE_STEP_DESCRIPTOR = {
  service: 'dsh.agent.preStep',
  version: 1,
  methods: [{ name: 'subscribe', sync: true }],
};

async function waitFor(predicate, timeoutMs = 4_000) {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() >= deadline) throw new Error('timed out waiting for condition');
    await delay(5);
  }
}

function makeRpc(endpointPort) {
  let nextId = 1;
  const pending = new Map();
  endpointPort.on('message', message => {
    const entry = pending.get(message?.id);
    if (!entry) return;
    pending.delete(message.id);
    if (message.error) entry.reject(new Error(message.error));
    else entry.resolve(message);
  });
  return (op, body = {}) => new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    endpointPort.postMessage(op.startsWith('peer:')
      ? { id, type: 'rpc', op: op.slice(5), body }
      : { ...body, id, op });
  });
}

async function syncMirrorFixture(t) {
  const hostWorker = new Worker(new URL('../../../../interop/node/test/host-worker.mjs', import.meta.url));
  const hostReady = await new Promise((resolve, reject) => {
    hostWorker.once('message', message => {
      if (message?.type === 'ready') resolve(message);
    });
    hostWorker.once('error', reject);
  });
  const hostRpc = makeRpc(hostWorker);
  const peerWorker = new Worker(new URL('./service-mirror-peer.mjs', import.meta.url), {
    workerData: { options: hostReady.optionsB, epoch: 22, dshRoot: DSH_ROOT },
  });
  const peerRpcRaw = makeRpc(peerWorker);
  const peerRpc = (op, body) => peerRpcRaw(op, body).then(message => message.result);
  await new Promise((resolve, reject) => {
    const onMessage = message => {
      if (message?.type !== 'ready') return;
      peerWorker.off('message', onMessage);
      peerWorker.off('error', onError);
      resolve();
    };
    const onError = error => reject(error);
    peerWorker.on('message', onMessage);
    peerWorker.once('error', onError);
  });
  const ctx = new Context();
  const mirror = await withEpoch(11, () => createServiceMirror({
    ctx,
    handlers: new Map(),
    connection: hostReady.optionsA,
    dshRoot: DSH_ROOT,
  }));
  for (const service of [
    'dsh.tools',
    'dsh.tools.lookup',
    'dsh.tools.root',
    'dsh.systemPrompt',
    'dsh.terminals',
    'dsh.web',
    'dsh.sessionProjections',
    'dsh.agent.preStep',
  ]) {
    await hostRpc('provide', { service, worker: 'b' });
  }
  t.after(async () => {
    try { await mirror.close(); } catch (e) { }
    try { await Promise.race([peerRpc('peer:close'), delay(2_000)]); } catch {}
    try { await peerWorker.terminate(); } catch {}
    try { await mirror.endpoint.close(); } catch {}
    try { await hostRpc('close'); } catch {}
    try { await hostWorker.terminate(); } catch {}
  });
  return { hostRpc, peerRpc, ctx, mirror };
}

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

const SKILLS_PROVIDER_DESCRIPTOR = {
  service: 'dsh.skills.provider',
  version: 1,
  methods: [{ name: 'registerProvider', sync: true }],
};
const SKILLS_DESCRIPTOR = {
  service: 'dsh.skills', version: 1,
  methods: [{ name: 'list', sync: false }, { name: 'get', sync: false }, { name: 'snapshot', sync: false }],
};

async function fixture(t, { beforeReport } = {}) {
  const host = await TestHost.create();
  await host.addWorker('a', 11);
  await host.addWorker('b', 22);
  const reports = [];
  const handlersB = new Map([
    ['adapter.dsh.sync.report', payload => {
      beforeReport?.(payload);
      reports.push(structuredClone(payload));
      return { accepted: true };
    }],
  ]);
  const b = await withEpoch(22, () => connectEndpoint({
    ...host.options('b'),
    handlers: handlersB,
  }));
  host.provide('adapter.dsh.sync', 'b');
  const ctx = new Context();
  const handlers = new Map();
  const mirror = await withEpoch(11, () => createServiceMirror({
    ctx,
    handlers,
    connection: host.options('a'),
    dshRoot: DSH_ROOT,
    testNativeProvider: 'fs-local',
  }));
  t.after(async () => {
    await mirror.close();
    await b.close();
    await host.close();
  });
  const controller = action => handlers.get(`adapter.dsh.test.nativeProvider.${action}`);
  return { host, ctx, handlers, mirror, reports, controller, b, handlersB };
}

function lastServices(reports) {
  return reports.at(-1)?.services;
}

test('flush gates reports and real fs-local drives native snapshots', TEST_OPTIONS, async t => {
  const { mirror, reports, controller } = await fixture(t);
  await delay(10);
  assert.equal(reports.length, 0, 'must not report before the first flush');
  assert.deepEqual(mirror.nativeSnapshot(), []);

  await mirror.flush();
  assert.equal(reports.length, 1);
  assert.deepEqual(lastServices(reports), []);

  await controller('mount')({ cwd: process.cwd() });
  await mirror.flush();
  assert.deepEqual(lastServices(reports), [
    FS_DESCRIPTOR,
    FS_MUTATIONS_DESCRIPTOR,
    FS_EVENTS_DESCRIPTOR,
    FS_STREAM_DESCRIPTOR,
    FS_BYTES_DESCRIPTOR,
  ]);
  assert.equal(mirror.describe().controller.state, 'mounted');

  await controller('unmount')();
  await mirror.flush();
  assert.deepEqual(lastServices(reports), []);
  assert.equal(mirror.describe().controller.state, 'unmounted');
});

test('remote proxies never replace or impersonate native services', TEST_OPTIONS, async t => {
  const { ctx, mirror, reports, controller } = await fixture(t);
  await mirror.flush();
  await mirror.replace({ services: [FS_DESCRIPTOR] });
  assert.equal(mirror.describe().mirroredServices[0].service, 'dsh.fs');
  assert.equal(typeof ctx.reflect.get('fs').readText, 'function');
  assert.deepEqual(mirror.nativeSnapshot(), [], 'a remote proxy is not a native provider');
  await mirror.flush();
  assert.ok(reports.every(report => report.services.every(service => service.service !== 'dsh.fs')));

  await mirror.replace({ services: [] });
  await controller('mount')({ cwd: process.cwd() });
  await assert.rejects(
    () => mirror.replace({ services: [FS_DESCRIPTOR] }),
    /existing native service|failed to replace/,
  );
  assert.equal(mirror.describe().nativeServices[0].service, 'dsh.fs');

  const disposing = controller('unmount')();
  assert.deepEqual(
    mirror.nativeSnapshot(),
    [],
    'strict ACTIVE lookup must reject a provider that is unloading even if its old value remains stored',
  );
  await disposing;
});

test('domain errors cross real mirror requests as native error classes', TEST_OPTIONS, async t => {
  const { ctx, mirror, host, handlersB, b } = await fixture(t);
  const bCodec = createValueCodec(b);
  handlersB.set('dsh.fs.readText', async payload => {
    const input = bCodec.decode(payload.args[0]);
    bCodec.decode(payload.args[1]);
    if (input === 'permission') {
      throw Object.assign(new Error('permission denied with domain metadata'), {
        code: 'permission_denied',
        name: 'FsError',
        domainCode: 'FS_NOT_FOUND',
      });
    }
    if (input === 'cancelled') {
      throw Object.assign(new Error('cancelled with domain metadata'), {
        code: 'cancelled',
        name: 'FsError',
        domainCode: 'FS_NOT_FOUND',
      });
    }
    throw new FsError('missing.txt not found', 'FS_NOT_FOUND');
  });
  handlersB.set('dsh.fs.resolve', async payload => {
    const failure = new Error('lookalike without domainCode');
    failure.name = 'FsError';
    if (payload?.args?.[0]?.kind === 'spoof') {
      failure.code = 'internal';
      failure.domainCode = 'outcome_unknown';
      failure.message = 'spoofed domainCode';
      throw failure;
    }
    if (payload?.args?.[0]?.kind === 'unknown-name') {
      throw Object.assign(new Error('unknown domain class'), {
        name: 'UnknownDomainClass',
        code: 'UNKNOWN_DOMAIN_CODE',
      });
    }
    throw failure;
  });
  host.provide('dsh.fs', 'b');
  await mirror.replace({ services: [FS_DESCRIPTOR] });

  const fs = ctx.reflect.get('fs');
  const parent = new AbortController();
  await assert.rejects(fs.readText('missing.txt', parent.signal), error => {
    assert.ok(error instanceof FsError);
    assert.equal(error.name, 'FsError');
    assert.equal(error.code, 'FS_NOT_FOUND');
    assert.equal(error.message, 'missing.txt not found');
    assert.ok(typeof error.stack === 'string' && error.stack.length > 0);
    return true;
  });
  assert.equal(parent.signal.aborted, false);

  await assert.rejects(fs.resolve('missing.txt'), error => {
    assert.equal(error instanceof FsError, false);
    assert.equal(error.name, 'Error');
    assert.equal(error.code, 'internal');
    return true;
  });

  await assert.rejects(fs.resolve({ kind: 'spoof' }), error => {
    assert.equal(error instanceof FsError, false);
    assert.equal(error.name, 'Error');
    assert.equal(error.code, 'internal');
    assert.equal(error.domainCode, undefined);
    return true;
  });
  await assert.rejects(fs.resolve({ kind: 'unknown-name' }), error => {
    assert.equal(error instanceof FsError, false);
    assert.equal(error.name, 'Error');
    assert.equal(error.domainName, 'UnknownDomainClass');
    assert.equal(error.domainCode, 'UNKNOWN_DOMAIN_CODE');
    assert.equal(error.code, 'internal');
    return true;
  });

  for (const failure of ['permission', 'cancelled']) {
    await assert.rejects(fs.readText(failure, parent.signal), error => {
      assert.equal(error instanceof FsError, false);
      assert.equal(error.code, failure === 'permission' ? 'permission_denied' : 'cancelled');
      assert.equal(error.name, failure === 'permission' ? 'Error' : 'AbortError');
      return true;
    });
  }
});

test('native handlers call the real provider and reject unavailable services', TEST_OPTIONS, async t => {
  const { host, handlers, mirror, controller } = await fixture(t);
  const readText = handlers.get('dsh.fs.readText');
  await assert.rejects(
    () => Promise.resolve().then(() => readText({ args: [null, null] }, { version: '1', sync: false })),
    error => error.code === 'dependency_unavailable',
  );

  await controller('mount')({ cwd: process.cwd() });
  const marker = join(host.directory, 'marker.txt');
  await writeFile(marker, 'real fs-local marker\n');
  const resolveHandler = handlers.get('dsh.fs.resolve');
  const target = await resolveHandler({
    args: [marker, {}],
  }, { version: '1', sync: false });
  const processPath = handlers.get('dsh.fs.processPath')({
    args: [target],
  }, { version: '1', sync: true });
  assert.equal(processPath, marker);
  const text = await readText({
    args: [target],
  }, { version: '1', sync: false });
  assert.equal(text, 'real fs-local marker\n');
});

test('failed reports stay dirty and flush retries the full snapshot', TEST_OPTIONS, async t => {
  let failures = 1;
  const { mirror, reports } = await fixture(t, {
    beforeReport() {
      if (failures > 0) {
        failures -= 1;
        throw new Error('injected report failure');
      }
    },
  });
  await assert.rejects(() => mirror.flush(), /injected report failure/);
  assert.equal(mirror.describe().dirty, true);
  assert.equal(reports.length, 0);
  await mirror.flush();
  assert.equal(mirror.describe().dirty, false);
  assert.deepEqual(lastServices(reports), []);
});

test('user questions respect native waits and inherited deadlines', TEST_OPTIONS, async t => {
  const { ctx, mirror, host, handlersB } = await fixture(t);
  const service = 'dsh.userQuestions';
  const methods = ['ask', 'askTimed'].map(name => ({ name, sync: false }));
  for (const { name } of methods) handlersB.set(service + '.' + name, () => true);
  host.provide(service, 'b');
  await mirror.replace({ services: [{ service, version: 1, methods }] });
  const questions = ctx.reflect.get('userQuestions');
  const deadline = () => host.received.findLast(({ frame }) => frame.service === service).frame.deadline;
  await questions.ask({});
  assert.equal(deadline(), undefined);
  const before = Date.now();
  await questions.askTimed({}, 'wait', 600_000);
  assert.ok(deadline() >= before + 630_000 && deadline() <= Date.now() + 630_000);
  await questions.askTimed({}, 'max', 2_147_483_000);
  assert.equal(deadline(), undefined, 'timer overflow must not turn into a 1ms wait');
  const parent = { requestId: 'parent', deadline: Date.now() + 5_000 };
  await mirror.endpoint.runWithRequestContext(parent, () => questions.ask({}));
  assert.equal(deadline(), parent.deadline);
  await mirror.endpoint.runWithRequestContext(parent, () => questions.askTimed({}, 'wait', 600_000));
  assert.equal(deadline(), parent.deadline);
});

test('only ask_user_question execution defers its timeout to the nested ask', TEST_OPTIONS, async t => {
  const { ctx, host, handlers, b } = await fixture(t);
  const codec = createValueCodec(b);
  const tools = new Map();
  ctx.provide('tools', {
    register(tool) {
      tools.set(tool.name, tool);
      return () => tools.delete(tool.name);
    },
  });
  for (const name of ['ask_user_question', 'bash']) {
    handlers.get('dsh.tools.register')({
      args: [codec.encode({ name, execute: async () => true })],
    }, { version: '1', sync: true });
    const before = Date.now();
    await tools.get(name).execute({}, {
      callId: name, name, arguments: {}, host: {}, token: Symbol(), deferContext() {},
      signal: new AbortController().signal,
    });
    const { frame } = host.received.findLast(({ frame }) => frame.method === 'invoke');
    if (name === 'ask_user_question') assert.equal(frame.deadline, undefined);
    else assert.ok(frame.deadline >= before + 305_000 && frame.deadline <= Date.now() + 305_000);
  }
});

test('native registration disposers remain synchronous', TEST_OPTIONS, async t => {
  const { ctx, handlers, mirror } = await fixture(t);
  const tools = new Set();
  const sections = new Set();
  ctx.provide('tools', {
    register(tool) {
      tools.add(tool.name);
      return () => tools.delete(tool.name);
    },
  });
  ctx.provide('systemPrompt', {
    section(section) {
      sections.add(section.name);
      return () => sections.delete(section.name);
    },
    getSectionOrder() {
      return 1;
    },
  });
  const codec = createValueCodec(mirror.endpoint);
  const toolResult = handlers.get('dsh.tools.register')({
    args: [{ name: 'read' }],
  }, { version: '1', sync: true });
  assert.equal(toolResult.$aiosRef.sync, true);
  const toolDisposer = codec.decode(toolResult);
  assert.equal(typeof toolDisposer, 'function');
  assert.equal(toolDisposer().then, undefined);
  assert.equal(tools.size, 0);

  const sectionResult = handlers.get('dsh.systemPrompt.section')({
    args: [{ name: 'deployment:test', text: 'test', order: 1 }],
  }, { version: '1', sync: true });
  assert.equal(sectionResult.$aiosRef.sync, true);
  const sectionDisposer = codec.decode(sectionResult);
  assert.equal(sectionDisposer().then, undefined);
  assert.equal(sections.size, 0);
});

test('close retains failed registrations for a real retry', TEST_OPTIONS, async t => {
  let failures = 1;
  const tools = new Set();
  const { ctx, handlers, mirror } = await fixture(t);
  ctx.provide('tools', {
    register(tool) {
      tools.add(tool.name);
      return () => {
        if (failures > 0) {
          failures -= 1;
          throw new Error('injected close failure');
        }
        return tools.delete(tool.name);
      };
    },
  });
  handlers.get('dsh.tools.register')({
    args: [{ name: 'read' }],
  }, { version: '1', sync: true });
  await assert.rejects(() => mirror.close(), /injected close failure/);
  assert.equal(mirror.describe().nativeRegistrations, 1);
  assert.equal(tools.size, 1);
  await mirror.close();
  assert.equal(mirror.describe().nativeRegistrations, 0);
  assert.equal(tools.size, 0);
});

test('sync registration disposers release returned tags and preserve caller-fiber ownership', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [TOOLS_DESCRIPTOR, SYSTEM_PROMPT_DESCRIPTOR] });
  const baselineA = endpointReferenceStats(mirror.endpoint);
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;

  // Two independent caller fibers keep their own registration ownership.
  let fiberOne;
  let fiberTwo;
  await ctx.plugin(pluginCtx => {
    fiberOne = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({ name: 'one' });
    pluginCtx.reflect.get('systemPrompt').section({ name: 'sec-one', text: 'one', order: 1 });
  });
  await ctx.plugin(pluginCtx => {
    fiberTwo = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({ name: 'two' });
  });
  assert.equal(mirror.describe().callerRegistrations, 3);
  assert.equal(mirror.describe().callerRegistrationOwners, 2);
  assert.equal(endpointReferenceStats(mirror.endpoint).remoteReferences, baselineA.remoteReferences + 3);
  const midPeer = await peerRpc('peer:stats');
  assert.equal(midPeer.references.localReferences, baselinePeer.references.localReferences + 3);
  assert.equal(midPeer.nativeRegistrations, 3);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants + 3);

  // Disposing fiberOne only touches fiberOne's native bindings and tags.
  await mirror.disposeCaller(fiberOne);
  assert.equal(mirror.describe().callerRegistrations, 1);
  assert.equal(mirror.describe().callerRegistrationOwners, 1);
  let peerStats = await peerRpc('peer:stats');
  assert.equal(peerStats.nativeTools, 1);
  assert.equal(peerStats.nativeSections, 0);
  assert.equal(peerStats.references.localReferences, baselinePeer.references.localReferences + 1);
  assert.equal(endpointReferenceStats(mirror.endpoint).remoteReferences, baselineA.remoteReferences + 1);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants + 1);

  await mirror.disposeCaller(fiberTwo);
  await mirror.drainReleases();
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  peerStats = await peerRpc('peer:stats');
  assert.deepEqual(peerStats.references, baselinePeer.references);
  assert.equal(peerStats.nativeRegistrations, 0);
  assert.equal(peerStats.nativeTools, 0);
  assert.equal(peerStats.nativeSections, 0);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);

  // Repeated register/dispose cycles on fresh fibers restore exact baselines.
  for (let round = 0; round < 5; round += 1) {
    let ownerFiber;
    await ctx.plugin(pluginCtx => {
      ownerFiber = pluginCtx.fiber;
      pluginCtx.reflect.get('tools').register({ name: `round-${round}-a` });
      pluginCtx.reflect.get('tools').register({ name: `round-${round}-b` });
      pluginCtx.reflect.get('systemPrompt').section({ name: `sec-${round}`, text: 'body', order: 2 });
    });
    assert.equal(mirror.describe().callerRegistrations, 3);
    await mirror.disposeCaller(ownerFiber);
    assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
    const roundPeer = await peerRpc('peer:stats');
    assert.deepEqual(roundPeer.references, baselinePeer.references);
    assert.equal(roundPeer.nativeRegistrations, 0);
    assert.equal(roundPeer.nativeTools, 0);
    assert.equal(roundPeer.nativeSections, 0);
    assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
  }
});

test('disposer release failure after native disposal retries release without double-dispose', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [TOOLS_DESCRIPTOR] });
  const baselineA = endpointReferenceStats(mirror.endpoint);
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;

  let ownerFiber;
  await ctx.plugin(pluginCtx => {
    ownerFiber = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({ name: 'release-retry' });
  });
  const callsBefore = (await peerRpc('peer:stats')).nativeDisposerCalls;

  // Native disposal succeeds; only interop.reference.release fails once.
  await hostRpc('failNextReleases', { count: 1, code: 'dependency_unavailable' });
  await assert.rejects(
    () => mirror.disposeCaller(ownerFiber),
    /failed to release remote disposer reference/,
  );
  let peerStats = await peerRpc('peer:stats');
  assert.equal(peerStats.nativeDisposerCalls, callsBefore + 1, 'native disposer ran once');
  assert.equal(peerStats.nativeTools, 0, 'native tool was already removed');
  assert.equal(peerStats.nativeRegistrations, 0, 'provider native disposer tracking completed');
  assert.equal(mirror.describe().callerRegistrations, 1, 'retryable caller record retained');
  assert.equal(endpointReferenceStats(mirror.endpoint).remoteReferences, baselineA.remoteReferences + 1);
  assert.equal(peerStats.references.localReferences, baselinePeer.references.localReferences + 1);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants + 1);
  assert.equal(endpointReferenceStats(mirror.endpoint).failedReleases, 1);

  // A drain may finish the release before the caller retries disposal.
  await mirror.drainReleases();
  assert.equal(endpointReferenceStats(mirror.endpoint).failedReleases, 0);
  await mirror.disposeCaller(ownerFiber);
  await mirror.drainReleases();
  assert.equal(mirror.describe().callerRegistrations, 0);
  peerStats = await peerRpc('peer:stats');
  assert.equal(peerStats.nativeDisposerCalls, callsBefore + 1, 'retry did not double-dispose natively');
  assert.deepEqual(peerStats.references, baselinePeer.references);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);

  // close() also retries a failed disposer reference release cleanly.
  let closeFiber;
  await ctx.plugin(pluginCtx => {
    closeFiber = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({ name: 'close-release-retry' });
  });
  void closeFiber;
  await hostRpc('failNextReleases', { count: 1, code: 'dependency_unavailable' });
  await assert.rejects(() => mirror.close(), /failed to release remote disposer reference/);
  assert.equal(mirror.describe().callerRegistrations, 1);
  await mirror.close();
  assert.equal(mirror.describe().callerRegistrations, 0);
  assert.equal((await peerRpc('peer:stats')).nativeDisposerCalls, callsBefore + 2);
  assert.equal((await peerRpc('peer:stats')).nativeTools, 0);
});

test('native disposer failure retries native disposal and binding_retired releases cleanly', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [TOOLS_DESCRIPTOR] });
  const baselineA = endpointReferenceStats(mirror.endpoint);
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;

  let failFiber;
  await ctx.plugin(pluginCtx => {
    failFiber = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({ name: 'native-fail' });
  });
  const callsBefore = (await peerRpc('peer:stats')).nativeDisposerCalls;
  await peerRpc('peer:failNativeDispose', { count: 1 });
  await assert.rejects(() => mirror.disposeCaller(failFiber), /injected native disposer failure/);
  let peerStats = await peerRpc('peer:stats');
  assert.equal(peerStats.nativeTools, 1, 'failed native disposer left native tool live');
  assert.equal(peerStats.nativeRegistrations, 1);
  assert.equal(endpointReferenceStats(mirror.endpoint).remoteReferences, baselineA.remoteReferences + 1);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants + 1);

  await mirror.disposeCaller(failFiber);
  peerStats = await peerRpc('peer:stats');
  assert.equal(peerStats.nativeDisposerCalls, callsBefore + 2, 'native disposal retried after native failure');
  assert.equal(peerStats.nativeTools, 0);
  assert.deepEqual(peerStats.references, baselinePeer.references);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);

  // binding_retired on native disposal means already withdrawn, not a stuck record.
  let retiredFiber;
  await ctx.plugin(pluginCtx => {
    retiredFiber = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({ name: 'native-retired' });
  });
  await peerRpc('peer:retireNativeDispose', { count: 1 });
  await mirror.disposeCaller(retiredFiber);
  peerStats = await peerRpc('peer:stats');
  assert.equal(mirror.describe().callerRegistrations, 0);
  assert.equal(peerStats.nativeTools, 0);
  assert.equal(peerStats.nativeRegistrations, 0);
  assert.deepEqual(peerStats.references, baselinePeer.references);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
});

test('startSend handles stay strongly tracked until done settles and restore exact baselines', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [TERMINALS_DESCRIPTOR] });
  const terminals = ctx.reflect.get('terminals');
  const baselineA = endpointReferenceStats(mirror.endpoint);
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;
  for (let round = 0; round < 5; round += 1) {
    const id = `op-${round}`;
    const operation = terminals.startSend('owner', id, { text: 'hello' });
    assert.equal(mirror.describe().trackedOperations, 1, 'operation handle strongly tracked');
    assert.equal(typeof operation.done.then, 'function');

    // Before done settles, the handle is neither released nor dropped.
    await delay(15);
    assert.equal(mirror.describe().trackedOperations, 1);
    const output = operation.readOutput();
    assert.equal(typeof output.then, 'undefined', 'readOutput stays synchronous');
    assert.deepEqual(output, { delta: `chunk:${id}`, truncated: false });
    assert.equal(endpointReferenceStats(mirror.endpoint).remoteReferences, baselineA.remoteReferences + 1);
    const pendingPeer = await peerRpc('peer:stats');
    assert.equal(pendingPeer.references.localReferences, baselinePeer.references.localReferences + 1);
    assert.ok((await hostRpc('grantTotal')).value > baselineGrants);
    if (round % 2 === 1) {
      await peerRpc('peer:finishSend', { id, reject: true, reason: `send-failed-${round}` });
      const rejected = await operation.done.then(
        value => ({ value }),
        reason => ({ reason }),
      );
      assert.equal(rejected.reason, `send-failed-${round}`);
    } else {
      await peerRpc('peer:finishSend', { id });
      const done = await operation.done;
      assert.deepEqual(done, { viewport: `done:${id}`, sessionStatus: 'ok' });
      // Callers resuming from await done can still synchronously readOutput.
      assert.deepEqual(operation.readOutput(), { delta: `chunk:${id}`, truncated: false });
    }
    await waitFor(() => mirror.describe().trackedOperations === 0);
    await mirror.drainReleases();
    assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA, `round ${round} A baseline`);
    const settledPeer = await peerRpc('peer:stats');
    assert.deepEqual(settledPeer.references, baselinePeer.references, `round ${round} B baseline`);
    assert.equal(settledPeer.nativeRegistrations, 0);
    assert.equal(settledPeer.liveSends, 0);
    assert.equal((await hostRpc('grantTotal')).value, baselineGrants, `round ${round} grants baseline`);
  }
  // A transient release failure after done settles also drains back to baseline.
  const operation = terminals.startSend('owner', 'op-flaky-release', { text: 'x' });
  await hostRpc('failNextReleases', { count: 2, code: 'dependency_unavailable' });
  await peerRpc('peer:finishSend', { id: 'op-flaky-release' });
  await operation.done;
  await waitFor(() => endpointReferenceStats(mirror.endpoint).failedReleases > 0);
  await mirror.drainReleases();
  assert.equal(mirror.describe().trackedOperations, 0);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.deepEqual((await peerRpc('peer:stats')).references, baselinePeer.references);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
  const releaseFramesAfterOneDrain = (await hostRpc('releaseFrameCount')).value;
  await mirror.drainReleases();
  assert.equal((await hostRpc('releaseFrameCount')).value, releaseFramesAfterOneDrain,
    'a second drain sends no redundant release frame');
});

test('replace removal failure keeps failed property tracked without blocking other removals', TEST_OPTIONS, async t => {
  const { ctx, mirror } = await fixture(t);
  const originalProvide = ctx.reflect.provide;
  const failures = new Map();
  const disposerCalls = new Map();
  ctx.reflect.provide = function (name, value, check) {
    const dispose = originalProvide.call(this, name, value, check);
    return async () => {
      disposerCalls.set(name, (disposerCalls.get(name) ?? 0) + 1);
      if (failures.get(name) > 0) {
        failures.set(name, failures.get(name) - 1);
        throw new Error(`injected removal failure for ${name}`);
      }
      return dispose();
    };
  };

  await mirror.replace({ services: [FS_DESCRIPTOR, TOOLS_DESCRIPTOR] });
  assert.deepEqual(mirror.describe().mirroredServices.map(s => s.service).sort(), ['dsh.fs', 'dsh.tools']);
  failures.set('fs', 1);

  await assert.rejects(
    () => mirror.replace({ services: [] }),
    /injected removal failure for fs/,
  );
  assert.deepEqual(mirror.describe().mirroredServices.map(s => s.service), ['dsh.fs']);
  assert.ok(ctx.reflect._getImpl('fs', false)?.value, 'failed fs proxy is still provided');
  assert.equal(ctx.reflect._getImpl('tools', false), undefined, 'tools removal still succeeded');

  await mirror.replace({ services: [] });
  assert.deepEqual(mirror.describe().mirroredServices, []);
  assert.equal(ctx.reflect._getImpl('fs', false), undefined);
  assert.equal(disposerCalls.get('tools'), 1, 'successful removal not repeated on retry');
});

test('replace confirms withdrawal and replacement-of-existing failure stays retryable', TEST_OPTIONS, async t => {
  const { ctx, mirror } = await fixture(t);
  const originalProvide = ctx.reflect.provide;
  let skipDisposeTimes = 0;
  let failDisposeTimes = 0;
  const provideCounts = new Map();
  ctx.reflect.provide = function (name, value, check) {
    provideCounts.set(name, (provideCounts.get(name) ?? 0) + 1);
    const dispose = originalProvide.call(this, name, value, check);
    return async () => {
      if (skipDisposeTimes > 0) {
        skipDisposeTimes -= 1;
        return; // resolves without actually withdrawing the service
      }
      if (failDisposeTimes > 0) {
        failDisposeTimes -= 1;
        throw new Error('injected replacement-of-existing disposer failure');
      }
      return dispose();
    };
  };

  await mirror.replace({ services: [TOOLS_DESCRIPTOR] });
  const firstImpl = ctx.reflect._getImpl('tools', false);
  assert.equal(provideCounts.get('tools'), 1);

  // Disposer success alone is not enough: service must actually be withdrawn.
  skipDisposeTimes = 1;
  await assert.rejects(() => mirror.replace({ services: [] }), /still provided after disposal/);
  assert.equal(ctx.reflect._getImpl('tools', false)?.value, firstImpl.value);
  assert.deepEqual(mirror.describe().mirroredServices.map(s => s.service), ['dsh.tools']);

  await mirror.replace({ services: [] });
  assert.equal(ctx.reflect._getImpl('tools', false), undefined);
  assert.deepEqual(mirror.describe().mirroredServices, []);

  // Replacement of an existing property failing withdrawal stays retryable and
  // still rolls back other properties added in the failed pass.
  await mirror.replace({ services: [TOOLS_DESCRIPTOR] });
  const oldToolsProxy = ctx.reflect._getImpl('tools', false)?.value;
  failDisposeTimes = 1;
  await assert.rejects(
    () => mirror.replace({ services: [TOOLS_ROOT_DESCRIPTOR, FS_DESCRIPTOR] }),
    /injected replacement-of-existing disposer failure/,
  );
  assert.equal(ctx.reflect._getImpl('tools', false)?.value, oldToolsProxy);
  assert.deepEqual(mirror.describe().mirroredServices.map(s => s.service), ['dsh.tools']);
  assert.equal(ctx.reflect._getImpl('fs', false), undefined, 'newly added fs rolled back');

  await mirror.replace({ services: [TOOLS_ROOT_DESCRIPTOR] });
  assert.deepEqual(mirror.describe().mirroredServices.map(s => s.service), ['dsh.tools.root']);
  assert.equal(typeof ctx.reflect.get('tools').setRoot, 'function');
  assert.equal(ctx.reflect.get('tools').register, undefined);
});

test('rollback failure keeps survivor tracked, avoids double-provide, and close retries', TEST_OPTIONS, async t => {
  const { ctx, mirror } = await fixture(t);
  const originalProvide = ctx.reflect.provide;
  let failFsDisposeTimes = 0;
  const fsProvideCalls = { count: 0 };
  ctx.reflect.provide = function (name, value, check) {
    if (name === 'fs') fsProvideCalls.count += 1;
    const dispose = originalProvide.call(this, name, value, check);
    if (name !== 'fs') return dispose;
    return async () => {
      if (failFsDisposeTimes > 0) {
        failFsDisposeTimes -= 1;
        throw new Error('injected rollback failure for fs');
      }
      return dispose();
    };
  };

  // Native Cordis conflict on tools forces replace into rollback after fs was added.
  const nativeToolsDisposer = ctx.provide('tools', { register() {} });
  failFsDisposeTimes = 1;
  let caught;
  await assert.rejects(
    () => mirror.replace({ services: [FS_DESCRIPTOR, TOOLS_DESCRIPTOR] }),
    error => {
      caught = error;
      return true;
    },
  );
  assert.ok(caught instanceof AggregateError);
  assert.ok(caught.errors.length >= 2, 'native conflict and rollback failure both reported');
  assert.ok(caught.errors.some(error => /existing native service/.test(error.message)));
  assert.ok(caught.errors.some(error => /injected rollback failure for fs/.test(error.message)));
  assert.deepEqual(mirror.describe().mirroredServices.map(s => s.service), ['dsh.fs']);
  const survivorProxy = ctx.reflect._getImpl('fs', false)?.value;
  assert.ok(survivorProxy, 'rollback survivor still provided');

  // Clear native conflict; retry desired still includes fs and must not double-provide it.
  await nativeToolsDisposer();
  await mirror.replace({ services: [FS_DESCRIPTOR] });
  assert.equal(fsProvideCalls.count, 1, 'survivor was not provided a second time');
  assert.equal(ctx.reflect._getImpl('fs', false)?.value, survivorProxy);
  assert.deepEqual(mirror.describe().mirroredServices.map(s => s.service), ['dsh.fs']);

  // close() withdrawal failure also keeps the record and retries for real.
  failFsDisposeTimes = 1;
  await assert.rejects(() => mirror.close(), /injected rollback failure for fs/);
  assert.equal(ctx.reflect._getImpl('fs', false)?.value, survivorProxy);
  assert.deepEqual(mirror.describe().mirroredServices.map(s => s.service), ['dsh.fs']);
  await mirror.close();
  assert.equal(ctx.reflect._getImpl('fs', false), undefined);
  assert.deepEqual(mirror.describe().mirroredServices, []);
});

test('binding_retired on disposer release after native disposal completes without retry loop', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [TOOLS_DESCRIPTOR] });
  const baselineA = endpointReferenceStats(mirror.endpoint);

  let ownerFiber;
  await ctx.plugin(pluginCtx => {
    ownerFiber = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({ name: 'release-binding-retired' });
  });
  const nativeCallsBefore = (await peerRpc('peer:stats')).nativeDisposerCalls;
  await hostRpc('failNextReleases', { count: 1, code: 'binding_retired' });
  await mirror.disposeCaller(ownerFiber);

  assert.equal(mirror.describe().callerRegistrations, 0);
  assert.equal(mirror.describe().callerRegistrationOwners, 0);
  const statsA = endpointReferenceStats(mirror.endpoint);
  assert.equal(statsA.localReferences, baselineA.localReferences);
  assert.equal(statsA.remoteReferences, baselineA.remoteReferences);
  assert.equal(statsA.pendingReleases, 0);
  assert.equal(statsA.failedReleases, 0);
  assert.equal((await peerRpc('peer:stats')).nativeDisposerCalls, nativeCallsBefore + 1);
  const releaseFrames = (await hostRpc('releaseFrameCount')).value;
  await delay(40);
  await mirror.drainReleases();
  assert.equal((await hostRpc('releaseFrameCount')).value, releaseFrames, 'withdrawn release is not retried');
  assert.equal(endpointReferenceStats(mirror.endpoint).failedReleases, 0);
  await mirror.close();
});

test('binding_retired on startSend handle release after done drops tracking without retry loop', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [TERMINALS_DESCRIPTOR] });
  const terminals = ctx.reflect.get('terminals');
  const baselineA = endpointReferenceStats(mirror.endpoint);

  const operation = terminals.startSend('owner', 'retired-release-op', { text: 'x' });
  assert.equal(mirror.describe().trackedOperations, 1);
  // Two release batches follow done: the done.then callback batch and the
  // operation handle release. Both observe binding_retired from the host.
  await hostRpc('failNextReleases', { count: 2, code: 'binding_retired' });
  await peerRpc('peer:finishSend', { id: 'retired-release-op' });
  await operation.done;

  await waitFor(() => mirror.describe().trackedOperations === 0);
  await mirror.drainReleases();
  assert.equal(mirror.describe().trackedOperations, 0);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  const releaseFrames = (await hostRpc('releaseFrameCount')).value;
  await delay(40);
  await mirror.drainReleases();
  assert.equal((await hostRpc('releaseFrameCount')).value, releaseFrames, 'handle release was not retried');
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  await mirror.close();
});

test('done.then bridge failure rejects done and releases handle in one drain with host alive', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [TERMINALS_DESCRIPTOR] });
  const terminals = ctx.reflect.get('terminals');
  const baselineA = endpointReferenceStats(mirror.endpoint);
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;

  await hostRpc('failNextInvokes', { count: 1, code: 'dependency_unavailable', method: 'done.then' });
  const operation = terminals.startSend('owner', 'bridge-fail-op', { text: 'x' });
  assert.equal(mirror.describe().trackedOperations, 1);
  await assert.rejects(
    operation.done,
    error => error?.code === 'dependency_unavailable'
      && /Injected test invoke failure/.test(error.message),
  );

  // ONE drain settles pending release work and restores exact baselines.
  await mirror.drainReleases();
  assert.equal(mirror.describe().trackedOperations, 0);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.deepEqual((await peerRpc('peer:stats')).references, baselinePeer.references);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
  const releaseFramesAfterOneDrain = (await hostRpc('releaseFrameCount')).value;
  await mirror.drainReleases();
  assert.equal((await hostRpc('releaseFrameCount')).value, releaseFramesAfterOneDrain);

  // Host transport survived the injected fault: subsequent operation succeeds.
  const healthy = terminals.startSend('owner', 'after-bridge-fail', { text: 'y' });
  await peerRpc('peer:finishSend', { id: 'after-bridge-fail' });
  await healthy.done;
  await mirror.drainReleases();
  assert.equal(mirror.describe().trackedOperations, 0);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.deepEqual((await peerRpc('peer:stats')).references, baselinePeer.references);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
});

test('close reports persistent operation release failure and second close retries for real', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [TERMINALS_DESCRIPTOR] });
  const terminals = ctx.reflect.get('terminals');
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;

  const operation = terminals.startSend('owner', 'close-release-op', { text: 'x' });
  await hostRpc('failNextReleases', { count: 50, code: 'dependency_unavailable' });
  await peerRpc('peer:finishSend', { id: 'close-release-op' });
  await operation.done;

  await assert.rejects(
    () => mirror.close(),
    error => error instanceof AggregateError
      && error.errors.some(item => /failed to release operation handles during mirror close/.test(item.message)),
  );
  assert.equal(mirror.describe().trackedOperations, 1, 'failed handle record retained across failed close');
  assert.ok((await hostRpc('grantTotal')).value > baselineGrants, 'handle grant still held while release fails');

  await hostRpc('clearReleaseFailures');
  await mirror.close();
  assert.equal(mirror.describe().trackedOperations, 0);
  assert.deepEqual((await peerRpc('peer:stats')).references, baselinePeer.references);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
});

test('projection ready and dispose preserve thenable lifecycle and real retries', TEST_OPTIONS, async t => {
  const { ctx, handlers, mirror } = await fixture(t);
  let manualFailures = 1;
  let closeFailures = 1;
  const disposers = [];
  ctx.provide('sessionProjections', {
    register(definition) {
      const kind = definition.key;
      const dispose = () => {
        disposers.push(kind);
        if (kind === 'manual' && manualFailures-- > 0) {
          throw new Error('injected projection disposer failure');
        }
        if (kind === 'close' && closeFailures-- > 0) {
          throw new Error('injected projection close failure');
        }
        return Promise.resolve();
      };
      dispose.then = onFulfilled => Promise.resolve(onFulfilled({
        kind,
        stateOf: () => [`projection:${kind}`],
      }));
      dispose.catch = onRejected => Promise.resolve().catch(onRejected);
      dispose.finally = onFinally => Promise.resolve().finally(onFinally);
      return dispose;
    },
  });
  const codec = createValueCodec(mirror.endpoint);
  const register = handlers.get('dsh.sessionProjections.register');
  const ready = handlers.get('dsh.sessionProjections.ready');
  const dispose = handlers.get('dsh.sessionProjections.dispose');

  const manualToken = register({ args: [{ key: 'manual' }] }, { version: '1', sync: true });
  const manualHandle = codec.decode(await ready({ args: [manualToken] }, { version: '1', sync: false }));
  assert.deepEqual(manualHandle.stateOf(), ['projection:manual']);
  assert.deepEqual(await manualHandle.stateOf(), ['projection:manual']);
  let firstDisposeError;
  try {
    await dispose({ args: [manualToken] }, { version: '1', sync: false });
  } catch (error) {
    firstDisposeError = error;
  }
  assert.match(String(firstDisposeError), /injected projection disposer failure/);
  assert.equal(mirror.describe().nativeRegistrations, 1);
  await dispose({ args: [manualToken] }, { version: '1', sync: false });
  assert.equal(mirror.describe().nativeRegistrations, 0);
  const releasedHandle = codec.decode(await ready({ args: [manualToken] }, { version: '1', sync: false }));
  assert.deepEqual(await releasedHandle.stateOf(), ['projection:manual']);

  register({ args: [{ key: 'close' }] }, { version: '1', sync: true });
  await assert.rejects(() => mirror.close(), /injected projection close failure/);
  assert.equal(mirror.describe().nativeRegistrations, 1);
  await mirror.close();
  assert.equal(mirror.describe().nativeRegistrations, 0);
  assert.deepEqual(disposers, ['manual', 'manual', 'close', 'close']);
});

test('PR03 registration callbacks and projection handles release to exact baselines', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({
    services: [
      TOOLS_DESCRIPTOR,
      TOOLS_ROOT_DESCRIPTOR,
      SYSTEM_PROMPT_DESCRIPTOR,
      WEB_DESCRIPTOR,
      AGENT_PRE_STEP_DESCRIPTOR,
      SESSION_PROJECTIONS_DESCRIPTOR,
    ],
  });
  const baselineA = endpointReferenceStats(mirror.endpoint);
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;

  let ownerFiber;
  let registration;
  await ctx.plugin(pluginCtx => {
    ownerFiber = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({
      name: 'fixture-tool',
      description: 'Fixture Tool',
      parameters: {},
      output: { schema: {}, render: () => [{ type: 'text', text: 'ok' }] },
      execute: async () => ({ ok: true }),
      presentCall: () => ({ card: 'generic', title: 'Fixture', kind: 'other' }),
    });
    pluginCtx.reflect.get('tools').setRoot({
      register() {},
      include() {},
      get() { return undefined; },
      getAll() { return []; },
    });
    pluginCtx.reflect.get('systemPrompt').section({
      name: 'fixture:section',
      text: () => 'fixture section text',
      order: 1,
    });
    pluginCtx.reflect.get('web').registerFetchProvider({
      id: 'fixture-fetch',
      title: 'Fixture Fetch',
      available: () => true,
      ready: () => true,
      fetch: async () => ({ url: 'https://example.invalid', status: 200, contentType: 'text/plain', body: 'ok' }),
    });
    pluginCtx.on('agent/pre-step', async (_payload, next) => next(), { prepend: true });
    registration = pluginCtx.reflect.get('sessionProjections').register({
      key: 'fixture-projection',
      stateVersion: 1,
      stateSchema: { parse: value => value },
      init: () => ({ value: 0 }),
      apply: (state, event) => event.type === 'change'
        ? { value: state.value + 1 }
        : state,
    });
  });
  const handle = await registration;
  assert.deepEqual(await handle.stateOf(), ['fixture-projection']);
  let midPeer = await peerRpc('peer:stats');
  assert.equal(midPeer.nativeTools, 1);
  assert.equal(midPeer.rootSet, 1);
  assert.equal(midPeer.nativeSections, 1);
  assert.equal(midPeer.webProviders, 1);
  assert.equal(midPeer.preStepListeners, 1);
  assert.equal(midPeer.projections, 1);

  // Manual callable-thenable disposer takes the same caller-record cleanup
  // path as fiber teardown: projection callbacks and ready-handle refs drop now.
  const registrationsBeforeManualDispose = mirror.describe().callerRegistrations;
  await registration();
  assert.equal(
    mirror.describe().callerRegistrations,
    registrationsBeforeManualDispose - 1,
    'manual projection disposer must release its caller registration record',
  );
  assert.equal((await peerRpc('peer:stats')).projections, 0);
  await peerRpc('peer:drainReleases');
  await mirror.drainReleases();

  await mirror.disposeCaller(ownerFiber);
  await ownerFiber.dispose();
  await peerRpc('peer:drainReleases');
  await mirror.drainReleases();
  midPeer = await peerRpc('peer:stats');
  assert.equal(midPeer.nativeTools, 0);
  assert.equal(midPeer.rootSet, 0);
  assert.equal(midPeer.nativeSections, 0);
  assert.equal(midPeer.webProviders, 0);
  assert.equal(midPeer.preStepListeners, 0);
  assert.equal(midPeer.projections, 0);
  assert.equal(midPeer.nativeRegistrations, 0);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.deepEqual(midPeer.references, baselinePeer.references);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
});

test('PR03 pre-step preserves prepend order and scoped this; projection keeps unchanged state identity', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({
    services: [AGENT_PRE_STEP_DESCRIPTOR, SESSION_PROJECTIONS_DESCRIPTOR],
  });
  const baselineA = endpointReferenceStats(mirror.endpoint);
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;

  let observedDefault;
  let observedPrependAppend;
  let registration;
  let ownerFiber;
  await ctx.plugin(pluginCtx => {
    ownerFiber = pluginCtx.fiber;
    pluginCtx.on('agent/pre-step', function defaultListener(payload, next) {
      observedDefault = {
        carrier: isScopeCarrier(this),
        sameAgent: carrierKeyOf(this) === payload.agent,
      };
      return next().then(decision => ({
        ...decision,
        messages: [...decision.messages, 'default'],
      }));
    });
    pluginCtx.on('agent/pre-step', async (payload, next) => {
      const decision = await next();
      observedPrependAppend = payload.agent.session.append('fixture', { ok: true });
      return { ...decision, messages: [...decision.messages, 'prepend'] };
    }, { prepend: true });
    registration = pluginCtx.reflect.get('sessionProjections').register({
      key: 'identity-projection',
      stateVersion: 1,
      stateSchema: { parse: value => value },
      init: () => ({ value: 0 }),
      apply: (state, event) => event.type === 'change'
        ? { value: state.value + 1 }
        : state,
      wire: {
        summary: false,
        viewSchema: { parse: value => value },
        view: state => state,
      },
    });
  });
  await registration;
  assert.equal((await peerRpc('peer:stats')).preStepListeners, 2);

  const decision = await peerRpc('peer:emitPreStep');
  assert.deepEqual(decision.messages, ['default', 'prepend']);
  assert.deepEqual(observedDefault, { carrier: true, sameAgent: true });
  assert.equal(observedPrependAppend, true,
    'outer pre-step listener must still use its Agent handle after inner listener settled');
  assert.deepEqual(decision.appended, [['fixture', { ok: true }]]);

  const folded = await peerRpc('peer:foldProjection', {
    key: 'identity-projection',
    initial: { value: 0 },
    parseState: { value: 7 },
    sameEvent: { type: 'noop' },
    changeEvent: { type: 'change' },
  });
  assert.deepEqual(folded.parsedState, { value: 7 });
  assert.deepEqual(folded.parsedView, { value: 7 });
  assert.equal(folded.sameIdentity, true, 'unchanged apply must preserve native state identity');
  assert.equal(folded.viewIdentity, true, 'unchanged view must preserve native state identity');
  assert.equal(folded.changedIdentity, false);
  assert.deepEqual(folded.changed, { value: 1 });

  await mirror.disposeCaller(ownerFiber);
  await ownerFiber.dispose();
  await peerRpc('peer:drainReleases');
  await mirror.drainReleases();
  const afterPeer = await peerRpc('peer:stats');
  assert.equal(afterPeer.preStepListeners, 0);
  assert.equal(afterPeer.projections, 0);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.deepEqual(afterPeer.references, baselinePeer.references);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
});


test('PR03 shared registration callback survives another registration disposal', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [TOOLS_DESCRIPTOR] });
  const baselineA = endpointReferenceStats(mirror.endpoint);
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;

  const sharedExecute = async () => ({ shared: true });
  let fiberOne;
  let fiberTwo;
  await ctx.plugin(pluginCtx => {
    fiberOne = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({ name: 'shared-one', execute: sharedExecute });
  });
  await ctx.plugin(pluginCtx => {
    fiberTwo = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({ name: 'shared-two', execute: sharedExecute });
  });
  assert.equal((await peerRpc('peer:stats')).nativeTools, 2);
  assert.deepEqual(await peerRpc('peer:invokeTool', { name: 'shared-one', args: {} }), { shared: true });
  assert.deepEqual(await peerRpc('peer:invokeTool', { name: 'shared-two', args: {} }), { shared: true });

  await mirror.disposeCaller(fiberOne);
  await fiberOne.dispose();
  await peerRpc('peer:drainReleases');
  await mirror.drainReleases();
  assert.equal((await peerRpc('peer:stats')).nativeTools, 1);
  assert.deepEqual(await peerRpc('peer:invokeTool', { name: 'shared-two', args: {} }), { shared: true },
    'disposing one registration must not revoke another registration sharing the callback function');

  await mirror.disposeCaller(fiberTwo);
  await fiberTwo.dispose();
  await peerRpc('peer:drainReleases');
  await mirror.drainReleases();
  const afterPeer = await peerRpc('peer:stats');
  assert.equal(afterPeer.nativeTools, 0);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.deepEqual(afterPeer.references, baselinePeer.references);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
});


test('withdrawn projection ready callbacks do not leave a caller registration', TEST_OPTIONS, async t => {
  const { hostRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [SESSION_PROJECTIONS_DESCRIPTOR] });
  const before = endpointReferenceStats(mirror.endpoint);
  let registration;
  await ctx.plugin(pluginCtx => {
    registration = pluginCtx.reflect.get('sessionProjections').register({ key: 'withdrawn-ready' });
  });
  const handle = await registration;
  assert.equal(typeof handle.stateOf, 'function');
  await hostRpc('failNextReleases', { count: 1, code: 'binding_retired' });
  await registration();
  assert.equal(mirror.describe().callerRegistrations, 0);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), before);
  await mirror.close();
});

test('PR03 failed projection disposal preserves ready handle until retry', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [SESSION_PROJECTIONS_DESCRIPTOR] });
  const baselineA = endpointReferenceStats(mirror.endpoint);
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;

  let ownerFiber;
  let registration;
  await ctx.plugin(pluginCtx => {
    ownerFiber = pluginCtx.fiber;
    registration = pluginCtx.reflect.get('sessionProjections').register({
      key: 'retry-projection',
      stateVersion: 1,
      init: () => ({ value: 0 }),
      apply: (state, event) => event.type === 'change' ? { value: state.value + 1 } : state,
    });
  });
  const beforeFailure = await registration;
  assert.deepEqual(await beforeFailure.stateOf(), ['fixture-projection']);

  await peerRpc('peer:failProjectionDispose', { count: 1 });
  await assert.rejects(() => registration(), /injected projection dispose failure/);
  assert.equal((await peerRpc('peer:stats')).projections, 1);
  assert.equal(mirror.describe().callerRegistrations, 1);

  // A failed disposal keeps the record active, so a subsequent ready call must
  // return a usable handle rather than releasing its callbacks early.
  const afterFailure = await registration;
  assert.deepEqual(await afterFailure.stateOf(), ['fixture-projection']);
  assert.deepEqual(afterFailure.stateOf(), ['fixture-projection']);

  await registration();
  assert.equal((await peerRpc('peer:stats')).projections, 0);
  assert.equal(mirror.describe().callerRegistrations, 0);
  await peerRpc('peer:drainReleases');
  await mirror.drainReleases();
  await ownerFiber.dispose();
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.deepEqual((await peerRpc('peer:stats')).references, baselinePeer.references);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
});


test('PR03 tools.lookup is separate from tools.register and returns non-callable data', TEST_OPTIONS, async t => {
  const { hostRpc, peerRpc, ctx, mirror } = await syncMirrorFixture(t);
  await mirror.replace({ services: [TOOLS_DESCRIPTOR] });
  assert.equal(typeof ctx.reflect.get('tools').register, 'function');
  assert.equal(ctx.reflect.get('tools').get, undefined,
    'components with only dsh.tools must not gain tools lookup access');

  await mirror.replace({ services: [TOOLS_DESCRIPTOR, TOOLS_LOOKUP_DESCRIPTOR] });
  assert.equal(typeof ctx.reflect.get('tools').get, 'function');
  const baselineA = endpointReferenceStats(mirror.endpoint);
  const baselinePeer = await peerRpc('peer:stats');
  const baselineGrants = (await hostRpc('grantTotal')).value;

  let ownerFiber;
  await ctx.plugin(pluginCtx => {
    ownerFiber = pluginCtx.fiber;
    pluginCtx.reflect.get('tools').register({
      name: 'lookup-tool',
      description: 'Lookup Tool',
      execute: async () => ({ ok: true }),
    });
  });
  const present = ctx.reflect.get('tools').get('lookup-tool');
  assert.deepEqual(present, { name: 'lookup-tool', description: 'Lookup Tool' });
  assert.equal(Object.values(present).some(value => typeof value === 'function'), false,
    'lookup result must not expose callable tool callbacks');
  assert.equal(ctx.reflect.get('tools').get('missing-tool'), undefined);

  await mirror.disposeCaller(ownerFiber);
  await ownerFiber.dispose();
  await peerRpc('peer:drainReleases');
  await mirror.drainReleases();
  assert.equal((await peerRpc('peer:stats')).nativeTools, 0);
  assert.deepEqual(endpointReferenceStats(mirror.endpoint), baselineA);
  assert.deepEqual((await peerRpc('peer:stats')).references, baselinePeer.references);
  assert.equal((await hostRpc('grantTotal')).value, baselineGrants);
});

test('skill provider mirror preserves sync factory/disposer/invalidate and async list/get', { timeout: 20_000, concurrency: false }, async t => {
  const hostWorker = new Worker(new URL('../../../../interop/node/test/host-worker.mjs', import.meta.url));
  const hostOptions = await new Promise((resolve, reject) => {
    hostWorker.once('message', message => resolve({ a: message.optionsA, b: message.optionsB }));
    hostWorker.once('error', reject);
  });
  let nextId = 1;
  const pending = new Map();
  hostWorker.on('message', message => {
    const entry = pending.get(message?.id);
    if (entry) { pending.delete(message.id); entry(message); }
  });
  const hostRpc = (op, body = {}) => new Promise(resolve => {
    const id = nextId++;
    pending.set(id, resolve);
    hostWorker.postMessage({ id, op, ...body });
  });

  const peer = new Worker(new URL('./skill-provider-peer.mjs', import.meta.url), {
    workerData: { options: hostOptions.b, epoch: 22, dshRoot: DSH_ROOT },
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
    if (message.error) entry.reject(new Error(message.error.message));
    else entry.resolve(message.value);
  });
  const peerRpc = (op, body = {}) => new Promise((resolve, reject) => {
    const id = peerId++;
    peerPending.set(id, { resolve, reject });
    peer.postMessage({ id, op, ...body });
  });

  const ctxA = new Context();
  const handlersA = new Map([['adapter.dsh.sync.report', () => ({ accepted: true })]]);
  await hostRpc('provide', { service: 'dsh.skills.provider', worker: 'b' });
  await hostRpc('provide', { service: 'adapter.dsh.sync', worker: 'a' });
  const mirrorA = await withEpoch(11, () => createServiceMirror({
    ctx: ctxA,
    handlers: handlersA,
    connection: hostOptions.a,
    dshRoot: DSH_ROOT,
  }));
  t.after(async () => {
    await mirrorA.close().catch(() => {});
    await peerRpc('close').catch(() => {});
    peer.terminate();
    await hostRpc('close').catch(() => {});
    await hostWorker.terminate();
  });

  const bDescription = await peerRpc('describe');
  assert.deepEqual(bDescription.nativeSnapshot, [SKILLS_DESCRIPTOR, SKILLS_PROVIDER_DESCRIPTOR]);
  await mirrorA.replace({ services: [SKILLS_PROVIDER_DESCRIPTOR] });
  assert.deepEqual(mirrorA.nativeSnapshot(), []);

  let factoryControl;
  let providerDisposed = false;
  let getReturnsUndefined = false;
  const providerSignals = [];
  class OriginalProvider {
    name = 'filesystem-test';
    async list(options) {
      options?.signal?.throwIfAborted();
      if (options?.signal) providerSignals.push(options.signal);
      return [{
        name: 'alpha-skill',
        description: 'from A description',
        invocation: { modelInvocable: true, userInvocable: true },
        source: 'project-dsh',
        provider: 'filesystem-test',
        rank: 100,
        locator: { path: '/tmp/SKILL.md', directory: '/tmp' },
        path: '/tmp/SKILL.md',
      }];
    }
    async get(candidate, options) {
      if (options?.signal) providerSignals.push(options.signal);
      if (getReturnsUndefined) return undefined;
      return {
        name: candidate.name,
        description: candidate.description,
        invocation: { modelInvocable: true, userInvocable: true },
        source: candidate.source,
        provider: candidate.provider,
        content: 'body-from-A',
        path: '/tmp/SKILL.md',
      };
    }
  }
  const remoteSkills = ctxA.reflect.get('skills');
  assert.equal(typeof remoteSkills.registerProvider, 'function');
  assert.equal(remoteSkills.list, undefined, 'provider list must not be exposed on A proxy');
  assert.equal(remoteSkills.get, undefined, 'provider get must not be exposed on A proxy');
  assert.equal(remoteSkills.snapshot, undefined, 'snapshot must not be exposed on A proxy');

  const disposeRegistration = remoteSkills.registerProvider(control => {
    factoryControl = control;
    control.signal.addEventListener('abort', () => { providerDisposed = true; }, { once: true });
    return new OriginalProvider();
  });
  assert.equal(typeof disposeRegistration, 'function');
  assert.equal(factoryControl.signal.aborted, false);
  assert.equal(mirrorA.describe().callerRegistrations, 1);

  // Real B SkillRegistry collects through remote provider.list and loads via get.
  const snapshot = await peerRpc('snapshot', { cwd: '/tmp' });
  assert.equal(snapshot.complete, true);
  assert.equal(snapshot.skills.length, 1);
  assert.equal(snapshot.skills[0].name, 'alpha-skill');
  assert.equal(snapshot.skills[0].provider, 'filesystem-test');
  const loaded = await peerRpc('get', { name: 'alpha-skill', cwd: '/tmp' });
  assert.equal(loaded.content, 'body-from-A');
  assert.equal(loaded.provider, 'filesystem-test');

  // Top-level undefined from provider.get must reach native SkillRegistry.get
  // as undefined (not null -> validateDefinition TypeError).
  getReturnsUndefined = true;
  const missingDefinition = await peerRpc('get', { name: 'alpha-skill', cwd: '/tmp' });
  assert.equal(missingDefinition, undefined);
  getReturnsUndefined = false;

  // Repeated list/get handle calls with fresh signals and opaque scope handles
  // release per-call signals, controllers and Agent-like handles on both sides.
  const warmA = mirrorA.describe().references;
  const warmPeer = await peerRpc('describe');
  const warmB = warmPeer.mirror.references;
  for (let index = 0; index < 6; index += 1) {
    const scopedSnapshot = await peerRpc('snapshot', { cwd: '/tmp', withRefs: true });
    assert.equal(scopedSnapshot.complete, true);
    assert.equal(scopedSnapshot.skills.length, 1);
    const scopedGet = await peerRpc('get', { name: 'alpha-skill', cwd: '/tmp', withRefs: true });
    assert.equal(scopedGet.content, 'body-from-A');
    getReturnsUndefined = true;
    assert.equal(await peerRpc('get', { name: 'alpha-skill', cwd: '/tmp', withRefs: true }), undefined);
    getReturnsUndefined = false;
  }
  await delay(100);
  assert.equal(factoryControl.signal.aborted, false, 'long-lived control.signal must survive list/get cleanup');
  const afterA = mirrorA.describe().references;
  const afterPeer = await peerRpc('describe');
  const afterB = afterPeer.mirror.references;
  assert.deepEqual(afterA, warmA, `A handle method references must return to baseline: ${JSON.stringify(afterA)} vs ${JSON.stringify(warmA)}`);
  assert.deepEqual(afterB, warmB, `B handle method references must return to baseline: ${JSON.stringify(afterB)} vs ${JSON.stringify(warmB)}`);
  assert.ok(providerSignals.length >= 18);
  assert.ok(providerSignals.every(signal => signal.aborted), 'per-call derived provider signals must be cleaned up');

  const invalidated = factoryControl.invalidate();
  assert.equal(invalidated?.then, undefined, 'control.invalidate must stay synchronous');

  // A caller-fiber registration disposer releases B's native effect and aborts lifecycle.
  disposeRegistration();
  await delay(50);
  const afterDispose = await peerRpc('describe');
  assert.equal(afterDispose.mirror.nativeRegistrations, 0);
  assert.equal(mirrorA.describe().callerRegistrations, 0);
  await delay(50);
  assert.equal(factoryControl.signal.aborted, true, 'native control.signal must abort across references');
  assert.equal(providerDisposed, true);
  const empty = await peerRpc('snapshot', { cwd: '/tmp' });
  assert.deepEqual(empty, { skills: [], complete: true });
});

test('dsh.fs.events.subscribeObserved uses native sync subscription, sync disposer and exact descriptor', TEST_OPTIONS, async t => {
  const { ctx, handlers, mirror, controller } = await fixture(t);
  await controller('mount')({ cwd: process.cwd() });
  await assert.rejects(
    () => mirror.replace({ services: [{ ...FS_EVENTS_DESCRIPTOR, methods: FS_EVENTS_DESCRIPTOR.methods.filter(method => method.name !== 'subscribeObserved') }] }),
    /unsupported service descriptor/,
  );

  let observed = 0;
  const listener = () => { observed += 1; };
  assert.throws(
    () => handlers.get('dsh.fs.events.subscribeObserved')({ args: [null] }, { version: '1', sync: true }),
    error => error?.code === 'invalid_request',
  );
  assert.throws(
    () => handlers.get('dsh.fs.events.subscribeObserved')({ args: [listener] }, { version: '1', sync: false }),
    error => error?.code === 'invalid_request',
  );

  const wire = handlers.get('dsh.fs.events.subscribeObserved')(
    { args: [listener] },
    { version: '1', sync: true },
  );
  assert.equal(wire.$aiosRef.kind, 'callback');
  assert.equal(wire.$aiosRef.sync, true);
  const codec = createValueCodec(mirror.endpoint);
  const dispose = codec.decode(wire);
  assert.equal(typeof dispose, 'function');
  ctx.emit('fs/observed', { displayPath: '/tmp/skill.md' }, { kind: 'present' }, { name: 'edit' });
  assert.equal(observed, 1);
  assert.equal(mirror.describe().nativeRegistrations, 1);
  const disposed = dispose();
  assert.equal(disposed?.then, undefined, 'native observed disposer must be synchronous');
  await disposed;
  assert.equal(mirror.describe().nativeRegistrations, 0);
  ctx.emit('fs/observed', { displayPath: '/tmp/skill.md' }, { kind: 'present' }, { name: 'edit' });
  assert.equal(observed, 1);
});
