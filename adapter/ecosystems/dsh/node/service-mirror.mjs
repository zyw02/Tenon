import { appendFileSync, existsSync, unlinkSync, writeFileSync } from 'node:fs';
import { randomUUID } from 'node:crypto';
import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import { PROTOCOL_CODES } from '../../../interop/node/protocol.mjs';
import {
  createValueCodec,
  endpointReferenceStats,
  snapshotReference,
} from '../../../interop/node/proxy.mjs';
import { isSyncToolCallback, toolRootValueSync } from './tool-root-sync.mjs';

const VERSION = '1';
const REMOTE_PROXY = Symbol('aios.dsh.remoteProxy');
const FS_METHOD_SPECS = [['resolve', false], ['stat', false], ['readText', false], ['processPath', true], ['listDir', false], ['lstat', false]];
const FS_MUTATION_SPECS = [['writeText', false], ['editText', false], ['patchText', false], ['deleteFile', false], ['moveFile', false]];
const FS_ALL_METHOD_SPECS = [...FS_METHOD_SPECS, ...FS_MUTATION_SPECS];
const FS_STREAM_SPECS = [['streamText', false], ['next', false], ['close', false]];
const FS_NATIVE_STREAM_METHOD_SPECS = [...FS_METHOD_SPECS, ['streamText', false]];
const FS_EVENT_PRESERVE_UNDEFINED_METHODS = Object.freeze(['observed', 'writeIntent', 'editIntent', 'deleteIntent']);
const FS_INTENT_METHODS = Object.freeze({
  'fs/write-intent': 'writeIntent',
  'fs/edit-intent': 'editIntent',
  'fs/delete-intent': 'deleteIntent',
});

const SERVICE_SPECS = Object.freeze({
  'dsh.fs': {
    property: 'fs',
    methods: FS_METHOD_SPECS,
  },
  'dsh.fs.mutations': {
    property: 'fs',
    methods: FS_MUTATION_SPECS,
    nativeMethods: FS_ALL_METHOD_SPECS,
  },
  'dsh.fs.events': {
    property: 'fs',
    methods: [
      ['observed', true], ['subscribeObserved', true],
      ['writeIntent', false], ['editIntent', false], ['deleteIntent', false],
    ],
    nativeMethods: FS_ALL_METHOD_SPECS,
  },
  'dsh.fs.stream': {
    property: 'fs',
    methods: FS_STREAM_SPECS,
    proxyMethods: [['streamText', false]],
    nativeMethods: FS_NATIVE_STREAM_METHOD_SPECS,
  },
  'dsh.fs.bytes': {
    property: 'fs',
    methods: [['readBytes', false]],
    nativeMethods: [...FS_NATIVE_STREAM_METHOD_SPECS, ['readBytes', false]],
  },
  'dsh.attachments': {
    property: 'attachments',
    methods: [['imageLimits', true], ['saveImage', false]],
    proxyMethods: [['saveImage', false]],
  },
  'dsh.llm': {
    property: 'llm',
    methods: [['resolveModelInfo', false]],
  },
  'dsh.agents': {
    property: 'agents',
    methods: [['turnBoundaryOf', true]],
  },
  'dsh.tools': {
    property: 'tools',
    methods: [['register', true]],
  },
  'dsh.tools.lookup': {
    property: 'tools',
    methods: [['get', true]],
  },
  'dsh.tools.root': {
    property: 'tools',
    methods: [['setRoot', true]],
  },
  'dsh.systemPrompt': {
    property: 'systemPrompt',
    methods: [['section', true], ['getSectionOrder', true]],
  },
  'dsh.terminals': {
    property: 'terminals',
    methods: [['spawn', false], ['startSend', true], ['read', true], ['kill', false], ['list', true]],
  },
  'dsh.userQuestions': {
    property: 'userQuestions',
    methods: [['ask', false], ['askTimed', false]],
  },
  'dsh.tools.result': {
    property: 'tools',
    methods: [['subscribe', true]],
    nativeMethods: [['register', true]],
  },
  'dsh.workingDirectory': {
    property: 'workingDirectory',
    methods: [['ensure', false], ['host', true]],
  },
  'dsh.skills': {
    property: 'skills',
    methods: [['list', false], ['get', false], ['snapshot', false]],
  },
  'dsh.agent.preStep': {
    property: 'agents',
    methods: [['subscribe', true]],
    nativeMethods: [['turnBoundaryOf', true]],
  },
  'dsh.schedule': {
    property: 'schedule',
    methods: [['deliveryLimits', true], ['create', false], ['list', false], ['view', false], ['edit', false]],
  },
  'dsh.web': {
    property: 'web',
    methods: [['registerFetchProvider', true]],
  },
  'dsh.sessionProjections': {
    property: 'sessionProjections',
    methods: [['register', true], ['ready', false], ['dispose', false]],
    nativeMethods: [['register', true]],
  },
  // Dedicated registration-only alias over B's native SkillRegistry. Its
  // proxy in A deliberately never exposes list/get/snapshot.
  'dsh.skills.provider': {
    property: 'skills',
    methods: [['registerProvider', true]],
  },
});

const CALLER_REGISTRATION_ADDRESSES = new Set([
  'dsh.tools.register',
  'dsh.tools.root.setRoot',
  'dsh.systemPrompt.section',
  'dsh.web.registerFetchProvider',
  'dsh.sessionProjections.register',
  'dsh.skills.provider.registerProvider',
  'dsh.tools.result.subscribe',
  'dsh.agent.preStep.subscribe',
  'dsh.fs.events.subscribeObserved',
]);
const INCOMING_CALLBACK_ADDRESSES = new Set([
  'dsh.tools.register',
  'dsh.systemPrompt.section',
  'dsh.tools.root.setRoot',
  'dsh.web.registerFetchProvider',
  'dsh.sessionProjections.register',
  'dsh.skills.provider.registerProvider',
  'dsh.tools.result.subscribe',
  'dsh.agent.preStep.subscribe',
  'dsh.fs.events.subscribeObserved',
]);
const PROJECTION_UNCHANGED_KEY = '$aiosUnchangedMarker';
const RETIRED_PROJECTION_READY_LIMIT = 128;

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

function unavailable(message) {
  return Object.assign(new Error(message), {
    code: 'dependency_unavailable',
    stage: 'admission',
    started: false,
  });
}

function descriptor(service) {
  const spec = SERVICE_SPECS[service];
  return {
    service,
    version: 1,
    methods: spec.methods.map(([name, sync]) => ({ name, sync })),
  };
}

function allDescriptors() {
  return Object.keys(SERVICE_SPECS).map(descriptor);
}

function validateDescriptors(services) {
  if (!Array.isArray(services)) throw invalidRequest('services must be an array');
  const supported = new Map(allDescriptors().map(item => [item.service, item]));
  const seen = new Set();
  return services.map(actual => {
    const expected = supported.get(actual?.service);
    if (!expected || String(actual.version) !== VERSION
      || JSON.stringify(actual.methods) !== JSON.stringify(expected.methods)) {
      throw invalidRequest(`unsupported service descriptor: ${actual?.service ?? '<missing>'}`);
    }
    if (seen.has(actual.service)) throw invalidRequest(`duplicate service: ${actual.service}`);
    seen.add(actual.service);
    return expected;
  });
}

function keepsFsEventUndefined(service, method) {
  return service === 'dsh.fs.events' && FS_EVENT_PRESERVE_UNDEFINED_METHODS.includes(method);
}

function nativeSurfaceReady(service, spec, target) {
  const methods = spec.nativeMethods ?? spec.methods;
  return methods.every(([method]) => service === 'dsh.attachments' && method === 'imageLimits'
    ? Boolean(target.imageLimits && typeof target.imageLimits === 'object' && Array.isArray(target.imageLimits.mediaTypes))
    : typeof target[method] === 'function');
}

function saveImageInputForWire(input) {
  if (!input || typeof input !== 'object' || Array.isArray(input) || !(input.data instanceof Uint8Array)) {
    throw invalidRequest('dsh.attachments.saveImage requires Uint8Array data');
  }
  return {
    ...input,
    data: Buffer.from(input.data.buffer, input.data.byteOffset, input.data.byteLength).toString('base64'),
  };
}

/**
 * Run a mirrored tool's execute and release the ToolExecution argument once it
 * settles. Cleanup failure must never replace an already computed tool result
 * or domain error; the codec retains failed releases for a later drain.
 */
export async function runToolExecuteWithRelease(tool, execArgs, release, onReleaseError) {
  let outcome;
  let failure;
  let failed = false;
  try {
    outcome = await Reflect.apply(tool.execute, tool, execArgs);
  } catch (error) {
    failed = true;
    failure = error;
  }
  try {
    await release(execArgs[1]);
  } catch (error) {
    onReleaseError?.(error);
  }
  if (failed) throw failure;
  return outcome;
}

function freshenRegistrationValue(value, seenObjects = new WeakMap(), seenFunctions = new WeakMap()) {
  if (typeof value === 'function') {
    if (seenFunctions.has(value)) return seenFunctions.get(value);
    const original = value;
    const wrapper = function (...args) {
      return Reflect.apply(original, this, args);
    };
    seenFunctions.set(value, wrapper);
    return wrapper;
  }
  if (value === null || typeof value !== 'object') return value;
  if (seenObjects.has(value)) return seenObjects.get(value);
  if (Array.isArray(value)) {
    const copy = [];
    seenObjects.set(value, copy);
    for (const item of value) {
      copy.push(freshenRegistrationValue(item, seenObjects, seenFunctions));
    }
    return copy;
  }
  const prototype = Object.getPrototypeOf(value);
  if (prototype !== Object.prototype && prototype !== null) return value;
  const copy = Object.create(prototype);
  seenObjects.set(value, copy);
  for (const [key, item] of Object.entries(value)) {
    copy[key] = freshenRegistrationValue(item, seenObjects, seenFunctions);
  }
  return copy;
}

function preStepSubscribeOptions(value) {
  if (value === undefined || value === null) return {};
  if (typeof value !== 'object' || Array.isArray(value)) {
    throw invalidRequest('dsh.agent.preStep.subscribe options must be a plain object');
  }
  for (const key of Object.keys(value)) {
    if (key !== 'prepend' && key !== 'global') {
      throw invalidRequest(`unsupported dsh.agent.preStep.subscribe option: ${key}`);
    }
    if (typeof value[key] !== 'boolean') {
      throw invalidRequest(`dsh.agent.preStep.subscribe option ${key} must be a boolean`);
    }
  }
  return {
    ...(value.prepend === true ? { prepend: true } : {}),
    ...(value.global === true ? { global: true } : {}),
  };
}

function collectIncomingCallbacks(wireArgs, ownWorker) {
  const tags = new Map();
  const visit = value => {
    if (Array.isArray(value)) {
      for (const item of value) visit(item);
      return;
    }
    if (!value || typeof value !== 'object') return;
    if (Object.hasOwn(value, '$aiosRef')) {
      const tag = value.$aiosRef;
      if (tag && typeof tag === 'object' && tag.kind === 'callback'
        && tag.owner !== ownWorker && typeof tag.token === 'string') {
        tags.set(`${tag.owner}\0${tag.ownerEpoch}\0${tag.token}`, tag);
      }
      return;
    }
    for (const item of Object.values(value)) visit(item);
  };
  for (const arg of wireArgs) visit(arg);
  return [...tags.values()];
}

function collectOwnedCallbacks(wireArgs, ownWorker) {
  const tags = new Map();
  const visit = value => {
    if (Array.isArray(value)) {
      for (const item of value) visit(item);
      return;
    }
    if (!value || typeof value !== 'object') return;
    if (Object.hasOwn(value, '$aiosRef')) {
      const tag = value.$aiosRef;
      if (tag && typeof tag === 'object' && tag.kind === 'callback'
        && tag.owner === ownWorker && typeof tag.token === 'string') {
        tags.set(`${tag.owner}\0${tag.ownerEpoch}\0${tag.token}`, tag);
      }
      return;
    }
    for (const item of Object.values(value)) visit(item);
  };
  for (const arg of wireArgs) visit(arg);
  return [...tags.values()];
}

function releaseIncomingCallbacks(codec, tags) {
  if (!tags || tags.length === 0) return;
  for (const tag of tags) {
    try {
      const pending = codec.releaseReference(tag, { includeCallbacks: true });
      pending?.catch?.(() => {});
    } catch {
      // Release failures remain recorded by the codec for drainReleases().
    }
  }
}

function wrapProjectionSchema(schema) {
  if (!schema || typeof schema !== 'object' || typeof schema.parse !== 'function') return schema;
  const parse = schema.parse;
  return {
    parse(value) {
      return Reflect.apply(parse, schema, [value]);
    },
  };
}

function prepareProjectionDefinition(definition) {
  if (!definition || typeof definition !== 'object' || Array.isArray(definition)
    || typeof definition.apply !== 'function') {
    return definition;
  }
  const marker = randomUUID();
  const originalApply = definition.apply;
  const originalWire = definition.wire && typeof definition.wire === 'object'
    && typeof definition.wire.view === 'function'
    ? { wire: definition.wire, view: definition.wire.view }
    : undefined;
  const wrapped = {
    ...definition,
    ...(definition.stateSchema === undefined
      ? {}
      : { stateSchema: wrapProjectionSchema(definition.stateSchema) }),
    apply: (state, event) => {
      const result = Reflect.apply(originalApply, definition, [state, event]);
      return result === state ? { [PROJECTION_UNCHANGED_KEY]: marker } : result;
    },
    [PROJECTION_UNCHANGED_KEY]: marker,
  };
  if (definition.wire && typeof definition.wire === 'object'
    && definition.wire.viewSchema !== undefined) {
    wrapped.wire = {
      ...wrapped.wire,
      viewSchema: wrapProjectionSchema(definition.wire.viewSchema),
    };
  }
  if (originalWire) {
    wrapped.wire = {
      ...wrapped.wire,
      view: state => {
        const result = Reflect.apply(originalWire.view, originalWire.wire, [state]);
        return result === state ? { [PROJECTION_UNCHANGED_KEY]: marker } : result;
      },
    };
  }
  return wrapped;
}

function wrapProjectionIdentity(definition, marker) {
  if (marker === undefined) return definition;
  if (typeof marker !== 'string' || marker.length < 16 || marker.length > 128) {
    throw invalidRequest('invalid sessionProjections state identity marker');
  }
  if (!definition || typeof definition !== 'object' || Array.isArray(definition)) {
    throw invalidRequest('sessionProjections.register requires a definition object');
  }
  const unchanged = value => value !== null && typeof value === 'object' && !Array.isArray(value)
    && Object.keys(value).length === 1 && value[PROJECTION_UNCHANGED_KEY] === marker;
  if (typeof definition.apply === 'function') {
    const originalApply = definition.apply;
    definition.apply = (state, event) => {
      const result = originalApply(state, event);
      return unchanged(result) ? state : result;
    };
  }
  if (definition.wire && typeof definition.wire === 'object'
    && typeof definition.wire.view === 'function') {
    const originalView = definition.wire.view;
    definition.wire = {
      ...definition.wire,
      view: state => {
        const result = originalView(state);
        return unchanged(result) ? state : result;
      },
    };
  }
  return definition;
}

function projectionDisposeOptions(value) {
  if (value === undefined || value === null) return { final: false };
  if (typeof value !== 'object' || Array.isArray(value)) {
    throw invalidRequest('sessionProjections.dispose options must be a plain object');
  }
  for (const key of Object.keys(value)) {
    if (key !== 'final' || typeof value.final !== 'boolean') {
      throw invalidRequest('unsupported sessionProjections.dispose option');
    }
  }
  return { final: value.final === true };
}

/** Restore B's exact ToolDefinition objects after A's native root selects them. */
function preserveToolIdentity(root) {
  let registrations;
  const canonical = (tool, scope) => {
    if (!tool || !registrations) return tool;
    return registrations.get(tool.name, scope) ?? tool;
  };
  return {
    register: (...args) => root.register(...args),
    include(registry) {
      registrations = registry;
      return root.include(registry);
    },
    get: (name, scope) => canonical(root.get(name, scope), scope),
    getAll: scope => root.getAll(scope).map(tool => canonical(tool, scope)),
  };
}

function valueSync(path, value) {
  const [service, method, ...nested] = path;
  if (service === 'dsh.tools.root') return toolRootValueSync(path, value);
  if (path.length === 0) return typeof value === 'function';
  const semantic = nested.filter(segment => segment !== 'args' && !Number.isInteger(segment));
  if (service === 'dsh.tools.result' && method === 'subscribe') {
    return semantic.length === 0 && typeof value === 'function';
  }
  if (semantic.length === 0 && typeof value === 'function'
    && ((service === 'dsh.tools' && method === 'register')
      || (service === 'dsh.systemPrompt' && method === 'section'))) {
    return true;
  }
  if (service === 'dsh.tools' && method === 'register') return isSyncToolCallback(nested);
  if (service === 'dsh.web' && method === 'registerFetchProvider') {
    return semantic.length === 1 && semantic[0] === 'available';
  }
  if (service === 'dsh.sessionProjections' && method === 'register') {
    if (semantic.length === 1 && ['init', 'apply'].includes(semantic[0])) return true;
    if (semantic.length === 2 && semantic[0] === 'wire' && semantic[1] === 'view') return true;
    if (semantic.length === 2 && semantic[0] === 'stateSchema' && semantic[1] === 'parse') return true;
    return semantic.length === 3
      && semantic[0] === 'wire'
      && semantic[1] === 'viewSchema'
      && semantic[2] === 'parse';
  }
  if (service === 'dsh.sessionProjections' && method === 'ready') {
    return semantic.length === 1 && semantic[0] === 'stateOf' && typeof value === 'function';
  }
  if (service === 'dsh.agent.preStep' && method === 'subscribe') return false;
  // Observed listeners are ordinary synchronous Cordis emit callbacks; B's
  // native fs/observed emit must invoke them without a Promise boundary.
  if (service === 'dsh.fs.events' && method === 'subscribeObserved') {
    return semantic.length === 0 && typeof value === 'function';
  }
  // Intent continuations are remote callbacks invoked asynchronously by B's
  // native waterfall; never mark them as synchronous local callbacks.
  if (service === 'dsh.fs.events') return false;
  if (service === 'dsh.skills.provider' && method === 'registerProvider') {
    if (semantic.length === 0) return typeof value === 'function';
    return semantic.length === 1 && semantic[0] === 'invalidate'
      && typeof value === 'function';
  }
  return service === 'dsh.systemPrompt' && method === 'section'
    && semantic.length === 1 && semantic[0] === 'text';
}

function plainFetchProvider(provider) {
  if (!provider || typeof provider !== 'object') return provider;
  return {
    id: provider.id,
    ...(provider.title === undefined ? {} : { title: provider.title }),
    ...(provider.description === undefined ? {} : { description: provider.description }),
    available: () => provider.available(),
    ...(typeof provider.ready === 'function' ? { ready: route => provider.ready(route) } : {}),
    fetch: (request, signal) => provider.fetch(request, signal),
  };
}

const AGENT_HEADER_SNAPSHOT_FIELDS = [
  'version', 'id', 'createdAt', 'cwd', 'parentSession', 'isSeeded', 'origin',
  'delegationDepth', 'agentPreset',
];

function isToolExecution(value) {
  return Boolean(value && typeof value === 'object'
    && typeof value.callId === 'string' && typeof value.token === 'symbol'
    && typeof value.deferContext === 'function');
}

function isToolExecutionTag(tag) {
  const snapshot = tag?.snapshot;
  return tag?.kind === 'handle' && Boolean(snapshot)
    && typeof snapshot.callId?.v === 'string'
    && Object.hasOwn(snapshot, 'arguments')
    && Object.hasOwn(snapshot, 'host');
}

function toolExecutionReferenceSnapshot(_path, value, exportReference) {
  if (!isToolExecution(value)) return undefined;
  return {
    callId: value.callId,
    signal: snapshotReference(exportReference(value.signal, "signal")),
    rootCallId: value.rootCallId,
    name: value.name,
    arguments: value.arguments,
    host: value.host,
    schema: value.schema,
    agent: value.agent === undefined
      ? undefined
      : snapshotReference(exportReference(value.agent, "handle", "agent")),
    ...(value.toolStep === undefined ? { toolStep: undefined } : {}),
    ...(value.parent === undefined ? { parent: undefined } : {}),
  };
}

function skillProviderReferenceSnapshot(_path, value) {
  if (!value || typeof value !== 'object' || typeof value.name !== 'string'
    || typeof value.list !== 'function' || typeof value.get !== 'function') {
    return undefined;
  }
  return { name: value.name };
}

/**
 * Agent is a class instance, so ordinary reference handles cannot expose its
 * synchronous data properties. Project only its stable identity/header data;
 * methods and every unprojected dynamic property remain remote references.
 */
function agentReferenceSnapshot(path, value) {
  if (path.at(-1) !== 'agent' || !value || typeof value !== 'object'
    || typeof value.id !== 'string' || !value.options || !value.session?.header) {
    return undefined;
  }
  const header = Object.fromEntries(AGENT_HEADER_SNAPSHOT_FIELDS
    .filter(key => value.session.header[key] !== undefined)
    .map(key => [key, value.session.header[key]]));
  return {
    id: value.id,
    'options.subagentDepth': value.options.subagentDepth,
    'session.id': value.session.id,
    'session.header': header,
  };
}

const AGENT_PRESET_SERVICE_SNAPSHOT_KEY = '$agentPresetService';

function isAgentTagWithSession(tag) {
  const sessionEntry = tag?.kind === 'handle' ? tag.snapshot?.['session.id'] : undefined;
  return typeof sessionEntry?.v === 'string' && sessionEntry.v.length > 0
    && Boolean(tag.snapshot['session.header']);
}

function matchesAgentTag(value, tag) {
  const sessionId = tag?.snapshot?.['session.id']?.v;
  return typeof sessionId === 'string' && Boolean(value && typeof value === 'object' && typeof value.id === 'string'
    && value.options && value.session?.header && value.session.id === sessionId
    && value.ctx && typeof value.ctx.get === 'function');
}

function tagKey(tag) {
  return `${tag.owner}\0${tag.ownerEpoch}\0${tag.token}`;
}

function agentSessionId(tag) {
  return isAgentTagWithSession(tag) ? tag.snapshot['session.id'].v : undefined;
}

function isAgentCtxRef(argRef) {
  return Boolean(argRef && Array.isArray(argRef.path) && argRef.path.length === 1
    && argRef.path[0] === 'ctx' && isAgentTagWithSession(argRef.tag));
}

/**
 * Per-endpoint reference policy for the two synchronous calls targetFor makes
 * for a new target: `agent.ctx.get('agentPresets')` and that registry's
 * `composedPreset(agent.ctx)`. Service tags are associated per session, and the
 * composedPreset argument must be the exact live Agent's native Context both as
 * a handle path on the client and as decoded context identity on the owner.
 */
export const AGENT_PRESET_SESSION_SNAPSHOT_KEY = '$agentPresetSession';

export function createScheduleContextReferencePolicy({
  getNativeAgentPresets,
  getLiveAgent,
  unwrap = value => value,
}) {
  const sessionByServiceTag = new Map();
  const sameImplementation = (left, right) => left !== undefined && right !== undefined
    && unwrap(left) === unwrap(right);

  const boundSessionOf = tag => tag?.snapshot?.[AGENT_PRESET_SESSION_SNAPSHOT_KEY]?.v;
  const isServiceTag = tag => tag?.kind === 'handle'
    && tag.snapshot?.[AGENT_PRESET_SERVICE_SNAPSHOT_KEY]?.v === true
    && typeof boundSessionOf(tag) === 'string' && boundSessionOf(tag).length > 0
    && sessionByServiceTag.get(tagKey(tag)) === boundSessionOf(tag);
  const matchesSession = (tag, sessionId) => isServiceTag(tag)
    && boundSessionOf(tag) === sessionId;

  const methodSync = (method, tag, localValue, args, argRefs) => {
    if (method === 'ctx.get') {
      if (!Array.isArray(args) || args.length !== 1 || args[0] !== 'agentPresets') return undefined;
      if (!isAgentTagWithSession(tag)) return undefined;
      if (localValue !== undefined && !matchesAgentTag(localValue, tag)) return undefined;
      return true;
    }
    if (method === 'composedPreset') {
      if (!Array.isArray(args) || args.length !== 1) return undefined;
      if (!Array.isArray(argRefs) || argRefs.length !== 1 || !isAgentCtxRef(argRefs[0])) return undefined;
      const sessionId = agentSessionId(argRefs[0].tag);
      if (!matchesSession(tag, sessionId)) return undefined;
      if (localValue !== undefined) {
        if (!sameImplementation(localValue, getNativeAgentPresets())
          || typeof localValue.composedPreset !== 'function') return undefined;
        if (!argRefs[0].localValue || !matchesAgentTag(argRefs[0].localValue, argRefs[0].tag)
          || argRefs[0].localValue.session.id !== sessionId) return undefined;
      }
      return true;
    }
    return undefined;
  };

  const AGENT_METHOD_ALLOWLIST = new Set([
    'session.append',
    'session.eventAt',
    'session.requestHeader',
    'signal.throwIfAborted',
  ]);

  const authorizeCall = (method, tag, localValue, args, argRefs) => {
    if (method === null) return true;
    if (method === 'ctx.get') {
      if (!Array.isArray(args) || args.length !== 1 || args[0] !== 'agentPresets') return false;
      if (!isAgentTagWithSession(tag) || !matchesAgentTag(localValue, tag)) return false;
      const live = getLiveAgent(agentSessionId(tag));
      return Boolean(live && unwrap(live) === unwrap(localValue));
    }
    if (method === 'composedPreset') {
      if (tag?.kind !== 'handle'
        || tag.snapshot?.[AGENT_PRESET_SERVICE_SNAPSHOT_KEY]?.v !== true) return false;
      if (!isServiceTag(tag) || !sameImplementation(localValue, getNativeAgentPresets())) return false;
      if (!Array.isArray(args) || args.length !== 1
        || args[0] === null || typeof args[0] !== 'object') return false;
      if (!Array.isArray(argRefs) || argRefs.length !== 1 || !isAgentCtxRef(argRefs[0])) return false;
      const sessionId = agentSessionId(argRefs[0].tag);
      if (!matchesSession(tag, sessionId)) return false;
      const refAgent = argRefs[0].localValue;
      if (!refAgent || !matchesAgentTag(refAgent, argRefs[0].tag)
        || refAgent.session.id !== sessionId) return false;
      const live = getLiveAgent(sessionId);
      if (!live || unwrap(live) !== unwrap(refAgent) || !live.ctx) return false;
      return args[0] === refAgent.ctx && unwrap(args[0]) === unwrap(live.ctx)
        && typeof args[0].get === 'function';
    }
    if (isAgentTagWithSession(tag)) {
      if (method === 'ctx.effect') {
        return Array.isArray(args) && (args.length === 1 || args.length === 2)
          && typeof args[0] === 'function'
          && Array.isArray(argRefs) && argRefs[0]?.tag?.kind === 'callback'
          && (args.length === 1 || typeof args[1] === 'string');
      }
      return AGENT_METHOD_ALLOWLIST.has(method);
    }
    if (tag?.kind === 'handle' && tag.snapshot?.[AGENT_PRESET_SERVICE_SNAPSHOT_KEY]?.v === true) {
      return false;
    }
    if (isToolExecutionTag(tag)) {
      return method === 'deferContext' || method === 'concludeTurn';
    }
    return true;
  };

  const onMethodResult = (method, referenceTag, args, resultTag) => {
    if (method !== 'ctx.get' || !resultTag) return;
    if (!Array.isArray(args) || args.length !== 1 || args[0] !== 'agentPresets') return;
    const sessionId = agentSessionId(referenceTag);
    const boundSession = boundSessionOf(resultTag);
    if (!sessionId || boundSession !== sessionId) return;
    sessionByServiceTag.set(tagKey(resultTag), sessionId);
  };

  const referenceScopeForResult = (method, referenceTag, args) => {
    if (method !== 'ctx.get' || !Array.isArray(args) || args.length !== 1 || args[0] !== 'agentPresets') {
      return undefined;
    }
    return agentSessionId(referenceTag);
  };

  const referenceSnapshot = (path, value, _exportReference, scopeKey) => (
    path.length === 0 && typeof scopeKey === 'string' && scopeKey.length > 0
      && sameImplementation(value, getNativeAgentPresets())
      ? {
        [AGENT_PRESET_SERVICE_SNAPSHOT_KEY]: true,
        [AGENT_PRESET_SESSION_SNAPSHOT_KEY]: scopeKey,
      } : undefined
  );

  const onReferenceRelease = tag => {
    if (tag) sessionByServiceTag.delete(tagKey(tag));
  };

  return {
    methodSync,
    authorizeCall,
    onMethodResult,
    referenceScopeForResult,
    onReferenceRelease,
    get bindingCount() {
      return sessionByServiceTag.size;
    },
    referenceSnapshot,
    preserveUndefinedMethods: ['ctx.get', 'composedPreset'],
  };
}


function signalArgument(service, method, args) {
  if (service === 'dsh.fs.stream' && method === 'streamText') return args[1];
  if (service === 'dsh.fs.bytes' && method === 'readBytes') return args[1];
  if (service === 'dsh.llm' && method === 'resolveModelInfo') return args[2];
  if (service === 'dsh.fs' || service === 'dsh.fs.mutations') {
    if (method === 'resolve') return args[1]?.signal;
    if (method === 'stat' || method === 'readText' || method === 'listDir') return args[1];
    if (method === 'lstat') return args[2];
    if (method === 'writeText' || method === 'editText' || method === 'patchText' || method === 'moveFile') return args[3];
    if (method === 'deleteFile') return args[2];
  }
  if (service === 'dsh.terminals' && method === 'spawn') return args[2];
  if (service === 'dsh.workingDirectory' && method === 'ensure') return args[1];
  if (service === 'dsh.schedule' && (method === 'create' || method === 'edit')) return args[2];
  if (service === 'dsh.userQuestions' && (method === 'ask' || method === 'askTimed')) return args[0]?.signal;
  if (service === 'dsh.skills') return method === 'get' ? args[1]?.signal : args[0]?.signal;
  return undefined;
}

function serviceTimeoutMs(address, args) {
  // Legacy and indefinite timed questions use ask(). Infinity omits a
  // local timer only: the endpoint still inherits cancellation and deadline.
  if (address === 'dsh.userQuestions.ask') return Infinity;
  if (address !== 'dsh.userQuestions.askTimed') return 30_000;
  const waitMs = args[2]; // askTimed(question, callId, milliseconds)
  if (waitMs === -1) return Infinity;
  if (!Number.isSafeInteger(waitMs) || waitMs <= 0) return 30_000;
  // Above Node's signed timer range setTimeout would fire after just 1 ms.
  return waitMs > 0x7fff_ffff - 30_000 ? Infinity : waitMs + 30_000;
}

function derivedSignal(service, method, args) {
  const parent = signalArgument(service, method, args);
  if (!parent) return { args, derived: undefined, controller: undefined };
  const controller = new AbortController();
  const forwardAbort = () => controller.abort(parent.reason);
  if (parent.aborted) {
    forwardAbort();
  } else {
    parent.addEventListener('abort', forwardAbort, { once: true });
    controller.signal.addEventListener('abort', () => {
      parent.removeEventListener('abort', forwardAbort);
    }, { once: true });
  }
  const derived = controller.signal;
  const derivedArgs = [...args];
  if (service === 'dsh.fs.stream' && method === 'streamText') {
    derivedArgs[1] = derived;
  } else if (service === 'dsh.fs.bytes' && method === 'readBytes') {
    derivedArgs[1] = derived;
  } else if (service === 'dsh.llm' && method === 'resolveModelInfo') {
    derivedArgs[2] = derived;
  } else if (service === 'dsh.fs' || service === 'dsh.fs.mutations') {
    if (method === 'resolve') derivedArgs[1] = { ...args[1], signal: derived };
    if (method === 'stat' || method === 'readText' || method === 'listDir') derivedArgs[1] = derived;
    if (method === 'lstat') {
      // Keep the caller's remote exec.signal out of nested options too: encoding
      // it inside a tool callback scope would make callback teardown abort and
      // release a signal owned by B after per-exec cleanup already released it.
      derivedArgs[1] = { ...(args[1] ?? {}), signal: derived };
      derivedArgs[2] = derived;
    }
    if (method === 'writeText' || method === 'editText' || method === 'patchText' || method === 'moveFile') derivedArgs[3] = derived;
    if (method === 'deleteFile') derivedArgs[2] = derived;
  } else if (service === 'dsh.terminals' && method === 'spawn') {
    derivedArgs[2] = derived;
  } else if (service === 'dsh.workingDirectory' && method === 'ensure') {
    derivedArgs[1] = derived;
  } else if (service === 'dsh.schedule' && (method === 'create' || method === 'edit')) {
    derivedArgs[2] = derived;
  } else if (service === 'dsh.userQuestions' && (method === 'ask' || method === 'askTimed')) {
    derivedArgs[0] = { ...args[0], signal: derived };
  } else if (service === 'dsh.skills') {
    const index = method === 'get' ? 1 : 0;
    derivedArgs[index] = { ...(args[index] ?? {}), signal: derived };
  }
  return { args: derivedArgs, derived, controller, parent };
}

async function loadNativeProvider(dshRoot) {
  if (typeof dshRoot !== 'string' || dshRoot.length === 0) {
    throw invalidRequest('testNativeProvider requires dshRoot');
  }
  const require = createRequire(resolve(dshRoot, 'package.json'));
  const module = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-fs-local')).href);
  return module.default;
}

async function loadScopeFacade(dshRoot) {
  try {
    const require = createRequire(resolve(dshRoot, 'package.json'));
    const module = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-scope')).href);
    return typeof module.scopeTarget === 'function' ? module : undefined;
  } catch {
    return undefined;
  }
}

async function loadDomainErrorRestorer(dshRoot) {
  const require = createRequire(resolve(dshRoot, 'package.json'));
  const loadClass = async (packageName, exportName) => {
    try {
      const module = await import(pathToFileURL(require.resolve(packageName)).href);
      const constructor = module[exportName];
      return typeof constructor === 'function' ? constructor : undefined;
    } catch {
      // Domain-class restoration is optional per package: a profile that only
      // exposes some DSH packages must still start and carry protocol errors.
      return undefined;
    }
  };
  const [FsError, ScheduleInputError, WebError, TerminalError, HarnessError, UserQuestionError, SkillError, AttachmentError] = await Promise.all([
    loadClass('@deepseek-ai/dsh-fs', 'FsError'),
    loadClass('@deepseek-ai/dsh-schedule', 'ScheduleInputError'),
    loadClass('@deepseek-ai/dsh-web', 'WebError'),
    loadClass('@deepseek-ai/dsh-terminal', 'TerminalError'),
    loadClass('@deepseek-ai/dsh-error', 'HarnessError'),
    loadClass('@deepseek-ai/dsh-user-questions', 'UserQuestionError'),
    loadClass('@deepseek-ai/dsh-skill', 'SkillError'),
    loadClass('@deepseek-ai/dsh-attachment', 'AttachmentError'),
  ]);
  const constructors = new Map();
  if (FsError) constructors.set('FsError', (message, code) => new FsError(message, code));
  if (ScheduleInputError) {
    constructors.set('ScheduleInputError', (message, code) => new ScheduleInputError(code, message));
  }
  if (WebError) constructors.set('WebError', (message, code) => new WebError(message, code));
  if (TerminalError) constructors.set('TerminalError', (message, code) => new TerminalError(message, code));
  if (HarnessError) constructors.set('HarnessError', (message, code) => new HarnessError(message, code));
  if (UserQuestionError) {
    constructors.set('UserQuestionError', (message, code) => new UserQuestionError(message, code));
  }
  if (SkillError) constructors.set('SkillError', (message, code) => new SkillError(message, code));
  if (AttachmentError) constructors.set('AttachmentError', (message, code) => new AttachmentError(message, code));

  return error => {
    if (error?.code !== 'internal' || typeof error.domainCode !== 'string'
      || error.domainCode.length === 0 || error.domainCode.length > 256
      || PROTOCOL_CODES.has(error.domainCode) || typeof error.domainName !== 'string') {
      return error;
    }
    const restore = constructors.get(error.domainName);
    if (!restore) return error;
    try {
      const message = typeof error.message === 'string' ? error.message : String(error.message ?? '');
      const restored = restore(message, error.domainCode);
      if (typeof error.stack === 'string' && error.stack.length > 0) {
        restored.stack = typeof restored.stack === 'string'
          ? `${restored.stack}\n--- remote protocol error ---\n${error.stack}`
          : error.stack;
      }
      return restored;
    } catch {
      return error;
    }
  };
}

// Named handle methods carry the continuation path into preserveUndefinedMethods;
// a bare callback reference would invoke with method=null and lose undefined.
class FsIntentContinuation {
  constructor(next) {
    this._next = next;
  }
  writeIntent(...args) {
    return Reflect.apply(this._next, undefined, args);
  }
  editIntent(...args) {
    return Reflect.apply(this._next, undefined, args);
  }
  deleteIntent(...args) {
    return Reflect.apply(this._next, undefined, args);
  }
}

export async function createServiceMirror({
  ctx,
  handlers = new Map(),
  connection,
  dshRoot,
  testNativeProvider,
}) {
  if (!ctx?.reflect || typeof ctx.provide !== 'function') {
    throw new TypeError('createServiceMirror requires a native Cordis context');
  }
  if (!(handlers instanceof Map)) throw new TypeError('handlers must be a Map');
  if (testNativeProvider !== undefined && testNativeProvider !== 'fs-local') {
    throw invalidRequest(`unsupported test native provider: ${testNativeProvider}`);
  }

  const remoteProxies = new Map();
  const operationHandles = new Set();
  const settledOperationReleases = new Set();
  const nativeRegistrations = new Set();
  // Without a dsh.tools.result bridge (PR09) the registration-time execute
  // wrapper owns ToolExecution cleanup for every mirrored tool. replace()
  // refreshes this whenever the mounted service set changes.
  let bridgesToolResult = false;
  const liveStreams = new Map();
  const liveLocalStreams = new Set();
  const sessionSnapshots = new Map();
  const projectionRegistrations = new Map();
  const retiredProjectionReady = new Map();
  const callerRegistrations = new Map();
  const allCallerRegistrations = new Set();
  const codecs = new Map();
  const calls = new Map();
  const decodeError = await loadDomainErrorRestorer(dshRoot);
  const scopeFacade = await loadScopeFacade(dshRoot);
  const { symbols } = createRequire(resolve(dshRoot, 'package.json'))('@deepseek-ai/cordis');
  const nativeEventsService = ctx.events;
  const nativeEmit = nativeEventsService.emit;
  const nativeWaterfall = nativeEventsService.waterfall;

  function nativeAgentPresetsService() {
    const target = ctx.reflect.get('agentPresets');
    const raw = ctx.reflect._getImpl('agentPresets')?.value;
    if (!target || target[REMOTE_PROXY] || raw?.[REMOTE_PROXY]
      || typeof raw?.composedPreset !== 'function') {
      return undefined;
    }
    return raw;
  }
  const unwrapTraceable = value => {
    let current = value;
    while (current?.[symbols.original]) current = current[symbols.original];
    return current;
  };
  const scheduleContextReference = createScheduleContextReferencePolicy({
    getNativeAgentPresets: nativeAgentPresetsService,
    getLiveAgent: sessionId => ctx.reflect.get('agents')?.get(sessionId),
    unwrap: unwrapTraceable,
  });
  let endpoint;
  let listenerDisposer;
  let preStepListenerDisposer;
  let toolsResultListenerDisposer;
  let observedListenerDisposer;
  let lastReleaseFailure;
  let closed = false;
  let closePromise;
  let flushed = false;
  let dirty = false;
  let scheduled = false;
  let reporting;
  let lastReported;
  let lastReportError;
  let controllerFiber;
  let controllerState = testNativeProvider ? 'unmounted' : 'disabled';
  let nativeProviderPlugin;

  function install(address, handler) {
    if (handlers.has(address)) throw new Error(`duplicate mirror handler: ${address}`);
    handlers.set(address, handler);
  }

  function authorizedFsEventsProxy() {
    const current = remoteProxies.get('fs');
    if (!current?.proxy?.[REMOTE_PROXY]
      || !current.descriptors.some(item => item.service === 'dsh.fs.events')) {
      return undefined;
    }
    return current.proxy;
  }

  // Tool-fs dispatches ctx.emit/ctx.waterfall itself. Forward only the four fs
  // operations to the authorized remote proxy; never also run local dispatch.
  function wrappedFsEmit(...args) {
    if (args[0] === 'fs/observed') {
      const remote = authorizedFsEventsProxy();
      if (remote) return Reflect.apply(remote.observed, remote, [args[1], args[2], args[3]]);
    }
    return Reflect.apply(nativeEmit, nativeEventsService, args);
  }

  function wrappedFsWaterfall(...args) {
    const method = Object.hasOwn(FS_INTENT_METHODS, args[0]) ? FS_INTENT_METHODS[args[0]] : undefined;
    if (method) {
      const remote = authorizedFsEventsProxy();
      if (remote) {
        return Promise.resolve(Reflect.apply(remote[method], remote, [args[1], args[2], args[3]]));
      }
    }
    return Reflect.apply(nativeWaterfall, nativeEventsService, args);
  }

  const previousOwnEmit = Object.getOwnPropertyDescriptor(ctx, 'emit');
  const previousOwnWaterfall = Object.getOwnPropertyDescriptor(ctx, 'waterfall');
  Object.defineProperty(ctx, 'emit', { configurable: true, writable: true, value: wrappedFsEmit });
  Object.defineProperty(ctx, 'waterfall', { configurable: true, writable: true, value: wrappedFsWaterfall });

  function restoreFsEventSeam() {
    if (Object.getOwnPropertyDescriptor(ctx, 'emit')?.value === wrappedFsEmit) {
      if (previousOwnEmit) Object.defineProperty(ctx, 'emit', previousOwnEmit);
      else delete ctx.emit;
    }
    if (Object.getOwnPropertyDescriptor(ctx, 'waterfall')?.value === wrappedFsWaterfall) {
      if (previousOwnWaterfall) Object.defineProperty(ctx, 'waterfall', previousOwnWaterfall);
      else delete ctx.waterfall;
    }
  }

  async function runFsIntent(method, args, codec) {
    const eventName = method === 'writeIntent' ? 'fs/write-intent'
      : method === 'editIntent' ? 'fs/edit-intent' : 'fs/delete-intent';
    const continuation = args[2];
    const next = (...nextArgs) => Reflect.apply(continuation[method], continuation, nextArgs);
    let outcome;
    let failure;
    let failed = false;
    try {
      outcome = await Reflect.apply(nativeWaterfall, nativeEventsService, [eventName, args[0], args[1], next]);
    } catch (error) {
      failed = true;
      failure = error;
    }
    try {
      await codec.releaseReference(continuation, { includeCallbacks: true });
    } catch (error) {
      lastReleaseFailure = {
        code: error?.code ?? null,
        message: String(error?.message ?? error),
      };
    }
    if (failed) throw failure;
    return outcome;
  }

  function nativeTarget(spec) {
    const target = ctx.reflect.get(spec.property);
    if (!target) return undefined;
    const raw = ctx.reflect._getImpl(spec.property)?.value;
    if (target[REMOTE_PROXY] || raw?.[REMOTE_PROXY]) return undefined;
    return target;
  }

  function nativeSnapshot() {
    const services = [];
    for (const [service, spec] of Object.entries(SERVICE_SPECS)) {
      if (!Object.hasOwn(ctx.reflect.props, spec.property)) continue;
      const target = nativeTarget(spec);
      if (!target) continue;
      if (nativeSurfaceReady(service, spec, target)) {
        services.push(descriptor(service));
      }
    }
    return services;
  }

  function codecFor(service, method, sync) {
    const sharesToolsCodec = ((service === 'dsh.tools.result' || service === 'dsh.agent.preStep')
      && method === 'subscribe') || service === 'dsh.fs.events';
    const address = sharesToolsCodec
      ? 'dsh.tools.register'
      : service === 'dsh.fs.stream' ? 'dsh.fs.stream.streamText' : `${service}.${method}`;
    const [baseService, baseMethod] = sharesToolsCodec
      ? ['dsh.tools', 'register']
      : [service, method];
    let codec = codecs.get(address);
    if (!codec) {
      codec = createValueCodec(endpoint, {
        decodeError,
        isSync(path, value) {
          if (service === 'dsh.terminals') {
            const nested = (path[0] === service && path[1] === method ? path.slice(2) : path)
              .filter(segment => segment !== 'args' && !Number.isInteger(segment));
            if (['done', 'then', 'catch', 'finally'].includes(nested[0])) return false;
            return sync;
          }
          if (typeof path[0] === 'string' && path[0].startsWith('dsh.')) {
            return valueSync(path, value);
          }
          if (path[0] === 'args' && path.length === 2 && typeof value === 'function') {
            return false;
          }
          return valueSync([baseService, baseMethod, ...path], value);
        },
        requestTimeoutMs: address === 'dsh.web.registerFetchProvider' ? 65_000
          : address === 'dsh.tools.register' || address.startsWith('dsh.terminals.') ? 305_000 : 30_000,
        cleanupSignals: true,
        operationHandles: address === 'dsh.terminals.startSend',
        preserveUndefined: baseService === 'dsh.fs' || baseService === 'dsh.fs.mutations'
          || baseService === 'dsh.fs.stream'
          || baseService === 'dsh.skills.provider' || baseService === 'dsh.skills'
          || baseService === 'dsh.workingDirectory'
          || (baseService === 'dsh.tools.lookup' && baseMethod === 'get'),
        callbackScopeKey: (_tag, args) => {
          const dispatch = args?.[2];
          return dispatch && typeof dispatch === 'object'
            && typeof dispatch.preStepScopeKey === 'string'
            && dispatch.preStepScopeKey.length > 0
            ? dispatch.preStepScopeKey : undefined;
        },
        isMethodSync: baseService === 'dsh.tools' && baseMethod === 'register'
          ? (method, tag, localValue, args, argRefs) => {
            if (method !== null) {
              if (method === 'session.append' || method.endsWith('.session.append')
                || method === 'session.eventAt' || method.endsWith('.session.eventAt')
                || method === 'session.requestHeader' || method.endsWith('.session.requestHeader')) return true;
              if (method === 'signal.throwIfAborted' || method.endsWith('.signal.throwIfAborted')) return true;
            }
            return scheduleContextReference.methodSync(method, tag, localValue, args, argRefs);
          }
          : service === 'dsh.sessionProjections'
            ? name => name === null ? undefined : name === 'parse'
            : service === 'dsh.skills.provider'
              ? name => name === 'list' || name === 'get' ? false : undefined : undefined,
        ...(service === 'dsh.skills.provider'
          ? {
            cleanupHandleMethods: name => name === 'list' || name === 'get',
            referenceSnapshot: (path, value) => skillProviderReferenceSnapshot(path, value),
          }
          : {}),
        ...(baseService === 'dsh.tools' && baseMethod === 'register'
          ? {
            preserveUndefinedMethods: [
              ...scheduleContextReference.preserveUndefinedMethods,
              ...FS_EVENT_PRESERVE_UNDEFINED_METHODS,
            ],
            // The mounted tool owns the default wait, which need not appear
            // in the model arguments. Let its nested ask decide the deadline.
            callbackTimeoutMs: (_tag, [, exec]) =>
              isToolExecution(exec) && exec.name === 'ask_user_question' ? Infinity : undefined,
            isHandle: (_path, value) => isToolExecution(value),
            retainRemoteHandle: tag => isToolExecutionTag(tag),
            // Present keys its pending delivery by the execution object. Its
            // result listener releases this same proxy after synchronous emit.
            deferHandleRelease: tag => bridgesToolResult && isToolExecutionTag(tag),
            resolveHandleProperty: (path, property, tag) => {
              const propertyPath = [...path, property].join('.');
              if (propertyPath !== 'session.seq' && propertyPath !== 'session.surface.nodes') {
                return undefined;
              }
              const snapshots = sessionSnapshots.get(tag.token);
              const snapshot = snapshots?.at(-1);
              if (!snapshot) return undefined;
              return propertyPath === 'session.seq'
                ? { value: snapshot.seq }
                : { value: snapshot.nodes };
            },
            authorizeMethodCall: scheduleContextReference.authorizeCall,
            onMethodResult: scheduleContextReference.onMethodResult,
            referenceScopeForResult: scheduleContextReference.referenceScopeForResult,
            onReferenceRelease: scheduleContextReference.onReferenceRelease,
            referenceSnapshot: (path, value, exportReference, scopeKey) =>
              toolExecutionReferenceSnapshot(path, value, exportReference)
              ?? scheduleContextReference.referenceSnapshot(path, value, exportReference, scopeKey)
              ?? agentReferenceSnapshot(path, value),
          } : {}),
      });
      codecs.set(address, codec);
    }
    return codec;
  }

  async function cleanupDerivedSignal(codec, controller, derived) {
    if (!derived) return undefined;
    const reference = codec.encode(derived).$aiosRef;
    let cleanupFailure;
    try {
      await endpoint.request('interop.reference', 'signalAbort', { reference }, {
        timeoutMs: 10_000,
        parentRequestId: null,
      }, '1.0');
    } catch (error) {
      cleanupFailure = error;
    }
    try {
      await endpoint.request('interop.reference', 'release', { references: [reference] }, {
        timeoutMs: 10_000,
        parentRequestId: null,
      }, '1.0');
    } catch (error) {
      cleanupFailure ??= error;
    }
    controller.abort();
    return cleanupFailure;
  }

  async function withDerivedCleanup(codec, controller, derived, operation) {
    if (!derived) return operation();
    let outcome;
    let failure;
    try {
      outcome = await operation();
    } catch (error) {
      failure = error;
    }
    const cleanupFailure = await cleanupDerivedSignal(codec, controller, derived);
    if (failure && cleanupFailure) {
      throw new AggregateError([failure, cleanupFailure], 'call and derived signal cleanup failed');
    }
    if (failure) throw failure;
    if (cleanupFailure) throw cleanupFailure;
    return outcome;
  }

  function trackStartSendOperation(operation, tag, codec) {
    const record = { operation, tag, doneSettled: false, releasePromise: undefined };
    const release = () => {
      if (record.releasePromise) return record.releasePromise;
      const attempt = (async () => {
        try {
          // Callers resuming from `await operation.done` may synchronously call
          // readOutput(); defer handle release past their microtask turn.
          await new Promise(resolve => setTimeout(resolve, 0));
          const released = await codec.releaseReference(record.tag ?? record.operation);
          // The new releaseReference returns false both for a real failure and
          // for an already-withdrawn no-op; only a retained failure diagnostic
          // for this exact tag means the handle still needs another attempt.
          const failed = record.tag && codec.releaseDiagnostics().some(entry =>
            entry.tag.owner === record.tag.owner
            && entry.tag.ownerEpoch === record.tag.ownerEpoch
            && entry.tag.token === record.tag.token);
          const withdrawn = released || (record.tag && !failed);
          if (withdrawn) operationHandles.delete(record);
          return withdrawn;
        } catch {
          return false;
        }
      })();
      const tracked = attempt.then(
        released => {
          if (!released) record.releasePromise = undefined;
          return released;
        },
        () => {
          record.releasePromise = undefined;
          return false;
        },
      );
      record.releasePromise = tracked;
      settledOperationReleases.add(tracked);
      tracked.then(() => settledOperationReleases.delete(tracked));
      return tracked;
    };
    record.release = release;
    operationHandles.add(record);
    let done;
    try {
      done = operation.done;
    } catch {
      record.doneSettled = true;
      void release();
      return;
    }
    Promise.resolve(done).then(
      () => {
        record.doneSettled = true;
        return release();
      },
      () => {
        record.doneSettled = true;
        return release();
      },
    ).catch(() => {});
  }

  async function drainReleases() {
    await Promise.resolve();
    for (;;) {
      const active = [...settledOperationReleases];
      if (active.length === 0) break;
      await Promise.allSettled(active);
    }
    // Retry settled operation records before the generic codec drain. This
    // lets their owner tracking observe the confirmed release before the codec
    // forgets the remote handle. Failed records remain available to both paths.
    const settledRetries = [...operationHandles]
      .filter(record => record.doneSettled)
      .map(record => record.release());
    if (settledRetries.length > 0) await Promise.allSettled(settledRetries);
    for (const codec of new Set(codecs.values())) await codec.drainReleases();
    let pendingReleases = 0;
    let failedReleases = 0;
    for (const codec of new Set(codecs.values())) {
      const stats = codec.referenceStats();
      pendingReleases += stats.pendingReleases;
      failedReleases += stats.failedReleases;
    }
    return { pendingReleases, failedReleases };
  }

  async function withdrawProxy(property, current) {
    await current.disposer();
    if (ctx.reflect._getImpl(property, false)?.value === current.proxy) {
      throw unavailable(`mirrored service ${property} is still provided after disposal`);
    }
    if (remoteProxies.get(property) === current) remoteProxies.delete(property);
  }

  function streamIdArgument(args, method) {
    if (!Array.isArray(args) || args.length !== 1 || typeof args[0] !== 'string'
      || args[0].length === 0 || args[0].length > 256) {
      throw invalidRequest(`dsh.fs.stream.${method} requires one non-empty stream id string`);
    }
    return args[0];
  }

  function validatedStreamStep(value) {
    if (value === null || typeof value !== 'object' || Array.isArray(value)
      || typeof value.done !== 'boolean'
      || (!value.done && typeof value.value !== 'string')) {
      throw invalidRequest('dsh.fs.stream pull result must be { done: boolean, value?: string }');
    }
    return value.done ? { done: true } : { done: false, value: value.value };
  }

  async function openNativeStream(target, args) {
    if (!target || typeof target.streamText !== 'function' || args.length > 2) {
      throw invalidRequest('dsh.fs.stream.streamText requires a target and optional signal');
    }
    const signal = args[1] === null ? undefined : args[1];
    if (signal !== undefined && (typeof signal !== 'object' || typeof signal.aborted !== 'boolean')) {
      throw invalidRequest('dsh.fs.stream.streamText signal must be an AbortSignal or undefined');
    }
    const iterable = await Reflect.apply(target.streamText, target, [args[0], signal]);
    if (!iterable || typeof iterable[Symbol.asyncIterator] !== 'function') {
      throw invalidRequest('native fs.streamText did not return an AsyncIterable');
    }
    const iterator = iterable[Symbol.asyncIterator]();
    if (!iterator || typeof iterator.next !== 'function') {
      throw invalidRequest('native fs.streamText AsyncIterable returned an invalid iterator');
    }
    const id = randomUUID();
    liveStreams.set(id, { iterator, closing: undefined });
    return id;
  }

  async function nextNativeStream(args, signal) {
    const id = streamIdArgument(args, 'next');
    const record = liveStreams.get(id);
    if (!record) throw invalidRequest('dsh.fs.stream.next received an unknown or closed stream id');
    const holdFile = process.env.AIOS_DSH_TEST_STREAM_NEXT_HOLD;
    if (holdFile && existsSync(holdFile)) {
      unlinkSync(holdFile);
      writeFileSync(`${holdFile}.entered`, 'entered');
      while (!existsSync(`${holdFile}.release`) && !closed && !signal?.aborted) {
        await new Promise(resolve => setTimeout(resolve, 20));
      }
    }
    return validatedStreamStep(await record.iterator.next());
  }

  async function closeNativeStreamById(id) {
    const record = liveStreams.get(id);
    if (!record) return true;
    if (record.closing) return record.closing;
    const pending = (async () => {
      if (typeof record.iterator.return === 'function') {
        const result = await record.iterator.return();
        if (result === null || typeof result !== 'object' || result.done !== true) {
          throw invalidRequest('dsh.fs.stream iterator.return returned an invalid shape');
        }
      }
      if (liveStreams.get(id) === record) liveStreams.delete(id);
      return true;
    })();
    record.closing = pending;
    try {
      return await pending;
    } finally {
      if (record.closing === pending) record.closing = undefined;
    }
  }

  function closeNativeStream(args) {
    return closeNativeStreamById(streamIdArgument(args, 'close'));
  }

  function isRevokedStreamCloseError(error) {
    if (!error || typeof error !== 'object') return false;
    if (error.code === 'binding_retired') return true;
    if (error.code === 'outcome_unknown') {
      const message = String(error.message ?? '');
      return error.stage === 'transport' || error.started === null
        || /Endpoint closed|provider connection closed|provider was revoked|connection closed|transport closed/i.test(message);
    }
    if (error.code === 'dependency_unavailable') {
      if (error.started === true) return false;
      const message = String(error.message ?? '');
      const routeMounted = Boolean(remoteProxies.get('fs')?.descriptors
        ?.some(item => item.service === 'dsh.fs.stream'));
      return !routeMounted
        || /provider .* is not connected|Provider .* is disconnected|No test route for|not assembled/i.test(message);
    }
    return false;
  }

  async function openLocalTextStream(target, signal, codec, owner = {}) {
    // ToolExecution signals are remote signals owned by B; deriving a local
    // child keeps the exec signal's identity and grant untouched while still
    // propagating its abort across open -> pulls -> close.
    const request = derivedSignal('dsh.fs.stream', 'streamText', [target, signal ?? undefined]);
    const encodedSignal = request.args[1] === undefined
      ? null
      : codec.encode(request.args[1], ['dsh.fs.stream', 'streamText', 'args', 1]);
    let id;
    try {
      const rawId = await endpoint.request('dsh.fs.stream', 'streamText', {
        args: [
          codec.encode(request.args[0], ['dsh.fs.stream', 'streamText', 'args', 0]),
          encodedSignal,
        ],
      }, { timeoutMs: 30_000, parentRequestId: null }, VERSION);
      id = codec.decode(rawId);
      if (typeof id !== 'string' || id.length === 0 || id.length > 256) {
        throw invalidRequest('dsh.fs.stream.streamText returned an invalid stream id');
      }
    } catch (error) {
      const openFailure = decodeError(error);
      const signalFailure = await cleanupDerivedSignal(codec, request.controller, request.derived);
      if (signalFailure) {
        throw new AggregateError([openFailure, signalFailure], 'stream open and derived signal cleanup failed');
      }
      throw openFailure;
    }

    // 'open' means B's close has not been confirmed. Only a decoded `true` from
    // B transitions to 'closed'; revoked routes/epochs transition to 'revoked'
    // and clean local state without claiming remote close succeeded.
    let remoteState = 'open';
    let signalCleaned = !request.derived;
    const liveRecord = {
      inflight: undefined,
      cleanup: undefined,
      proxy: owner.proxy,
      callerCtx: owner.callerCtx,
      callerFiber: owner.callerCtx?.fiber,
    };
    const cleanup = () => {
      if (remoteState !== 'open' && signalCleaned) {
        liveLocalStreams.delete(liveRecord);
        return Promise.resolve();
      }
      if (liveRecord.inflight) return liveRecord.inflight;
      const pending = (async () => {
        const failures = [];
        if (remoteState === 'open') {
          const address = 'dsh.fs.stream.close';
          calls.set(address, (calls.get(address) ?? 0) + 1);
          try {
            const rawClosed = await endpoint.request('dsh.fs.stream', 'close', { args: [id] }, {
              timeoutMs: 30_000,
              parentRequestId: null,
            }, VERSION);
            if (codec.decode(rawClosed) !== true) {
              throw invalidRequest('dsh.fs.stream.close returned an invalid result');
            }
            remoteState = 'closed';
          } catch (error) {
            const closeFailure = decodeError(error);
            if (isRevokedStreamCloseError(closeFailure)) remoteState = 'revoked';
            else failures.push(closeFailure);
          }
        }
        if (!signalCleaned) {
          const signalFailure = await cleanupDerivedSignal(codec, request.controller, request.derived);
          if (!signalFailure || signalFailure?.code === 'binding_retired') signalCleaned = true;
          else failures.push(signalFailure);
        }
        if (remoteState !== 'open' && signalCleaned) liveLocalStreams.delete(liveRecord);
        if (failures.length === 1) throw failures[0];
        if (failures.length > 1) throw new AggregateError(failures, 'stream close and signal cleanup failed');
      })();
      liveRecord.inflight = pending;
      return pending.finally(() => {
        if (liveRecord.inflight === pending) liveRecord.inflight = undefined;
      });
    };
    liveRecord.cleanup = cleanup;
    liveLocalStreams.add(liveRecord);

    const inner = (async function* chunks() {
      while (true) {
        const address = 'dsh.fs.stream.next';
        calls.set(address, (calls.get(address) ?? 0) + 1);
        let rawStep;
        try {
          rawStep = await endpoint.request('dsh.fs.stream', 'next', { args: [id] }, {
            timeoutMs: 30_000,
            parentRequestId: null,
          }, VERSION);
        } catch (error) {
          throw decodeError(error);
        }
        const step = validatedStreamStep(codec.decode(rawStep));
        if (step.done) return;
        yield step.value;
      }
    })();

    // Async generator finally blocks do not run on return() before first next().
    // Wrap the generator so return()/throw() always run cleanup directly while
    // preserving native return values, throw values, and original errors.
    const wrapper = {
      [Symbol.asyncIterator]() {
        return wrapper;
      },
      async next(...args) {
        let result;
        try {
          result = await inner.next(...args);
        } catch (error) {
          let closeFailure;
          try {
            await cleanup();
          } catch (closeError) {
            closeFailure = closeError;
          }
          if (closeFailure) {
            throw new AggregateError([error, closeFailure], 'stream iteration and close failed');
          }
          throw error;
        }
        if (result.done) await cleanup();
        return result;
      },
      async return(value) {
        let innerResult;
        let innerFailure;
        try {
          innerResult = await inner.return(value);
        } catch (error) {
          innerFailure = error;
        }
        let closeFailure;
        try {
          await cleanup();
        } catch (error) {
          closeFailure = error;
        }
        if (innerFailure && closeFailure) {
          throw new AggregateError([innerFailure, closeFailure], 'stream return and close failed');
        }
        if (innerFailure) throw innerFailure;
        if (closeFailure) throw closeFailure;
        return innerResult ?? { value, done: true };
      },
      async throw(error) {
        let step;
        let innerFailed = true;
        let thrownValue = error;
        try {
          step = await inner.throw(error);
          innerFailed = false;
        } catch (caught) {
          thrownValue = caught;
        }
        let closeFailure;
        try {
          await cleanup();
        } catch (closeError) {
          closeFailure = closeError;
        }
        if (innerFailed) {
          if (closeFailure) {
            throw new AggregateError([thrownValue, closeFailure], 'stream throw and close failed');
          }
          throw thrownValue;
        }
        if (closeFailure) throw closeFailure;
        return step;
      },
    };
    return wrapper;
  }

  async function cleanupMatchingLocalStreams(predicate) {
    const failures = [];
    for (const record of [...liveLocalStreams]) {
      if (!predicate(record)) continue;
      try {
        await record.cleanup();
      } catch (error) {
        failures.push(error);
      }
    }
    return failures;
  }

  function dropEmptyCallerRegistration(registrations) {
    if (registrations.size > 0) return;
    for (const [key, value] of callerRegistrations) {
      if (value === registrations) callerRegistrations.delete(key);
    }
  }

  function rememberRetiredProjection(token, ready) {
    retiredProjectionReady.delete(token);
    retiredProjectionReady.set(token, ready);
    while (retiredProjectionReady.size > RETIRED_PROJECTION_READY_LIMIT) {
      const oldest = retiredProjectionReady.keys().next().value;
      retiredProjectionReady.delete(oldest);
    }
  }

  function registerProjection(disposer, callbacks = [], codec) {
    if (typeof disposer !== 'function' || typeof disposer.then !== 'function') {
      throw invalidRequest('sessionProjections.register did not return its native thenable disposer');
    }
    const token = randomUUID();
    const ready = Promise.resolve(disposer);
    ready.catch(() => {});
    projectionRegistrations.set(token, {
      ready,
      readyRequested: false,
      disposer: () => {
        const failFile = process.env.AIOS_DSH_TEST_DISPOSE_ERROR;
        if (failFile && existsSync(failFile)) {
          unlinkSync(failFile);
          throw new Error('injected projection disposer failure');
        }
        return disposer();
      },
      callbacks,
      codec,
      final: false,
      inflight: undefined,
      error: undefined,
    });
    return token;
  }

  function projectionRegistration(token) {
    if (typeof token !== 'string' || token.length === 0) {
      throw invalidRequest('projection registration token must be a non-empty string');
    }
    return projectionRegistrations.get(token);
  }

  async function disposeProjection(token, final = false) {
    const record = projectionRegistration(token);
    // Native disposers are idempotent. A token already released by this
    // process therefore completes without recreating the registration.
    if (!record) {
      if (final) retiredProjectionReady.delete(token);
      return false;
    }
    if (final) record.final = true;
    if (record.inflight) return record.inflight;
    record.inflight = (async () => {
      try {
        await record.disposer();
        projectionRegistrations.delete(token);
        if (record.final) retiredProjectionReady.delete(token);
        else if (record.readyRequested) rememberRetiredProjection(token, record.ready);
        releaseIncomingCallbacks(record.codec, record.callbacks);
        return true;
      } catch (error) {
        if (error?.code !== 'binding_retired') throw error;
        projectionRegistrations.delete(token);
        if (record.final) retiredProjectionReady.delete(token);
        releaseIncomingCallbacks(record.codec, record.callbacks);
        return false;
      }
    })();
    const inflight = record.inflight;
    inflight.finally(() => {
      if (record.inflight === inflight) record.inflight = undefined;
    }).catch(() => {});
    return inflight;
  }

  function makeProxy(services) {
    const proxy = Object.create(null);
    Object.defineProperty(proxy, REMOTE_PROXY, { value: true });
    Object.defineProperty(proxy, 'ctx', { value: ctx, writable: true, configurable: true });
    Object.defineProperty(proxy, symbols.tracker, {
      value: { associate: SERVICE_SPECS[services[0].service].property, property: 'ctx' },
    });
    for (const { service } of services) {
      const spec = SERVICE_SPECS[service];
      for (const [method, sync] of spec.proxyMethods ?? spec.methods) {
        if (proxy[method] !== undefined) {
          throw invalidRequest(`duplicate proxied method ${method} on ${spec.property}`);
        }
        const address = `${service}.${method}`;
        const codec = codecFor(service, method, sync);
        if (service === 'dsh.fs.stream' && method === 'streamText') {
          proxy[method] = async function (...args) {
            if (closed) throw unavailable(`${address} mirror is closed`);
            calls.set(address, (calls.get(address) ?? 0) + 1);
            const callerCtx = this?.ctx ?? ctx;
            return openLocalTextStream(args[0], args[1] ?? undefined, codec, { proxy, callerCtx });
          };
        } else if (sync) {
          proxy[method] = function (...args) {
            const callerCtx = this.ctx ?? ctx;
            if (closed) throw unavailable(`${address} mirror is closed`);
            calls.set(address, (calls.get(address) ?? 0) + 1);
            const independent = CALLER_REGISTRATION_ADDRESSES.has(address)
              || address === 'dsh.schedule.deliveryLimits';
            let result;
            let encodedArgs = [];
            let localCallbacks = [];
            try {
              let values = args;
              if (address === 'dsh.web.registerFetchProvider') {
                values = args.map((value, index) => index === 0 ? plainFetchProvider(value) : value);
              } else if (address === 'dsh.sessionProjections.register') {
                values = args.map((value, index) => index === 0 ? prepareProjectionDefinition(value) : value);
              } else if (address === 'dsh.skills.provider.registerProvider'
                && typeof args[0] === 'function') {
                // Watch events fire from external async resources long after
                // list()/factory() returned; their captured ALS requestId is
                // no longer active at the host and must not be inherited.
                values = [(control) => {
                  const originalInvalidate = control.invalidate;
                  return args[0]({
                    ...control,
                    invalidate: (...callbackArgs) => endpoint.runWithoutRequestContext(
                      () => originalInvalidate(...callbackArgs),
                    ),
                  });
                }];
              }
              if (INCOMING_CALLBACK_ADDRESSES.has(address)) {
                const seenObjects = new WeakMap();
                const seenFunctions = new WeakMap();
                values = values.map(value =>
                  freshenRegistrationValue(value, seenObjects, seenFunctions));
              }
              if (address === 'dsh.tools.register' && !bridgesToolResult
                && typeof values[0]?.execute === 'function') {
                const tool = values[0];
                const registerCodec = codecFor('dsh.tools', 'register', true);
                values = [{ ...tool, execute: (...execArgs) =>
                  runToolExecuteWithRelease(
                    tool,
                    execArgs,
                    exec => registerCodec.releaseReference(exec),
                    error => {
                      lastReleaseFailure = {
                        code: error?.code ?? null,
                        message: String(error?.message ?? error),
                      };
                    },
                  )
                }];
              }
              encodedArgs = values.map((value, index) => codec.encode(value, [service, method, 'args', index]));
              if (INCOMING_CALLBACK_ADDRESSES.has(address)) {
                localCallbacks = collectOwnedCallbacks(encodedArgs, endpoint.identity.worker);
              }
              result = endpoint.requestSync(service, method, {
                args: encodedArgs,
              }, {
                timeoutMs: 30_000,
                ...(independent ? { parentRequestId: null } : {}),
              }, VERSION);
            } catch (error) {
              if (localCallbacks.length > 0) codec.releaseOwnedCallbacks(localCallbacks);
              throw decodeError(error);
            }
            let decoded = keepsFsEventUndefined(service, method)
              ? codec.decode(result, true) : codec.decode(result);
            let projectionFinalize;
            let projectionRecordDispose;
            let projectionRegistrationRecord;
            const projectionReadyReferences = new Map();
            if (address === 'dsh.sessionProjections.register') {
              const token = decoded;
              const trackReady = value => {
                const tags = [];
                if (value && typeof value === 'object') {
                  for (const item of Object.values(value)) {
                    const referenceTag = codec.referenceTagOf(item);
                    if (referenceTag?.kind === 'callback') tags.push(referenceTag);
                  }
                }
                const record = projectionRegistrationRecord;
                if (record && !record.active) {
                  return Promise.all(tags.map(async referenceTag => {
                    try {
                      await codec.releaseReference(referenceTag, { includeCallbacks: true });
                    } catch (error) {
                      lastReleaseFailure = {
                        code: error?.code ?? null,
                        message: String(error?.message ?? error),
                      };
                    }
                  })).then(() => value);
                }
                for (const referenceTag of tags) {
                  projectionReadyReferences.set(
                    `${referenceTag.owner}\0${referenceTag.ownerEpoch}\0${referenceTag.token}`,
                    referenceTag,
                  );
                }
                return value;
              };
              const request = (method, options) => {
                const requestArgs = options === undefined ? [token] : [token, options];
                return endpoint.request(service, method, { args: requestArgs }, {
                  timeoutMs: 30_000,
                  parentRequestId: null,
                }, VERSION).then(value => trackReady(codec.decode(value)), error => {
                  throw decodeError(error);
                });
              };
              const disposer = () => projectionRecordDispose
                ? projectionRecordDispose()
                : request('dispose', { final: true });
              disposer.then = (onFulfilled, onRejected) => request('ready').then(onFulfilled, onRejected);
              disposer.catch = onRejected => request('ready').catch(onRejected);
              disposer.finally = onFinally => request('ready').finally(onFinally);
              projectionFinalize = () => request('dispose', { final: true });
              decoded = disposer;
            }
            if (address === 'dsh.terminals.startSend' && decoded !== null && typeof decoded === 'object') {
              trackStartSendOperation(decoded, result?.$aiosRef, codec);
              return decoded;
            }
            if (!CALLER_REGISTRATION_ADDRESSES.has(address) || typeof decoded !== 'function') {
              return decoded;
            }
            const fiber = callerCtx.fiber;
            const fiberKey = fiber.uid;
            let registrations = callerRegistrations.get(fiberKey);
            if (!registrations) {
              registrations = new Set();
              callerRegistrations.set(fiberKey, registrations);
            }
            const tag = result?.$aiosRef;
            const record = {
              active: true,
              nativeDisposed: false,
              inflight: undefined,
              error: undefined,
            };
            projectionRegistrationRecord = record;
            const complete = () => {
              record.active = false;
              registrations.delete(record);
              allCallerRegistrations.delete(record);
              dropEmptyCallerRegistration(registrations);
            };
            projectionRecordDispose = () => record.dispose();
            record.dispose = () => {
              if (!record.active) return;
              if (record.inflight) return record.inflight;
              record.error = undefined;
              record.inflight = (async () => {
                try {
                  if (!record.nativeDisposed) {
                    try {
                      await (projectionFinalize ? projectionFinalize() : decoded());
                    } catch (error) {
                      const revoked = error?.code === 'binding_retired'
                        || error?.code === 'dependency_unavailable'
                        || (closed && error?.code === 'outcome_unknown');
                      if (!revoked) throw error;
                      // The host has already revoked this exact owner epoch, or
                      // the provider connection is gone. Do not confuse a live
                      // native disposer failure with an already withdrawn grant.
                    }
                    record.nativeDisposed = true;
                  }
                  if (localCallbacks.length > 0) codec.releaseOwnedCallbacks(localCallbacks);
                  const released = await codec.releaseReference(tag ?? decoded);
                  if (!released) {
                    // A handle-kind false is either a confirmed withdrawal
                    // (bookkeeping cleared by a successful drain) or a
                    // retained release failure; only the retained case blocks
                    // convergence. A callback-kind false is always a real
                    // continuation failure worth reporting.
                    const releaseTag = tag ?? decoded;
                    const retained = releaseTag.kind === "handle"
                      && codec.releaseDiagnostics().some(entry =>
                        entry.tag.owner === releaseTag.owner
                        && entry.tag.ownerEpoch === releaseTag.ownerEpoch
                        && entry.tag.token === releaseTag.token);
                    if (!releaseTag.kind || releaseTag.kind === "handle" ? retained : true) {
                      throw Object.assign(
                        new Error(`failed to release remote disposer reference for ${address}`),
                        { code: 'dependency_unavailable' },
                      );
                    }
                  }
                  for (const readyTag of projectionReadyReferences.values()) {
                    const readyReleased = await codec.releaseReference(readyTag, { includeCallbacks: true });
                    if (!readyReleased) {
                      // A false return either means the owner already withdrew
                      // this exact binding (bookkeeping cleared, nothing left
                      // to retry) or a retained release failure. Only the
                      // retained-failure case blocks disposal convergence.
                      const retained = codec.releaseDiagnostics().some(entry =>
                        entry.tag.owner === readyTag.owner
                        && entry.tag.ownerEpoch === readyTag.ownerEpoch
                        && entry.tag.token === readyTag.token);
                      if (retained) {
                        throw Object.assign(
                          new Error(`failed to release remote projection handle reference for ${address}`),
                          { code: 'dependency_unavailable' },
                        );
                      }
                    }
                  }
                  complete();
                } catch (error) {
                  record.error = error;
                  throw error;
                } finally {
                  record.inflight = undefined;
                }
              })();
              record.inflight.catch(() => {});
              return record.inflight;
            };
            registrations.add(record);
            allCallerRegistrations.add(record);
            const effect = callerCtx.effect(() => record.dispose, `unified-adapter-dsh.${address}`);
            return address === 'dsh.sessionProjections.register' ? decoded : effect;
          };
        } else {
          proxy[method] = async (...args) => {
            if (closed) throw unavailable(`${address} mirror is closed`);
            calls.set(address, (calls.get(address) ?? 0) + 1);
            const callArgs = service === 'dsh.fs.events' && method !== 'observed'
              && method !== 'subscribeObserved'
              ? [args[0], args[1], new FsIntentContinuation(args[2])]
              : address === 'dsh.attachments.saveImage'
                ? [saveImageInputForWire(args[0])]
                : args;
            const request = derivedSignal(service, method, callArgs);
            const payload = { args: request.args.map((value, index) => codec.encode(value, [service, method, 'args', index])) };
            const outcome = await withDerivedCleanup(codec, request.controller, request.derived, async () => {
              const timeoutMs = serviceTimeoutMs(address, request.args);
              const result = await endpoint.request(service, method, payload, { timeoutMs }, VERSION)
                .then(value => value, error => {
                  throw decodeError(error);
                });
              return keepsFsEventUndefined(service, method)
                ? codec.decode(result, true) : codec.decode(result);
            });
            if (service === 'dsh.fs.bytes' && method === 'readBytes') {
              if (typeof outcome !== 'string' || outcome.length % 4 !== 0) {
                throw invalidRequest('dsh.fs.bytes.readBytes returned invalid base64 text');
              }
              return Uint8Array.from(Buffer.from(outcome, 'base64'));
            }
            return outcome;
          };
        }
      }
    }
    if (services.some(item => item.service === 'dsh.attachments')) {
      // Static native image limits are read once per replacement, before the
      // Cordis service is published, so ctx.inject callbacks and property reads
      // both see a plain synchronous object.
      const limitsCodec = codecFor('dsh.attachments', 'imageLimits', true);
      const limitsAddress = 'dsh.attachments.imageLimits';
      calls.set(limitsAddress, (calls.get(limitsAddress) ?? 0) + 1);
      let limits;
      try {
        const rawLimits = endpoint.requestSync('dsh.attachments', 'imageLimits', { args: [] }, {
          timeoutMs: 30_000,
          parentRequestId: null,
        }, VERSION);
        limits = limitsCodec.decode(rawLimits);
      } catch (error) {
        throw decodeError(error);
      }
      if (!limits || typeof limits !== 'object' || Array.isArray(limits)
        || !Array.isArray(limits.mediaTypes)
        || typeof limits.maxImageBytes !== 'number'
        || typeof limits.maxMessageImageBytes !== 'number') {
        throw invalidRequest('dsh.attachments.imageLimits returned an invalid limits snapshot');
      }
      Object.defineProperty(proxy, 'imageLimits', {
        value: Object.freeze({ ...limits, mediaTypes: Object.freeze([...limits.mediaTypes]) }),
        enumerable: true,
      });
    }
    return proxy;
  }

  function scheduleReport() {
    dirty = true;
    if (!flushed || closed || scheduled) return;
    scheduled = true;
    queueMicrotask(() => {
      scheduled = false;
      void report().catch(() => {});
    });
  }

  async function report(force = false) {
    if (!flushed || closed) return false;
    if (reporting) return reporting;
    reporting = (async () => {
      try {
        while (dirty && flushed && !closed) {
          dirty = false;
          const services = nativeSnapshot();
          const serialized = JSON.stringify(services);
          if (!force && serialized === lastReported) continue;
          try {
            await endpoint.request('adapter.dsh.sync', 'report', {
              services,
              epoch: endpoint.identity.epoch,
            }, {
              timeoutMs: 30_000,
              parentRequestId: null,
            }, VERSION);
            lastReported = serialized;
            lastReportError = undefined;
          } catch (error) {
            dirty = true;
            lastReportError = String(error?.message ?? error);
            throw error;
          }
        }
        return true;
      } finally {
        reporting = undefined;
      }
    })();
    return reporting;
  }

  async function flush() {
    if (closed) throw unavailable('service mirror is closed');
    flushed = true;
    dirty = true;
    await report(true);
    return describe();
  }

  async function replace(payload = {}) {
    if (closed) throw unavailable('service mirror is closed');
    const descriptors = validateDescriptors(payload.services);
    bridgesToolResult = descriptors.some(item => item.service === 'dsh.tools.result');
    const desired = new Map();
    for (const item of descriptors) {
      const property = SERVICE_SPECS[item.service].property;
      const group = desired.get(property) ?? [];
      group.push(item);
      desired.set(property, group);
    }

    const failures = [];
    for (const [property, current] of [...remoteProxies]) {
      if (desired.has(property)) continue;
      failures.push(...await cleanupMatchingLocalStreams(record => record.proxy === current.proxy));
      try {
        await withdrawProxy(property, current);
      } catch (error) {
        failures.push(error);
      }
    }

    const added = [];
    for (const [property, next] of desired) {
      const current = remoteProxies.get(property);
      if (current && JSON.stringify(current.descriptors) === JSON.stringify(next)) continue;
      if (current) {
        const failureCount = failures.length;
        failures.push(...await cleanupMatchingLocalStreams(record => record.proxy === current.proxy));
        try {
          await withdrawProxy(property, current);
        } catch (error) {
          failures.push(error);
          // Keep the still-provided old proxy tracked; do not provide over it.
          continue;
        }
        if (failures.length > failureCount) continue;
      }
      try {
        const stored = ctx.reflect.get(property, false);
        if (stored !== undefined) {
          throw unavailable(`cannot mirror ${property} over an existing native service`);
        }
        const proxy = makeProxy(next);
        const disposer = ctx.provide(property, proxy);
        remoteProxies.set(property, { proxy, disposer, descriptors: next });
        added.push(property);
      } catch (error) {
        failures.push(error);
      }
    }

    if (failures.length > 0) {
      for (const property of added.reverse()) {
        const current = remoteProxies.get(property);
        if (!current) continue;
        failures.push(...await cleanupMatchingLocalStreams(record => record.proxy === current.proxy));
        try {
          await withdrawProxy(property, current);
        } catch (cleanupError) {
          failures.push(cleanupError);
        }
      }
      throw new AggregateError(
        failures,
        `failed to replace mirrored services: ${failures.map(error => error?.message ?? error).join('; ')}`,
      );
    }
    return describe();
  }

  function preStepScopeCarrier(payload) {
    const agent = payload?.agent;
    if (!scopeFacade || !agent
      || (typeof agent !== 'object' && typeof agent !== 'function')) {
      return undefined;
    }
    try {
      return scopeFacade.scopeTarget(agent, agent);
    } catch {
      return undefined;
    }
  }

  async function runPreStepListener(listener, thisArg, payload, next) {
    const sharedCodec = codecFor('dsh.agent.preStep', 'subscribe', true);
    const agentReference = payload?.agent;
    const agentTag = sharedCodec.referenceTagOf(agentReference);
    const snapshot = payload?.sessionSnapshot;
    const hasSnapshot = Boolean(agentTag && snapshot
      && typeof snapshot.seq === 'number' && Array.isArray(snapshot.nodes));
    if (hasSnapshot) {
      const snapshots = sessionSnapshots.get(agentTag.token) ?? [];
      snapshots.push(snapshot);
      sessionSnapshots.set(agentTag.token, snapshots);
    }
    const { sessionSnapshot: _sessionSnapshot, ...restPayload } = payload ?? {};
    let outcome;
    let failure;
    let failed = false;
    try {
      outcome = await Reflect.apply(listener, thisArg, [restPayload, next]);
    } catch (error) {
      failed = true;
      failure = error;
    }
    if (hasSnapshot) {
      const snapshots = sessionSnapshots.get(agentTag.token);
      const index = snapshots ? snapshots.lastIndexOf(snapshot) : -1;
      if (index >= 0) snapshots.splice(index, 1);
      if (snapshots?.length === 0) sessionSnapshots.delete(agentTag.token);
    }
    for (const reference of [next, agentTag ? agentReference : undefined]) {
      if (reference === undefined) continue;
      try {
        await sharedCodec.releaseReference(reference, { includeCallbacks: true });
      } catch (error) {
        lastReleaseFailure = {
          code: error?.code ?? null,
          message: String(error?.message ?? error),
        };
      }
    }
    if (failed) throw failure;
    return outcome;
  }

  async function disposeCaller(fiber) {
    let registrations = callerRegistrations.get(fiber);
    if (!registrations && fiber?.uid !== undefined && fiber.uid !== null) {
      registrations = callerRegistrations.get(fiber.uid);
    }
    if (!registrations && fiber) {
      registrations = callerRegistrations.get(Object.getPrototypeOf(fiber));
    }
    if (registrations) callerRegistrations.set(fiber, registrations);
    const failures = [];
    if (registrations) {
      for (const record of [...registrations].reverse()) {
        if (record.error) record.inflight = undefined;
        record.error = undefined;
        try {
          await record.dispose();
        } catch (error) {
          failures.push(error);
        }
      }
      dropEmptyCallerRegistration(registrations);
    }
    failures.push(...await cleanupMatchingLocalStreams(record => {
      if (record.callerFiber && (record.callerFiber === fiber
        || (fiber?.uid !== undefined && fiber?.uid !== null && record.callerFiber.uid === fiber.uid))) {
        return true;
      }
      return record.callerCtx === fiber || record.callerCtx?.fiber === fiber;
    }));
    if (failures.length === 0) {
      try {
        await drainMirrorReleases();
      } catch (error) {
        failures.push(error);
      }
    }
    if (failures.length) {
      throw new AggregateError(failures, `caller registration cleanup failed: ${failures.map(error => error?.message ?? error).join('; ')}`);
    }
  }

  function describe() {
    return {
      pid: process.pid,
      identity: endpoint?.identity,
      nativeServices: nativeSnapshot(),
      mirroredServices: [...remoteProxies.values()].flatMap(item => item.descriptors),
      calls: Object.fromEntries(calls),
      references: endpoint ? endpointReferenceStats(endpoint) : {
        localReferences: 0,
        remoteReferences: 0,
        localSignals: 0,
        remoteSignals: 0,
        pinnedRemoteHandles: 0,
        pendingReleases: 0,
        failedReleases: 0,
        failedAbortSignals: 0,
      },
      releaseFailures: [...new Set(codecs.values())].flatMap(codec => codec.releaseDiagnostics()),
      abortFailures: [...new Set(codecs.values())].flatMap(codec => codec.abortDiagnostics()),
      ...(lastReleaseFailure ? { lastReleaseFailure } : {}),
      callerRegistrations: allCallerRegistrations.size,
      callerRegistrationOwners: callerRegistrations.size,
      trackedOperations: operationHandles.size,
      liveStreams: liveStreams.size,
      liveLocalStreams: liveLocalStreams.size,
      nativeRegistrations: nativeRegistrations.size + projectionRegistrations.size,
      retiredProjectionReady: retiredProjectionReady.size,
      flushed,
      dirty,
      visibleTools: (() => {
        try {
          return ctx.reflect.get('tools')?.getAll?.().map(tool => tool.name).sort() ?? [];
        } catch (error) {
          return { error: String(error?.message ?? error) };
        }
      })(),
      plugins: [...ctx.registry.values()].flatMap(runtime => [...runtime.fibers].map(fiber => ({
        name: fiber.name,
        state: fiber.state,
        ...(fiber._error ? { error: String(fiber._error.message ?? fiber._error) } : {}),
      }))),
      ...(lastReportError ? { lastReportError } : {}),
      controller: {
        type: testNativeProvider ?? null,
        state: controllerState,
        fiberState: controllerFiber?.state ?? null,
      },
    };
  }

  async function mountNative(payload = {}) {
    if (!testNativeProvider) throw invalidRequest('test native provider is not configured');
    if (controllerFiber) throw invalidRequest('test native provider is already mounted');
    nativeProviderPlugin ??= await loadNativeProvider(dshRoot);
    controllerState = 'mounting';
    const fiber = ctx.plugin(nativeProviderPlugin, { cwd: payload.cwd ?? process.cwd() });
    controllerFiber = fiber;
    try {
      await fiber;
      controllerState = 'mounted';
      return describe();
    } catch (error) {
      controllerState = 'failed';
      throw error;
    }
  }

  async function unmountNative() {
    if (!testNativeProvider) throw invalidRequest('test native provider is not configured');
    if (!controllerFiber) throw invalidRequest('test native provider is not mounted');
    controllerState = 'disposing';
    try {
      await controllerFiber.dispose();
      controllerFiber = undefined;
      controllerState = 'unmounted';
      return describe();
    } catch (error) {
      controllerState = 'failed';
      throw error;
    }
  }

  for (const [service, spec] of Object.entries(SERVICE_SPECS)) {
    for (const [method, sync] of spec.methods) {
      const address = `${service}.${method}`;
      install(address, (payload, requestContext) => {
        if (closed) throw unavailable(`${address} mirror is closed`);
        if (requestContext.version !== VERSION) {
          throw invalidRequest(`unsupported ${service} contract version`);
        }
        if (requestContext.sync !== sync) {
          throw invalidRequest(`${address} used the wrong transport channel`);
        }
        if (!payload || !Array.isArray(payload.args)) {
          throw invalidRequest(`${address} requires an args array`);
        }
        if (service === 'dsh.fs.stream' && method === 'close') {
          // Close owns only the stored iterator: native fs may already be
          // unloaded or its provider gone, and must never be required or opened.
          const closeCodec = codecFor(service, method, sync);
          const closeArgs = payload.args.map(value => closeCodec.decode(value));
          calls.set(address, (calls.get(address) ?? 0) + 1);
          return Promise.resolve()
            .then(() => closeNativeStream(closeArgs))
            .then(value => closeCodec.encode(value));
        }
        const target = nativeTarget(spec);
        if (!target) throw unavailable(`native ${spec.property} is unavailable`);
        const codec = codecFor(service, method, sync);
        const incomingCallbacks = INCOMING_CALLBACK_ADDRESSES.has(address)
          ? collectIncomingCallbacks(payload.args, endpoint.identity.worker)
          : [];
        let args;
        try {
          args = payload.args.map(value => codec.decode(value));
          if (address === 'dsh.agent.preStep.subscribe' && typeof args[0] !== 'function') {
            throw invalidRequest('dsh.agent.preStep.subscribe requires a listener function');
          }
          if (service === 'dsh.fs' && args[1] === null
            && (method === 'resolve' || method === 'stat' || method === 'readText' || method === 'listDir')) {
            // Optional JS parameters cross JSON/codec null for undefined; native
            // fs backends pass signal straight to node:fs which rejects null.
            args[1] = undefined;
          }
          if (service === 'dsh.fs' && method === 'lstat') {
            if (args[1] === null) args[1] = undefined;
            if (args[2] === null) args[2] = undefined;
          }
          if (service === 'dsh.fs.mutations' && (method === 'writeText' || method === 'editText' || method === 'patchText')) {
            for (const index of [2, 3, 4]) if (args[index] === null) args[index] = undefined;
          }
          if (service === 'dsh.fs.mutations' && method === 'deleteFile') {
            for (const index of [1, 2, 3]) if (args[index] === null) args[index] = undefined;
          }
          if (service === 'dsh.fs.mutations' && method === 'moveFile') {
            if (args[2] === null) args[2] = {};
            for (const index of [3, 4]) if (args[index] === null) args[index] = undefined;
          }
          if (service === 'dsh.fs.bytes' && method === 'readBytes') {
            if (args[1] === null) args[1] = undefined;
            if (!Number.isSafeInteger(args[2]) || args[2] < 1) {
              throw invalidRequest('dsh.fs.bytes.readBytes maxBytes must be a positive safe integer');
            }
          }
          if (service === 'dsh.llm' && method === 'resolveModelInfo') {
            if (args[2] === null) args[2] = undefined;
            if (typeof args[0] !== 'string' || args[0].length === 0
              || typeof args[1] !== 'string' || args[1].length === 0) {
              throw invalidRequest('dsh.llm.resolveModelInfo requires non-empty provider and model strings');
            }
          }
          if (address === 'dsh.attachments.saveImage') {
            const input = args[0];
            if (!input || typeof input !== 'object' || Array.isArray(input)
              || typeof input.data !== 'string' || input.data.length === 0
              || input.data.length % 4 !== 0) {
              throw invalidRequest('dsh.attachments.saveImage requires canonical base64 data');
            }
            const bytes = Buffer.from(input.data, 'base64');
            if (bytes.toString('base64') !== input.data) {
              throw invalidRequest('dsh.attachments.saveImage data must be canonical base64');
            }
            args[0] = { ...input, data: Uint8Array.from(bytes) };
          }
          if (address === 'dsh.tools.root.setRoot') args[0] = preserveToolIdentity(args[0]);
          calls.set(address, (calls.get(address) ?? 0) + 1);
          if (address === 'dsh.fs.readText') {
            const stopFile = process.env.AIOS_DSH_TEST_STOP_BEFORE_READ;
            if (stopFile && existsSync(stopFile)) {
              unlinkSync(stopFile);
              process.kill(process.pid, 'SIGSTOP');
            }
          }
          if (address === 'dsh.fs.lstat') {
            const stopFile = process.env.AIOS_DSH_TEST_STOP_BEFORE_LSTAT;
            if (stopFile && existsSync(stopFile)) {
              unlinkSync(stopFile);
              process.kill(process.pid, 'SIGSTOP');
            }
          }
          if (address === 'dsh.terminals.startSend') {
            const stopFile = process.env.AIOS_DSH_TEST_STOP_BEFORE_TERMINAL_SEND;
            if (stopFile && existsSync(stopFile)) {
              unlinkSync(stopFile);
              process.kill(process.pid, 'SIGSTOP');
            }
          }
          if (address === 'dsh.schedule.list') {
            const stopFile = process.env.AIOS_DSH_TEST_STOP_BEFORE_SCHEDULE_LIST;
            if (stopFile && existsSync(stopFile)) {
              unlinkSync(stopFile);
              process.kill(process.pid, 'SIGSTOP');
            }
          }
          if (service === 'dsh.sessionProjections' && (method === 'ready' || method === 'dispose')) {
            if (method === 'ready') {
              const record = projectionRegistration(args[0]);
              if (record) record.readyRequested = true;
              const ready = record?.ready ?? retiredProjectionReady.get(args[0]);
              if (!ready) throw invalidRequest('projection registration is already retired');
              return ready.then(handle => codec.encode(handle));
            }
            const { final } = projectionDisposeOptions(args[1]);
            return disposeProjection(args[0], final).then(value => codec.encode(value));
          }
          if (service === 'dsh.fs.events' && method !== 'observed' && method !== 'subscribeObserved'
            && (!args[2] || typeof args[2] !== 'object' || typeof args[2][method] !== 'function')) {
            throw invalidRequest(`${address} requires a continuation handle`);
          }
          if (address === 'dsh.tools.result.subscribe' && typeof args[0] !== 'function') {
            throw invalidRequest('dsh.tools.result.subscribe requires a listener function');
          }
          if (address === 'dsh.fs.events.subscribeObserved' && typeof args[0] !== 'function') {
            throw invalidRequest('dsh.fs.events.subscribeObserved requires a listener function');
          }
          if (service === 'dsh.sessionProjections' && method === 'register') {
            const definition = args[0];
            const marker = definition && typeof definition === 'object' && !Array.isArray(definition)
              ? definition[PROJECTION_UNCHANGED_KEY] : undefined;
            if (definition && typeof definition === 'object' && !Array.isArray(definition)) {
              delete definition[PROJECTION_UNCHANGED_KEY];
              if (marker !== undefined) args[0] = wrapProjectionIdentity(definition, marker);
            }
          }
          if (address === 'dsh.skills.get') {
            const stopFile = process.env.AIOS_DSH_TEST_STOP_BEFORE_SKILL_GET;
            if (stopFile && existsSync(stopFile)) {
              unlinkSync(stopFile);
              process.kill(process.pid, 'SIGSTOP');
            }
          }
          if (service === 'dsh.fs.stream') {
            // close already returned above without nativeTarget; only open/pull
            // require a currently live native filesystem.
            const pending = method === 'streamText'
              ? openNativeStream(target, args)
              : nextNativeStream(args, requestContext.signal);
            return pending.then(value => codec.encode(value));
          }
          let result;
          if (address === 'dsh.attachments.imageLimits') {
            result = target.imageLimits;
          } else if (service === 'dsh.fs.events') {
            result = method === 'observed'
              ? Reflect.apply(nativeEmit, nativeEventsService, ['fs/observed', args[0], args[1], args[2]])
              : method === 'subscribeObserved'
                ? ctx.on('fs/observed', args[0],
                  args[1] === undefined || args[1] === null
                    ? undefined : preStepSubscribeOptions(args[1]))
                : runFsIntent(method, args, codec);
          } else if (address === 'dsh.tools.result.subscribe') {
            result = ctx.on('tools/result', args[0]);
          } else if (address === 'dsh.userQuestions.ask' || address === 'dsh.userQuestions.askTimed') {
            result = Reflect.apply(target[method], target, args);
          } else if (address === 'dsh.agent.preStep.subscribe') {
            const options = preStepSubscribeOptions(args[1]);
            result = ctx.on('agent/pre-step', function(payload, next) {
              const snapshotSource = payload.agent?.session;
              const materialized = typeof snapshotSource?.seq === 'number'
                && Array.isArray(snapshotSource?.surface?.nodes)
                ? {
                  seq: snapshotSource.seq,
                  nodes: Array.from(snapshotSource.surface.nodes),
                }
                : undefined;
              return args[0]({
                ...payload,
                ...(materialized === undefined ? {} : { sessionSnapshot: materialized }),
              }, next, {
                scopeCarrier: this !== undefined && this !== null && typeof this === 'object',
                preStepScopeKey: randomUUID(),
              });
            }, options);
          } else if (address === 'dsh.tools.lookup.get') {
            const tool = Reflect.apply(target.get, target, args);
            result = tool === undefined
              ? undefined
              : {
                ...(typeof tool?.name === 'string' ? { name: tool.name } : {}),
                ...(typeof tool?.description === 'string' ? { description: tool.description } : {}),
              };
          } else {
            result = Reflect.apply(target[method], target, args);
          }
          if (service === 'dsh.sessionProjections' && method === 'register') {
            return registerProjection(result, incomingCallbacks, codec);
          }
          if (sync) {
            if (result !== null && typeof result === 'object' && typeof result.then === 'function') {
              throw invalidRequest(`${address} returned a Promise on the sync contract`);
            }
            const outcome = address === 'dsh.tools.register' && typeof result === 'function'
              ? (...callbackArgs) => {
                const failFile = process.env.AIOS_DSH_TEST_DISPOSE_ERROR;
                if (failFile && existsSync(failFile)) {
                  unlinkSync(failFile);
                  throw new Error('injected disposer failure');
                }
                return result(...callbackArgs);
              }
              : result;
            if (CALLER_REGISTRATION_ADDRESSES.has(address) && typeof outcome === 'function') {
              let active = true;
              const tracked = (...callbackArgs) => {
                if (!active) return;
                const retire = () => {
                  active = false;
                  nativeRegistrations.delete(tracked);
                  releaseIncomingCallbacks(codec, incomingCallbacks);
                };
                let value;
                try {
                  value = outcome(...callbackArgs);
                } catch (error) {
                  if (error?.code === 'binding_retired') retire();
                  throw error;
                }
                if (value && typeof value.then === 'function') {
                  return Promise.resolve(value).then(result => {
                    retire();
                    return result;
                  }, error => {
                    if (error?.code === 'binding_retired') retire();
                    throw error;
                  });
                }
                retire();
                return value;
              };
              nativeRegistrations.add(tracked);
              return codec.encode(tracked);
            }
            if (incomingCallbacks.length > 0) releaseIncomingCallbacks(codec, incomingCallbacks);
            return keepsFsEventUndefined(service, method)
              ? codec.encode(outcome, [], false, true)
              : codec.encode(outcome);
          }
          return Promise.resolve(result).then(value => {
            if (service === 'dsh.fs.bytes' && method === 'readBytes') {
              if (!(value instanceof Uint8Array)) {
                throw invalidRequest('native fs.readBytes did not return a Uint8Array');
              }
              return codec.encode(Buffer.from(value.buffer, value.byteOffset, value.byteLength).toString('base64'));
            }
            if (address === 'dsh.terminals.kill' && process.env.AIOS_DSH_TEST_KILL_RECORD_FILE) {
              appendFileSync(
                process.env.AIOS_DSH_TEST_KILL_RECORD_FILE,
                `${JSON.stringify({
                  service: 'dsh.terminals',
                  method: 'kill',
                  pid: process.pid,
                  epoch: endpoint.identity.epoch,
                })}\n`,
              );
            }
            return keepsFsEventUndefined(service, method)
              ? codec.encode(value, [], false, true)
              : codec.encode(value);
          });
        } catch (error) {
          releaseIncomingCallbacks(codec, incomingCallbacks);
          throw error;
        }
      });
    }
  }

  install('adapter.dsh.mirror.flush', flush);
  install('adapter.dsh.mirror.replace', replace);
  async function drainMirrorReleases() {
    try {
      const stats = await drainReleases();
      return { drained: true, ...stats };
    } catch (error) {
      if (error instanceof AggregateError) throw error;
      throw new AggregateError([error], 'DSH mirror reference release drain failed');
    }
  }
  function queueListenerRelease(exec, releaseSnapshotHandles = true) {
    queueMicrotask(() => {
      try {
        const sharedCodec = codecFor('dsh.tools.result', 'subscribe', true);
        const pending = sharedCodec.releaseReference(exec, { releaseSnapshotHandles });
        pending.then(
          () => {},
          error => {
            // Codec retains the failed release record for retry; keep mirror-level
            // diagnostics explicit as well instead of swallowing the rejection.
            lastReleaseFailure = {
              code: error?.code ?? null,
              message: String(error?.message ?? error),
            };
          },
        );
      } catch (error) {
        lastReleaseFailure = {
          code: error?.code ?? null,
          message: String(error?.message ?? error),
        };
      }
    });
  }

  install('adapter.dsh.mirror.describe', describe);
  install('adapter.dsh.mirror.drainReleases', drainMirrorReleases);
  install('adapter.dsh.mirror.close', close);
  install('adapter.dsh.test.nativeProvider.mount', mountNative);
  install('adapter.dsh.test.nativeProvider.unmount', unmountNative);
  install('adapter.dsh.test.nativeProvider.describe', describe);

  const ready = Promise.withResolvers();
  toolsResultListenerDisposer = ctx.on('internal/listener', function(name, listener) {
    if (name !== 'tools/result') return undefined;
    const current = remoteProxies.get('tools');
    if (!current || current.proxy[REMOTE_PROXY] !== true
      || !current.descriptors.some(item => item.service === 'dsh.tools.result')
      || typeof current.proxy.subscribe !== 'function') {
      return undefined;
    }
    const callerContext = this?.fiber ? this : ctx;
    return current.proxy.subscribe.call({ ctx: callerContext }, function(exec, result) {
      let returned;
      try {
        returned = Reflect.apply(listener, this, [exec, result]);
      } catch (error) {
        queueListenerRelease(exec);
        throw error;
      }
      queueListenerRelease(exec);
      return returned;
    });
  });
  observedListenerDisposer = ctx.on('internal/listener', function(name, listener) {
    if (name !== 'fs/observed') return undefined;
    const remote = authorizedFsEventsProxy();
    if (!remote || typeof remote.subscribeObserved !== 'function') return undefined;
    const callerContext = this?.fiber ? this : ctx;
    return remote.subscribeObserved.call({ ctx: callerContext }, function(target, observation, actor) {
      try {
        return Reflect.apply(listener, this, [target, observation, actor]);
      } finally {
        // Execution-scoped signal is released after the synchronous listener;
        // the shared Agent handle stays owned by its native session lifecycle.
        queueListenerRelease(actor, false);
      }
    });
  });
  preStepListenerDisposer = ctx.on('internal/listener', function(name, listener, options) {
    if (name !== 'agent/pre-step') return undefined;
    const current = remoteProxies.get('agents');
    if (!current || current.proxy[REMOTE_PROXY] !== true
      || !current.descriptors.some(item => item.service === 'dsh.agent.preStep')
      || typeof current.proxy.subscribe !== 'function') {
      return undefined;
    }
    const callerContext = this?.fiber ? this : ctx;
    const subscriptionOptions = typeof options === 'object' && options !== null
      ? options
      : { prepend: options === true };
    const forwardedOptions = {
      ...(subscriptionOptions.prepend === true ? { prepend: true } : {}),
      ...(subscriptionOptions.global === true ? { global: true } : {}),
    };
    return current.proxy.subscribe.call({ ctx: callerContext }, function(payload, next, dispatch) {
      const thisArg = dispatch?.scopeCarrier === true ? preStepScopeCarrier(payload) : undefined;
      return runPreStepListener(listener, thisArg, payload, next);
    }, forwardedOptions);
  });
  listenerDisposer = ctx.on('internal/service', () => {
    // The event value can be an old or inactive implementation. Always take a
    // fresh strict snapshot instead of trusting the payload.
    scheduleReport();
  }, { global: true });
  ctx.effect(() => () => close(), 'unified-adapter-dsh.service-mirror');
  ready.resolve();
  endpoint = await connectEndpoint({
    ...connection,
    handlers,
    onClose(error) {
      closed = true;
      connection.onClose?.(error);
    },
    ready: ready.promise,
  });

  async function close() {
    if (closePromise) return closePromise;
    closed = true;
    let endpointClosed = false;
    closePromise = (async () => {
      const failures = [];
      const streamFailures = [];
      for (const record of allCallerRegistrations) {
        if (record.error) record.inflight = undefined;
        record.error = undefined;
      }
      for (const disposeListener of [listenerDisposer, toolsResultListenerDisposer, preStepListenerDisposer, observedListenerDisposer]) {
        try {
          await disposeListener?.();
        } catch (error) {
          failures.push(error);
        }
      }
      for (const failure of await cleanupMatchingLocalStreams(() => true)) {
        streamFailures.push(failure);
      }
      for (const id of [...liveStreams.keys()]) {
        try {
          await closeNativeStreamById(id);
        } catch (error) {
          streamFailures.push(error);
        }
      }
      for (const [property, current] of [...remoteProxies].reverse()) {
        try {
          await withdrawProxy(property, current);
        } catch (error) {
          failures.push(error);
        }
      }
      for (const record of [...allCallerRegistrations].reverse()) {
        try {
          await record.dispose();
        } catch (error) {
          failures.push(error);
        }
      }
      for (const token of [...projectionRegistrations.keys()]) {
        try {
          await disposeProjection(token);
        } catch (error) {
          failures.push(error);
        }
      }
      for (const dispose of [...nativeRegistrations].reverse()) {
        try {
          await dispose();
        } catch (error) {
          failures.push(error);
        }
      }
      if (controllerFiber) {
        try {
          await controllerFiber.dispose();
          controllerFiber = undefined;
          controllerState = 'unmounted';
        } catch (error) {
          failures.push(error);
        }
      }
      try {
        const operationResults = await Promise.allSettled(
          [...operationHandles].map(record => record.release()),
        );
        let drainStats;
        try {
          drainStats = await drainMirrorReleases();
        } catch (error) {
          failures.push(new AggregateError(
            [error],
            'failed to release operation handles during mirror close',
          ));
        }
        if (operationResults.some(entry => entry.status !== 'fulfilled')
          || operationHandles.size > 0
          || (drainStats && (drainStats.pendingReleases > 0 || drainStats.failedReleases > 0))) {
          failures.push(new Error(
            `failed to release operation handles during mirror close `
            + `(remaining handles: ${operationHandles.size}, `
            + `pending releases: ${drainStats?.pendingReleases ?? 'unknown'}, `
            + `failed releases: ${drainStats?.failedReleases ?? 'unknown'})`,
          ));
        }
      } catch (error) {
        failures.push(error);
      }
      // Non-stream disposers/release records need a live endpoint to retry, so
      // keep the transport open when they fail. Stream close records stay in
      // liveLocalStreams for local convergence even after endpoint.close().
      if (failures.length === 0) {
        try {
          await endpoint.close();
          endpointClosed = true;
        } catch (error) {
          failures.push(error);
        }
      }
      const allFailures = [...streamFailures, ...failures];
      if (allFailures.length) {
        throw new AggregateError(allFailures, `failed to close service mirror: ${allFailures.map(error => error?.stack ?? error).join('\n')}`);
      }
      restoreFsEventSeam();
      remoteProxies.clear();
      callerRegistrations.clear();
    })();
    try {
      await closePromise;
    } catch (error) {
      // Keep retry state instead of replaying a cached error. Once endpoint.close
      // ran, later close retries converge remaining records on binding_retired.
      closePromise = undefined;
      closed = endpointClosed;
      throw error;
    }
  }

  return { endpoint, flush, replace, describe, nativeSnapshot, disposeCaller, drainReleases, close };
}
