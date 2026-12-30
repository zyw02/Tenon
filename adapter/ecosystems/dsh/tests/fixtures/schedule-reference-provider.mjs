import { parentPort, workerData } from 'node:worker_threads';
import { connectEndpoint, kEndpointState } from '../../../../interop/node/endpoint.mjs';
import { createScheduleTestCodec } from './schedule-reference-codec-options.mjs';

process.env.AIOS_INTEROP_EPOCH = String(workerData.epoch);

const state = {
  mode: 'ok',
  presetCalls: 0,
  receivedContexts: [],
  contextGets: [],
  otherGetCalls: 0,
  reflectCalls: 0,
  injectCalls: 0,
  mountCalls: 0,
  remotePresetCalls: 0,
  serviceForCalls: 0,
  selectCalls: 0,
};
const invokeFrames = [];
const handlers = new Map();
const endpoint = await connectEndpoint({
  ...workerData.options,
  handlers,
  onClose: error => parentPort.postMessage({ type: 'closed', error: error?.message ?? null }),
});

class FakeAgentPresets {
  mount() { state.mountCalls += 1; return undefined; }
  remoteComposedPreset() { state.remotePresetCalls += 1; return 'remote'; }
  serviceFor() { state.serviceForCalls += 1; return presets; }
  select() { state.selectCalls += 1; return undefined; }
  recompose() { return undefined; }
  register() { return () => {}; }
  readDocument() { return {}; }
  inspectCompositions() { return []; }
  composedPreset(ctx) {
    state.presetCalls += 1;
    state.receivedContexts.push(ctx);
    if (state.mode === 'undefined') return undefined;
    if (state.mode === 'promise') return Promise.resolve('preset-a');
    if (ctx === agentA.ctx) return 'preset-a';
    if (ctx === agentB.ctx) return 'preset-b';
    return 'other';
  }
}

class FakeContext {
  constructor(ownerId) {
    this.ownerId = ownerId;
  }
  get(name) {
    state.contextGets.push({ ownerId: this.ownerId, name });
    return name === 'agentPresets' ? presets : undefined;
  }
  inject() {
    state.injectCalls += 1;
    return () => {};
  }
  get reflect() {
    return {
      get: () => {
        state.reflectCalls += 1;
        return presets;
      },
    };
  }
}

const presets = new FakeAgentPresets();
const agents = new Map();

class FakeAgent {
  constructor(id, cwd) {
    this.id = id;
    this.options = { subagentDepth: 0 };
    this.session = {
      id,
      header: { id, cwd, delegationDepth: 0 },
    };
    this.ctx = new FakeContext(id);
  }
}

const agentA = new FakeAgent('session-a', '/work/a');
const agentB = new FakeAgent('session-b', '/work/b');
agents.set(agentA.session.id, agentA);
agents.set(agentB.session.id, agentB);

class OtherHandle {
  constructor() {
    this.ctx = {
      get: () => {
        state.otherGetCalls += 1;
        return presets;
      },
    };
    this.session = { append: () => undefined };
  }
}
const other = new OtherHandle();

const { codec } = createScheduleTestCodec(endpoint, {
  getNativeAgentPresets: () => presets,
  getLiveAgent: sessionId => agents.get(sessionId),
});

const rawInvokeHandler = endpoint[kEndpointState].handlers.get('interop.reference.invoke');
endpoint[kEndpointState].handlers.set('interop.reference.invoke', (payload, context) => {
  invokeFrames.push({
    method: payload?.method ?? null,
    parentRequestId: context?.parentRequestId ?? null,
    deadline: context?.deadline ?? null,
    sync: context?.sync === true,
  });
  return rawInvokeHandler(payload, context);
});

handlers.set('refs.setup', () => ({
  agentA: codec.encode(agentA, ['agent']),
  agentB: codec.encode(agentB, ['agent']),
  other: codec.encode(other, ['other']),
}));

handlers.set('refs.control', payload => {
  if (payload?.action === 'mode') state.mode = payload.mode;
  else if (payload?.action === 'reset') {
    state.presetCalls = 0;
    state.receivedContexts.length = 0;
    state.contextGets.length = 0;
    state.otherGetCalls = 0;
    state.reflectCalls = 0;
    state.injectCalls = 0;
    state.mountCalls = 0;
    state.remotePresetCalls = 0;
    state.serviceForCalls = 0;
    state.selectCalls = 0;
  } else if (payload?.action === 'stats') {
    return {
      presetCalls: state.presetCalls,
      receivedLastIsAgentACtx: state.receivedContexts.at(-1) === agentA.ctx,
      contextGets: state.contextGets.map(item => ({ ...item })),
      otherGetCalls: state.otherGetCalls,
      reflectCalls: state.reflectCalls,
      injectCalls: state.injectCalls,
      mountCalls: state.mountCalls,
      remotePresetCalls: state.remotePresetCalls,
      serviceForCalls: state.serviceForCalls,
      selectCalls: state.selectCalls,
    };
  } else if (payload?.action === 'frames') {
    return invokeFrames.splice(0);
  }
  return { ok: true };
});

handlers.set('refs.startOuter', async () => endpoint.request('aOuter', 'run', null, { timeoutMs: 10_000 }));

parentPort.postMessage({ type: 'ready' });
