import { appendFileSync, existsSync, unlinkSync } from 'node:fs';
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
const SERVICE_SPECS = Object.freeze({
  'dsh.fs': {
    property: 'fs',
    methods: [['resolve', false], ['stat', false], ['readText', false], ['processPath', true]],
  },
  'dsh.tools': {
    property: 'tools',
    methods: [['register', true]],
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
  'dsh.workingDirectory': {
    property: 'workingDirectory',
    methods: [['ensure', false]],
  },
  'dsh.schedule': {
    property: 'schedule',
    methods: [['deliveryLimits', true], ['create', false], ['list', false], ['view', false], ['edit', false]],
  },
});

const CALLER_REGISTRATION_ADDRESSES = new Set([
  'dsh.tools.register',
  'dsh.tools.root.setRoot',
  'dsh.systemPrompt.section',
]);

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
  if (semantic.length === 0 && typeof value === 'function'
    && ((service === 'dsh.tools' && method === 'register')
      || (service === 'dsh.systemPrompt' && method === 'section'))) {
    return true;
  }
  if (service === 'dsh.tools' && method === 'register') return isSyncToolCallback(nested);
  return service === 'dsh.systemPrompt' && method === 'section'
    && semantic.length === 1 && semantic[0] === 'text';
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
  if (service === 'dsh.fs') {
    if (method === 'resolve') return args[1]?.signal;
    if (method === 'stat' || method === 'readText') return args[1];
  }
  if (service === 'dsh.terminals' && method === 'spawn') return args[2];
  if (service === 'dsh.workingDirectory' && method === 'ensure') return args[1];
  if (service === 'dsh.schedule' && (method === 'create' || method === 'edit')) return args[2];
  return undefined;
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
  if (service === 'dsh.fs') {
    if (method === 'resolve') derivedArgs[1] = { ...args[1], signal: derived };
    if (method === 'stat' || method === 'readText') derivedArgs[1] = derived;
  } else if (service === 'dsh.terminals' && method === 'spawn') {
    derivedArgs[2] = derived;
  } else if (service === 'dsh.workingDirectory' && method === 'ensure') {
    derivedArgs[1] = derived;
  } else if (service === 'dsh.schedule' && (method === 'create' || method === 'edit')) {
    derivedArgs[2] = derived;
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
  const [FsError, ScheduleInputError, WebError, TerminalError, HarnessError] = await Promise.all([
    loadClass('@deepseek-ai/dsh-fs', 'FsError'),
    loadClass('@deepseek-ai/dsh-schedule', 'ScheduleInputError'),
    loadClass('@deepseek-ai/dsh-web', 'WebError'),
    loadClass('@deepseek-ai/dsh-terminal', 'TerminalError'),
    loadClass('@deepseek-ai/dsh-error', 'HarnessError'),
  ]);
  const constructors = new Map();
  if (FsError) constructors.set('FsError', (message, code) => new FsError(message, code));
  if (ScheduleInputError) {
    constructors.set('ScheduleInputError', (message, code) => new ScheduleInputError(code, message));
  }
  if (WebError) constructors.set('WebError', (message, code) => new WebError(message, code));
  if (TerminalError) constructors.set('TerminalError', (message, code) => new TerminalError(message, code));
  if (HarnessError) constructors.set('HarnessError', (message, code) => new HarnessError(message, code));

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
  const callerRegistrations = new Map();
  const allCallerRegistrations = new Set();
  const codecs = new Map();
  const calls = new Map();
  const decodeError = await loadDomainErrorRestorer(dshRoot);
  const { symbols } = createRequire(resolve(dshRoot, 'package.json'))('@deepseek-ai/cordis');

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
      if (spec.methods.every(([method]) => typeof target[method] === 'function')) {
        services.push(descriptor(service));
      }
    }
    return services;
  }

  function codecFor(service, method, sync) {
    const address = `${service}.${method}`;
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
          return valueSync([service, method, ...path], value);
        },
        requestTimeoutMs: address === 'dsh.tools.register'
          || address.startsWith('dsh.terminals.') ? 305_000 : 30_000,
        cleanupSignals: true,
        operationHandles: address === 'dsh.terminals.startSend',
        ...(service === 'dsh.tools' && method === 'register'
          ? {
            preserveUndefinedMethods: scheduleContextReference.preserveUndefinedMethods,
            isHandle: (_path, value) => isToolExecution(value),
            retainRemoteHandle: tag => isToolExecutionTag(tag),
            isMethodSync: (method, tag, localValue, args, argRefs) => {
              if (method !== null) {
                if (method === 'session.append' || method.endsWith('.session.append')
                  || method === 'session.eventAt' || method.endsWith('.session.eventAt')) return true;
                if (method === 'signal.throwIfAborted' || method.endsWith('.signal.throwIfAborted')) return true;
              }
              return scheduleContextReference.methodSync(method, tag, localValue, args, argRefs);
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

  async function withDerivedCleanup(codec, controller, derived, operation) {
    if (!derived) return operation();
    const reference = codec.encode(derived).$aiosRef;
    let outcome;
    let failure;
    try {
      outcome = await operation();
    } catch (error) {
      failure = error;
    }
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
          if (released) operationHandles.delete(record);
          return released;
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
    // Codec drains release failed tags in batches first; settled record
    // reconciliation below then resolves locally without duplicate release
    // frames for tags codec drain already released.
    for (const codec of codecs.values()) await codec.drainReleases();
    const settledRetries = [...operationHandles]
      .filter(record => record.doneSettled)
      .map(record => record.release());
    if (settledRetries.length > 0) await Promise.allSettled(settledRetries);
    let pendingContinuationReleases = 0;
    let failedContinuationReleases = 0;
    for (const codec of codecs.values()) {
      const stats = codec.referenceStats();
      pendingContinuationReleases += stats.pendingContinuationReleases;
      failedContinuationReleases += stats.failedContinuationReleases;
    }
    return { pendingContinuationReleases, failedContinuationReleases };
  }

  async function withdrawProxy(property, current) {
    await current.disposer();
    if (ctx.reflect._getImpl(property, false)?.value === current.proxy) {
      throw unavailable(`mirrored service ${property} is still provided after disposal`);
    }
    if (remoteProxies.get(property) === current) remoteProxies.delete(property);
  }

  function dropEmptyCallerRegistration(registrations) {
    if (registrations.size > 0) return;
    for (const [key, value] of callerRegistrations) {
      if (value === registrations) callerRegistrations.delete(key);
    }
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
      for (const [method, sync] of spec.methods) {
        if (proxy[method] !== undefined) {
          throw invalidRequest(`duplicate proxied method ${method} on ${spec.property}`);
        }
        const address = `${service}.${method}`;
        const codec = codecFor(service, method, sync);
        if (sync) {
          proxy[method] = function (...args) {
            const callerCtx = this.ctx ?? ctx;
            if (closed) throw unavailable(`${address} mirror is closed`);
            calls.set(address, (calls.get(address) ?? 0) + 1);
            const payload = { args: args.map((value, index) => codec.encode(value, ['args', index])) };
            const independent = CALLER_REGISTRATION_ADDRESSES.has(address)
              || address === 'dsh.schedule.deliveryLimits';
            let result;
            try {
              result = endpoint.requestSync(service, method, payload, {
                timeoutMs: 30_000,
                ...(independent ? { parentRequestId: null } : {}),
              }, VERSION);
            } catch (error) {
              throw decodeError(error);
            }
            const decoded = codec.decode(result);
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
            const record = { active: true, nativeDisposed: false, inflight: undefined, error: undefined };
            const complete = () => {
              record.active = false;
              registrations.delete(record);
              allCallerRegistrations.delete(record);
              dropEmptyCallerRegistration(registrations);
            };
            record.dispose = () => {
              if (!record.active) return;
              if (record.inflight) return record.inflight;
              record.error = undefined;
              record.inflight = (async () => {
                try {
                  if (!record.nativeDisposed) {
                    try {
                      await decoded();
                    } catch (error) {
                      // A revoked owner epoch has already withdrawn the native
                      // binding; other failures leave native disposal retryable.
                      if (error?.code !== 'binding_retired') throw error;
                    }
                    record.nativeDisposed = true;
                  }
                  const released = await codec.releaseReference(tag ?? decoded);
                  if (!released) {
                    throw Object.assign(
                      new Error(`failed to release remote disposer reference for ${address}`),
                      { code: 'dependency_unavailable' },
                    );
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
            return callerCtx.effect(() => record.dispose, `unified-adapter-dsh.${address}`);
          };
        } else {
          proxy[method] = async (...args) => {
            if (closed) throw unavailable(`${address} mirror is closed`);
            calls.set(address, (calls.get(address) ?? 0) + 1);
            const request = derivedSignal(service, method, args);
            const payload = { args: request.args.map((value, index) => codec.encode(value, ['args', index])) };
            const outcome = await withDerivedCleanup(codec, request.controller, request.derived, async () => {
              const result = await endpoint.request(service, method, payload, { timeoutMs: 30_000 }, VERSION)
                .then(value => value, error => {
                  throw decodeError(error);
                });
              return codec.decode(result);
            });
            return outcome;
          };
        }
      }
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
        try {
          await withdrawProxy(property, current);
        } catch (error) {
          failures.push(error);
          // Keep the still-provided old proxy tracked; do not provide over it.
          continue;
        }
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

  async function disposeCaller(fiber) {
    let registrations = callerRegistrations.get(fiber);
    if (!registrations && fiber?.uid !== undefined && fiber.uid !== null) {
      registrations = callerRegistrations.get(fiber.uid);
    }
    if (!registrations && fiber) {
      registrations = callerRegistrations.get(Object.getPrototypeOf(fiber));
    }
    if (registrations) callerRegistrations.set(fiber, registrations);
    if (!registrations) return;
    const failures = [];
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
      },
      callerRegistrations: allCallerRegistrations.size,
      callerRegistrationOwners: callerRegistrations.size,
      trackedOperations: operationHandles.size,
      nativeRegistrations: nativeRegistrations.size,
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
        const target = nativeTarget(spec);
        if (!target) throw unavailable(`native ${spec.property} is unavailable`);
        const codec = codecFor(service, method, sync);
        const args = payload.args.map(value => codec.decode(value));
        if (address === 'dsh.tools.root.setRoot') args[0] = preserveToolIdentity(args[0]);
        calls.set(address, (calls.get(address) ?? 0) + 1);
        if (address === 'dsh.fs.readText') {
          const stopFile = process.env.AIOS_DSH_TEST_STOP_BEFORE_READ;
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
        const result = Reflect.apply(target[method], target, args);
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
          return codec.encode(outcome);
        }
        return Promise.resolve(result).then(value => {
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
          return codec.encode(value);
        });
      });
    }
  }

  install('adapter.dsh.mirror.flush', flush);
  install('adapter.dsh.mirror.replace', replace);
  install('adapter.dsh.mirror.describe', describe);
  install('adapter.dsh.mirror.close', close);
  install('adapter.dsh.test.nativeProvider.mount', mountNative);
  install('adapter.dsh.test.nativeProvider.unmount', unmountNative);
  install('adapter.dsh.test.nativeProvider.describe', describe);

  const ready = Promise.withResolvers();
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
    closePromise = (async () => {
      const failures = [];
      for (const record of allCallerRegistrations) {
        if (record.error) record.inflight = undefined;
        record.error = undefined;
      }
      try {
        await listenerDisposer?.();
      } catch (error) {
        failures.push(error);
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
        const drainStats = await drainReleases();
        if (operationResults.some(entry => entry.status !== 'fulfilled')
          || operationHandles.size > 0
          || drainStats.pendingContinuationReleases > 0
          || drainStats.failedContinuationReleases > 0) {
          failures.push(new Error(
            `failed to release operation handles during mirror close `
            + `(remaining handles: ${operationHandles.size}, `
            + `pending releases: ${drainStats.pendingContinuationReleases}, `
            + `failed releases: ${drainStats.failedContinuationReleases})`,
          ));
        }
      } catch (error) {
        failures.push(error);
      }
      if (failures.length) {
        throw new AggregateError(failures, `failed to close service mirror: ${failures.map(error => error?.stack ?? error).join('\n')}`);
      }
      callerRegistrations.clear();
      await endpoint.close();
    })();
    try {
      await closePromise;
    } catch (error) {
      // Keep failed registration records and the live endpoint so a later
      // close can perform the actual cleanup instead of replaying a cached error.
      closePromise = undefined;
      closed = false;
      throw error;
    }
  }

  return { endpoint, flush, replace, describe, nativeSnapshot, disposeCaller, drainReleases, close };
}
