import assert from 'node:assert/strict';
import test from 'node:test';
import { createSyncProviderPair } from '../../../../interop/node/test/host.mjs';
import { createScheduleTestCodec } from './schedule-reference-codec-options.mjs';

const TEST_OPTIONS = { timeout: 15_000, concurrency: false };
const REFERENCE_VERSION = '1.0';

async function fixture(t) {
  const handlersA = new Map();
  const { host, a } = await createSyncProviderPair(t, {
    handlersA,
    providerUrl: new URL('./schedule-reference-provider.mjs', import.meta.url),
  });
  await host.provide('refs', 'b');
  await host.provide('aOuter', 'a');
  const { codec: aCodec } = createScheduleTestCodec(a, {
    getNativeAgentPresets: () => undefined,
    getLiveAgent: () => undefined,
  });
  const handles = aCodec.decode(await a.request('refs', 'setup', null));
  const control = body => a.request('refs', 'control', body);
  const rawSync = payload => a.requestSync('interop.reference', 'invoke', payload, {
    timeoutMs: 10_000,
  }, REFERENCE_VERSION);
  const rawAsync = payload => a.request('interop.reference', 'invoke', payload, {
    timeoutMs: 10_000,
  }, REFERENCE_VERSION);

  return { a, aCodec, handlersA, handles, control, rawSync, rawAsync };
}

test('schedule reference policy binds service tag to one Agent session and exact live Context', TEST_OPTIONS, async t => {
  const { aCodec, handles, control, rawSync } = await fixture(t);
  const { agentA, agentB } = handles;

  const presetsA = agentA.ctx.get('agentPresets');
  assert.equal(presetsA?.then, undefined, 'ctx.get must complete synchronously');
  const tagA = aCodec.encode(presetsA).$aiosRef;
  assert.equal(tagA.snapshot.$agentPresetSession.v, 'session-a');
  assert.equal(presetsA.composedPreset(agentA.ctx), 'preset-a');

  const presetsB = agentB.ctx.get('agentPresets');
  const tagB = aCodec.encode(presetsB).$aiosRef;
  assert.equal(tagB.snapshot.$agentPresetSession.v, 'session-b');
  assert.notEqual(tagA.token, tagB.token, 'each Agent session receives its own service reference tag');
  assert.equal(presetsB.composedPreset(agentB.ctx), 'preset-b');

  await control({ action: 'reset' });
  assert.equal(presetsA.composedPreset(agentA.ctx), 'preset-a');
  assert.equal(presetsB.composedPreset(agentB.ctx), 'preset-b');
  let stats = await control({ action: 'stats' });
  assert.equal(stats.presetCalls, 2);
  assert.equal(stats.receivedLastIsAgentACtx, false, 'last call used Agent B exact Context');

  // Other Agent context is refused both through the proxy and raw sync invoke.
  await assert.rejects(presetsA.composedPreset(agentB.ctx));
  assert.throws(() => rawSync({
    reference: tagA,
    method: 'composedPreset',
    methodSync: true,
    args: [aCodec.encode(agentB.ctx)],
  }));
  stats = await control({ action: 'stats' });
  assert.equal(stats.presetCalls, 2, 'cross-Agent calls must never invoke native composedPreset');

  // Exact undefined result roundtrips on the listed method only.
  await control({ action: 'mode', mode: 'undefined' });
  const rawUndefinedWire = rawSync({
    reference: tagA,
    method: 'composedPreset',
    methodSync: true,
    args: [aCodec.encode(agentA.ctx)],
  });
  assert.deepEqual(rawUndefinedWire, { $aiosUndefined: true });
  assert.throws(() => aCodec.decode(rawUndefinedWire), /Malformed or unauthorized/);
  assert.strictEqual(presetsA.composedPreset(agentA.ctx), undefined);

  // Promise-returning preset implementation is refused on the sync method contract.
  await control({ action: 'mode', mode: 'promise' });
  assert.throws(
    () => presetsA.composedPreset(agentA.ctx),
    error => error.code === 'invalid_request' && /Promise/.test(error.message),
  );
  stats = await control({ action: 'stats' });
  assert.equal(stats.presetCalls, 5, 'undefined roundtrip invoked twice and Promise mode once');
});

test('schedule reference policy rejects wrong arity, service, handle, tag, method, and channel misuse', TEST_OPTIONS, async t => {
  const { aCodec, handles, control, rawSync, rawAsync } = await fixture(t);
  const { agentA, agentB, other } = handles;
  const presetsA = agentA.ctx.get('agentPresets');
  assert.equal(presetsA.composedPreset(agentA.ctx), 'preset-a');

  const agentTag = aCodec.encode(agentA).$aiosRef;
  const ctxAWire = aCodec.encode(agentA.ctx);
  const svcATag = aCodec.encode(presetsA).$aiosRef;
  const otherTag = aCodec.encode(other).$aiosRef;
  const agentTagNoSnapshot = Object.fromEntries(
    Object.entries(agentTag).filter(([key]) => key !== 'snapshot'));
  const serviceTagNoSnapshot = Object.fromEntries(
    Object.entries(svcATag).filter(([key]) => key !== 'snapshot'));
  const agentTagForgedSnapshot = {
    ...agentTag,
    snapshot: { ...agentTag.snapshot, 'session.id': { v: 'forged-session' } },
  };
  const nonExistentTag = { ...svcATag, token: 'forged-nonexistent-token' };
  const tagBService = aCodec.encode(agentB.ctx.get('agentPresets')).$aiosRef;
  const wrongBoundTag = { ...tagBService, snapshot: svcATag.snapshot };
  await control({ action: 'reset' });

  const rejectsSync = payload => assert.throws(() => rawSync(payload));
  const rejectsAsync = async payload => assert.rejects(rawAsync(payload));

  // ctx.get service name and arity on both channels; target get must not run.
  for (const args of [['tools'], [], ['agentPresets', 'extra']]) {
    rejectsSync({ reference: agentTag, method: 'ctx.get', methodSync: true, args });
    await rejectsAsync({ reference: agentTag, method: 'ctx.get', args });
  }
  await assert.rejects(agentA.ctx.get('tools'));

  // Non-Agent handles cannot call ctx.get even with a spoofed Agent snapshot.
  rejectsSync({ reference: otherTag, method: 'ctx.get', methodSync: true, args: ['agentPresets'] });
  await rejectsAsync({ reference: otherTag, method: 'ctx.get', args: ['agentPresets'] });
  await assert.rejects(other.ctx.get('agentPresets'));
  rejectsSync({
    reference: {
      ...otherTag,
      snapshot: {
        ...agentTag.snapshot,
      },
    },
    method: 'ctx.get',
    methodSync: true,
    args: ['agentPresets'],
  });

  // composedPreset exact arity, exact Agent ctx reference, and exact session-bound tag.
  for (const args of [[], [ctxAWire, ctxAWire], [{}], [aCodec.encode({ plain: 1 })]]) {
    rejectsSync({ reference: svcATag, method: 'composedPreset', methodSync: true, args });
    await rejectsAsync({ reference: svcATag, method: 'composedPreset', args });
  }
  await assert.rejects(presetsA.composedPreset());
  await assert.rejects(presetsA.composedPreset(agentA.ctx, agentA.ctx));
  await assert.rejects(presetsA.composedPreset({ plain: true }));

  for (const badServiceTag of [nonExistentTag, wrongBoundTag]) {
    rejectsSync({
      reference: badServiceTag,
      method: 'composedPreset',
      methodSync: true,
      args: [ctxAWire],
    });
    await rejectsAsync({
      reference: badServiceTag,
      method: 'composedPreset',
      args: [ctxAWire],
    });
  }

  // Wrong methods and dotted-path/reflection escapes are never granted this
  // reference authorization, on either channel.
  for (const [reference, method, args] of [
    [agentTag, 'get', ['agentPresets']],
    [agentTag, 'ctx.inject', ['agentPresets']],
    [agentTag, 'ctx.reflect.get', ['tools']],
    [agentTag, 'ctx.get.call', [ctxAWire, 'tools']],
    [svcATag, 'composedPresetExtra', [ctxAWire]],
    [svcATag, 'composedPreset.call', [ctxAWire]],
    [agentTagNoSnapshot, 'ctx.reflect.get', ['tools']],
    [agentTagNoSnapshot, 'ctx.inject', ['tools']],
    [agentTagForgedSnapshot, 'ctx.get', ['agentPresets']],
    [serviceTagNoSnapshot, 'serviceFor', ['session-a']],
    [serviceTagNoSnapshot, 'remoteComposedPreset', [ctxAWire]],
    [serviceTagNoSnapshot, 'select', []],
  ]) {
    rejectsSync({ reference, method, methodSync: true, args });
    await rejectsAsync({ reference, method, args });
  }
  await assert.rejects(agentA.ctx.reflect.get('tools'));
  await assert.rejects(agentA.ctx.inject('tools'));

  // methodSync and transport channel mismatches are denied before side effects.
  rejectsSync({ reference: agentTag, method: 'ctx.get', methodSync: false, args: ['agentPresets'] });
  rejectsSync({ reference: svcATag, method: 'composedPreset', methodSync: false, args: [ctxAWire] });
  await rejectsAsync({ reference: agentTag, method: 'ctx.get', methodSync: true, args: ['agentPresets'] });
  await rejectsAsync({ reference: svcATag, method: 'composedPreset', methodSync: true, args: [ctxAWire] });

  const stats = await control({ action: 'stats' });
  assert.equal(stats.presetCalls, 0, 'no rejected case may invoke native composedPreset');
  assert.equal(stats.contextGets.length, 0, 'no rejected case may invoke ctx.get');
  assert.equal(stats.otherGetCalls, 0, 'non-Agent ctx.get must never run');
  assert.equal(stats.reflectCalls, 0, 'ctx.reflect.get must never reach native code');
  assert.equal(stats.injectCalls, 0, 'ctx.inject must never reach native code');
  assert.equal(stats.mountCalls, 0, 'preset mount must never reach native code');
  assert.equal(stats.remotePresetCalls, 0, 'remoteComposedPreset must never reach native code');
  assert.equal(stats.serviceForCalls, 0, 'serviceFor must never reach native code');
  assert.equal(stats.selectCalls, 0, 'preset select must never reach native code');

  // The genuine path still works afterwards (no poisoned codec state).
  assert.equal(presetsA.composedPreset(agentA.ctx), 'preset-a');
  assert.equal(agentA.ctx.get('agentPresets').composedPreset(agentA.ctx), 'preset-a');
});

test('codec preserves $aiosUndefined only for listed methods', TEST_OPTIONS, async t => {
  const { a, aCodec, handles } = await fixture(t);
  assert.equal(aCodec.decode(aCodec.encode(undefined)), null, 'default undefined encoding remains null');

  // Non-listed session.append is sync-authorized but not preserveUndefined-listed.
  assert.strictEqual(handles.other.session.append(), null);
  assert.throws(() => aCodec.decode({ $aiosUndefined: true }), /Malformed or unauthorized/);

  const originalRequestSync = a.requestSync.bind(a);
  let override;
  a.requestSync = (...args) => {
    const result = originalRequestSync(...args);
    return override ?? result;
  };
  try {
    override = { $aiosUndefined: true };
    assert.throws(
      () => handles.other.session.append(),
      error => error.code === 'invalid_request' && /unauthorized/.test(error.message),
      'forged $aiosUndefined response on non-listed method must be rejected',
    );

    override = undefined;
    const presetsA = handles.agentA.ctx.get('agentPresets');
    override = { $aiosUndefined: true };
    assert.strictEqual(presetsA.composedPreset(handles.agentA.ctx), undefined);
  } finally {
    a.requestSync = originalRequestSync;
  }
});

test('schedule reference sync calls inherit business parent id and earliest deadline', TEST_OPTIONS, async t => {
  const { a, handlersA, handles, control } = await fixture(t);
  let outerContext;
  handlersA.set('aOuter.run', async (_payload, context) => {
    outerContext = {
      requestId: context.requestId,
      parentRequestId: context.parentRequestId ?? null,
      deadline: context.deadline,
    };
    const presets = handles.agentA.ctx.get('agentPresets');
    return presets.composedPreset(handles.agentA.ctx);
  });
  await control({ action: 'frames' });
  const result = await a.request('refs', 'startOuter', null, { timeoutMs: 10_000 });
  assert.equal(result, 'preset-a');
  assert.ok(outerContext?.deadline, 'outer business call must carry a deadline');

  const frames = (await control({ action: 'frames' }))
    .filter(frame => frame.method === 'ctx.get' || frame.method === 'composedPreset');
  assert.equal(frames.length, 2);
  assert.deepEqual(frames.map(frame => frame.method), ['ctx.get', 'composedPreset']);
  for (const frame of frames) {
    assert.equal(frame.sync, true);
    assert.equal(frame.parentRequestId, outerContext.requestId, 'nested sync reference call must inherit live parent id');
    assert.equal(frame.deadline, outerContext.deadline, 'nested sync call must keep earliest business deadline');
  }
});

test('service-session mappings prune on confirmed local/remote release and disposal only', async () => {
  class Presets {
    composedPreset() { return 'preset-ok'; }
  }
  const presets = new Presets();
  const ctx = {
    get(name) { return name === 'agentPresets' ? presets : undefined; },
  };
  class UnitAgent {
    constructor() {
      this.id = 'session-unit';
      this.options = { subagentDepth: 0 };
      this.session = { id: 'session-unit', header: { id: 'session-unit' } };
      this.ctx = ctx;
    }
  }
  const agent = new UnitAgent();
  const deps = {
    getNativeAgentPresets: () => presets,
    getLiveAgent: sessionId => (sessionId === 'session-unit' ? agent : undefined),
  };

  let failNextRelease = false;
  let aCodec;
  let bCodec;
  const bEndpoint = {
    identity: { worker: 'b', epoch: 22 },
    request() { return Promise.reject(new Error('unexpected B outbound request')); },
    requestSync() { throw new Error('unexpected B outbound sync request'); },
  };
  const aEndpoint = {
    identity: { worker: 'a', epoch: 11 },
    request(service, method, payload) {
      if (service === 'interop.reference' && method === 'release') {
        if (failNextRelease) {
          failNextRelease = false;
          return Promise.reject(Object.assign(new Error('transient release transport failure'), {
            code: 'unavailable',
          }));
        }
        for (const reference of payload.references) {
          bCodec.invokeLocal({ reference }, { sync: false, method: 'release' });
        }
        return Promise.resolve(null);
      }
      return Promise.resolve().then(() => bCodec.invokeLocal(payload, { sync: false }));
    },
    requestSync(service, method, payload) {
      assert.equal(service, 'interop.reference');
      assert.equal(method, 'invoke');
      return bCodec.invokeLocalSync(payload, { sync: true });
    },
  };
  const bPair = createScheduleTestCodec(bEndpoint, deps);
  bCodec = bPair.codec;
  const aPair = createScheduleTestCodec(aEndpoint, {
    getNativeAgentPresets: () => undefined,
    getLiveAgent: () => undefined,
  });
  aCodec = aPair.codec;

  const agentWire = bCodec.encode(agent, ['agent']);
  const agentProxy = aCodec.decode(agentWire);
  const presetsProxy = agentProxy.ctx.get('agentPresets');
  assert.equal(presetsProxy.composedPreset(agentProxy.ctx), 'preset-ok');
  assert.equal(aPair.policy.bindingCount, 1);
  assert.equal(bPair.policy.bindingCount, 1);

  // An unconfirmed/failed remote release must keep both mappings and local refs.
  const liveLocalRefs = bCodec.referenceStats().localReferences;
  failNextRelease = true;
  await assert.rejects(aCodec.releaseReference(presetsProxy), /transient release transport failure/);
  assert.equal(aPair.policy.bindingCount, 1, 'failed remote release must not prune client mapping');
  assert.equal(bPair.policy.bindingCount, 1, 'failed remote release must not prune owner mapping');
  assert.equal(bCodec.referenceStats().localReferences, liveLocalRefs);

  // A forged/stale release for an unknown token is not a confirmed local release.
  const serviceTag = aCodec.encode(presetsProxy).$aiosRef;
  bCodec.invokeLocal({ reference: { ...serviceTag, token: 'stale-unknown-token' } }, {
    sync: false,
    method: 'release',
  });
  assert.equal(bPair.policy.bindingCount, 1, 'unknown token release must not prune live mapping');

  // Confirmed retry releases on A (confirmRelease hook) and B (releaseLocal hook).
  assert.equal(await aCodec.releaseReference(presetsProxy), true);
  assert.equal(aPair.policy.bindingCount, 0);
  assert.equal(bPair.policy.bindingCount, 0);

  // Disposal prunes any remaining mappings on each codec independently.
  const agentProxy2 = aCodec.decode(bCodec.encode(agent, ['agent']));
  agentProxy2.ctx.get('agentPresets');
  assert.equal(aPair.policy.bindingCount, 1);
  assert.equal(bPair.policy.bindingCount, 1);
  bCodec.dispose();
  bCodec.dispose();
  assert.equal(bPair.policy.bindingCount, 0, 'codec dispose must clear remaining owner mappings');
  assert.equal(aPair.policy.bindingCount, 1, 'owner dispose does not touch client-side mapping early');
  aCodec.dispose();
  assert.equal(aPair.policy.bindingCount, 0, 'client codec dispose must clear remaining remote mappings');
});

test('exportReference rejects empty or non-string result scope keys without leaking tags', () => {
  class HandleResult {}
  for (const badScope of ['', 42]) {
    const endpoint = {
      identity: { worker: 'b', epoch: 22 },
      request() { return Promise.resolve(null); },
      requestSync() { return null; },
    };
    const { codec } = createScheduleTestCodec(endpoint, {
      getNativeAgentPresets: () => undefined,
      getLiveAgent: () => undefined,
    }, {
      overrides: {
        isMethodSync: method => (method === 'make' ? true : undefined),
        authorizeMethodCall: () => true,
        referenceScopeForResult: () => badScope,
      },
    });
    class Target { make() { return new HandleResult(); } }
    const target = new Target();
    const tag = codec.encode(target).$aiosRef;
    const baselineRefs = codec.referenceStats().localReferences;
    assert.throws(
      () => codec.invokeLocalSync({ reference: tag, method: 'make', methodSync: true, args: [] }, { sync: true }),
      error => error.code === 'invalid_request' && /non-empty/.test(error.message),
    );
    assert.equal(codec.referenceStats().localReferences, baselineRefs, 'rejected scope must not export a tag');
    codec.dispose();
  }
});
