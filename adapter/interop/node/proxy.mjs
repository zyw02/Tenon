import { AsyncLocalStorage } from "node:async_hooks";
import { randomUUID } from "node:crypto";
import { kEndpointState } from "./endpoint.mjs";
import { hasOwn, protocolError } from "./protocol.mjs";

const REF_KEY = "$aiosRef";
const BIGINT_KEY = "$aiosBigInt";
const UNDEFINED_KEY = "$aiosUndefined";
const SNAPSHOT_REF = Symbol("aios.snapshotReference");
const FORBIDDEN_METHOD_SEGMENTS = new Set([
  "__proto__", "prototype", "constructor", "call", "apply", "bind",
]);
const HANDLE_PATH_KEY = "$aiosPath";
const remoteHandlePaths = new WeakMap();
const REFERENCE_SERVICE = "interop.reference";
const REFERENCE_VERSION = "1.0";
const codecRegistries = new WeakMap();
const callbackScopes = new AsyncLocalStorage();

function trackCallbackSignal(tag) {
  const scope = callbackScopes.getStore();
  if (scope && (tag.kind === "signal" || scope.handles === true)) {
    scope.references.set(referenceKey(tag), tag);
  }
}

function validateHandlePath(value) {
  if (!Array.isArray(value) || value.length === 0 || value.length > 32
    || !value.every(segment => typeof segment === "string" && segment.length > 0
      && !FORBIDDEN_METHOD_SEGMENTS.has(segment))) {
    throw invalid("Malformed remote handle property path");
  }
  return value;
}

function sameSnapshot(left, right) {
  if (left === right) return true;
  if (left === null || right === null
    || typeof left !== "object" || typeof right !== "object") return false;
  if (Array.isArray(left) !== Array.isArray(right)) return false;
  if (Array.isArray(left)) {
    return left.length === right.length && left.every((item, index) => sameSnapshot(item, right[index]));
  }
  const leftKeys = Object.keys(left);
  const rightKeys = Object.keys(right);
  return leftKeys.length === rightKeys.length
    && leftKeys.every(key => hasOwn(right, key) && sameSnapshot(left[key], right[key]));
}

export function isRemoteHandle(value) {
  return remoteHandlePaths.has(value);
}

function isPlainObject(value) {
  if (value === null || typeof value !== "object") return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

function isAbortSignal(value) {
  return value !== null && typeof value === "object"
    && typeof value.aborted === "boolean"
    && typeof value.addEventListener === "function"
    && typeof value.removeEventListener === "function";
}

function invalid(message) {
  return protocolError("invalid_request", message, {
    stage: "admission",
    started: false,
  });
}

function referenceKey(tag) {
  return `${tag.owner}\0${tag.ownerEpoch}\0${tag.token}`;
}

function validateSnapshot(snapshot) {
  if (!isPlainObject(snapshot)) throw invalid("Malformed reference snapshot");
  const clone = value => {
    if (value === null || typeof value === "string" || typeof value === "boolean") return value;
    if (typeof value === "number" && Number.isFinite(value)) return value;
    if (Array.isArray(value)) return value.map(clone);
    if (!isPlainObject(value)) throw invalid("Reference snapshots must contain JSON values");
    return Object.fromEntries(Object.entries(value).map(([key, item]) => {
      if (["__proto__", "prototype", "constructor"].includes(key)) {
        throw invalid("Reference snapshot contains a forbidden path");
      }
      return [key, clone(item)];
    }));
  };
  return Object.fromEntries(Object.entries(snapshot).map(([path, entry]) => {
    if (path.length === 0 || !isPlainObject(entry)) {
      throw invalid("Malformed reference snapshot entry");
    }
    if (hasOwn(entry, "r")) {
      if (Object.keys(entry).length !== 1) {
        throw invalid("Snapshot reference entry cannot be combined with value keys");
      }
      return [path, { r: validateSnapshotReferenceTag(entry.r) }];
    }
    if ((entry.u !== true && !hasOwn(entry, "v")) || (entry.u === true && Object.keys(entry).length !== 1)
      || Object.keys(entry).some(key => !["u", "v"].includes(key))) {
      throw invalid("Malformed reference snapshot entry");
    }
    return [path, entry.u === true ? { u: true } : { v: clone(entry.v) }];
  }));
}

function validateSnapshotReferenceTag(value) {
  const tag = validateTag(value);
  if (tag.kind !== "signal" && tag.kind !== "handle") {
    throw invalid("Snapshot reference entries only allow signal or handle tags");
  }
  return tag;
}

/** Explicitly mark a nested snapshot handle/signal reference; plain data is never shape-sniffed. */
export function snapshotReference(tag) {
  return Object.freeze({ [SNAPSHOT_REF]: tag });
}

function snapshotValue(value) {
  if (!isPlainObject(value)) throw invalid("Reference snapshot projection must be a path map");
  return Object.fromEntries(Object.entries(value).map(([path, item]) => {
    if (item === undefined) return [path, { u: true }];
    if (item !== null && typeof item === "object" && hasOwn(item, SNAPSHOT_REF)) {
      if (Reflect.ownKeys(item).length !== 1) {
        throw invalid("Snapshot reference entry cannot be combined with value keys");
      }
      return [path, { r: item[SNAPSHOT_REF] }];
    }
    return [path, { v: item }];
  }));
}

function validateTag(tag) {
  if (!isPlainObject(tag) || !["callback", "handle", "promise", "signal"].includes(tag.kind)
    || typeof tag.owner !== "string" || tag.owner.length === 0
    || !Number.isSafeInteger(tag.ownerEpoch) || tag.ownerEpoch < 1
    || typeof tag.token !== "string" || tag.token.length === 0
    || typeof tag.sync !== "boolean") {
    throw invalid("Malformed $aiosRef tag");
  }
  if (hasOwn(tag, "aborted")
    && (tag.kind !== "signal" || typeof tag.aborted !== "boolean")) {
    throw invalid("Reference aborted metadata must be a boolean on signal tags only");
  }
  return Object.freeze({
    kind: tag.kind,
    owner: tag.owner,
    ownerEpoch: tag.ownerEpoch,
    token: tag.token,
    sync: tag.sync,
    ...(tag.kind === "signal" && tag.aborted === true ? { aborted: true } : {}),
    ...(tag.snapshot === undefined ? {} : { snapshot: validateSnapshot(tag.snapshot) }),
  });
}

function remoteRegistry(endpoint) {
  let registry = codecRegistries.get(endpoint);
  if (!registry) {
    registry = {
      codecs: new Set(),
      remoteTags: new WeakMap(),
      remotes: new Map(),
      remoteSignals: new Map(),
      localTags: new WeakMap(),
      localSymbolTags: new Map(),
    };
    codecRegistries.set(endpoint, registry);
  }
  return registry;
}

function installCodec(endpoint, codec) {
  const state = endpoint[kEndpointState];
  if (!state) return;
  const registry = remoteRegistry(endpoint);
  const dispatch = (payload, context) => {
    const candidates = [...registry.codecs];
    const invoke = (reference, body) => {
      const selected = candidates.find(candidate => candidate.ownsReference(reference)) ?? candidates[0];
      if (!selected) throw protocolError("binding_retired", "Reference codec is closed", {
        stage: "execution",
        started: true,
      });
      return selected.invokeLocal(body, context);
    };
    if (context.method === "release" && Array.isArray(payload?.references)) {
      const released = payload.references.map(reference => invoke(reference, { reference }));
      return { released: released.filter(item => item?.released).length };
    }
    return invoke(payload?.reference, payload);
  };
  state.handlers.set("interop.reference.invoke", dispatch);
  state.handlers.set("interop.reference.release", dispatch);
  state.handlers.set("interop.reference.signalAbort", dispatch);
  registry.codecs.add(codec);
  state.addCloseListener(() => {
    registry.codecs.delete(codec);
    codec.dispose();
  });
}

export function endpointReferenceStats(endpoint) {
  const total = {
    localReferences: 0,
    remoteReferences: 0,
    localSignals: 0,
    remoteSignals: 0,
    pinnedRemoteHandles: 0,
    pendingReleases: 0,
    failedReleases: 0,
    failedAbortSignals: 0,
  };
  const registry = codecRegistries.get(endpoint);
  if (!registry) return total;
  for (const codec of registry.codecs) {
    const stats = codec.referenceStats();
    total.localReferences += stats.localReferences;
    total.localSignals += stats.localSignals;
    total.pinnedRemoteHandles += stats.pinnedRemoteHandles;
    total.pendingReleases += stats.pendingReleases;
    total.failedReleases += stats.failedReleases;
    total.failedAbortSignals += stats.failedAbortSignals;
  }
  total.remoteReferences = registry.remotes.size;
  total.remoteSignals = registry.remoteSignals.size;
  return total;
}

export function createValueCodec(endpoint, {
  isSync = false,
  requestTimeoutMs = 30_000,
  callbackTimeoutMs,
  cleanupSignals = false,
  continuationReleaseTimeoutMs = 5_000,
  operationHandles = false,
  cleanupHandleMethods,
  preserveUndefined = false,
  preserveUndefinedMethods = [],
  referenceSnapshot,
  isMethodSync,
  authorizeMethodCall,
  onMethodResult,
  referenceScopeForResult,
  callbackScopeKey,
  onReferenceRelease,
  isHandle,
  retainRemoteHandle,
  deferHandleRelease,
  resolveHandleProperty,
  decodeError = error => error,
} = {}) {
  if (!endpoint?.identity || typeof endpoint.request !== "function"
    || typeof endpoint.requestSync !== "function") {
    throw new TypeError("endpoint must provide identity, request, and requestSync");
  }
  if (typeof isSync !== "function" && typeof isSync !== "boolean") {
    throw new TypeError("isSync must be a boolean or a (path, value) function");
  }
  if (!Number.isSafeInteger(requestTimeoutMs) || requestTimeoutMs <= 0) {
    throw new TypeError("requestTimeoutMs must be a positive safe integer");
  }
  if (callbackTimeoutMs !== undefined && typeof callbackTimeoutMs !== "function") {
    throw new TypeError("callbackTimeoutMs must be a function");
  }
  if (!Number.isSafeInteger(continuationReleaseTimeoutMs) || continuationReleaseTimeoutMs <= 0) {
    throw new TypeError("continuationReleaseTimeoutMs must be a positive safe integer");
  }
  if (typeof operationHandles !== "boolean") {
    throw new TypeError("operationHandles must be a boolean");
  }
  const handleContinuationMethods = operationHandles
    ? new Set(["done.then", "done.catch", "done.finally"])
    : new Set();
  if (referenceSnapshot !== undefined && typeof referenceSnapshot !== "function") {
    throw new TypeError("referenceSnapshot must be a function");
  }
  if (isHandle !== undefined && typeof isHandle !== "function") {
    throw new TypeError("isHandle must be a function");
  }
  if (retainRemoteHandle !== undefined && typeof retainRemoteHandle !== "function") {
    throw new TypeError("retainRemoteHandle must be a function");
  }
  if (deferHandleRelease !== undefined && typeof deferHandleRelease !== "function") {
    throw new TypeError("deferHandleRelease must be a function");
  }
  if (isMethodSync !== undefined && typeof isMethodSync !== "function") {
    throw new TypeError("isMethodSync must be a function");
  }
  if (authorizeMethodCall !== undefined && typeof authorizeMethodCall !== "function") {
    throw new TypeError("authorizeMethodCall must be a function");
  }
  if (onMethodResult !== undefined && typeof onMethodResult !== "function") {
    throw new TypeError("onMethodResult must be a function");
  }
  if (referenceScopeForResult !== undefined && typeof referenceScopeForResult !== "function") {
    throw new TypeError("referenceScopeForResult must be a function");
  }
  if (onReferenceRelease !== undefined && typeof onReferenceRelease !== "function") {
    throw new TypeError("onReferenceRelease must be a function");
  }
  if (resolveHandleProperty !== undefined && typeof resolveHandleProperty !== "function") {
    throw new TypeError("resolveHandleProperty must be a function");
  }
  if (callbackScopeKey !== undefined && typeof callbackScopeKey !== "function") {
    throw new TypeError("callbackScopeKey must be a function");
  }
  if (cleanupHandleMethods !== undefined && typeof cleanupHandleMethods !== "function") {
    throw new TypeError("cleanupHandleMethods must be a function");
  }
  if (typeof preserveUndefined !== "boolean") {
    throw new TypeError("preserveUndefined must be a boolean");
  }
  if (!Array.isArray(preserveUndefinedMethods)
    || !preserveUndefinedMethods.every(method => typeof method === "string")) {
    throw new TypeError("preserveUndefinedMethods must be an array of method names");
  }
  const preserveUndefinedMethodSet = new Set(preserveUndefinedMethods);
  const keepsUndefined = method => preserveUndefined || preserveUndefinedMethodSet.has(method);
  if (typeof decodeError !== "function") {
    throw new TypeError("decodeError must be a function");
  }
  const { worker, epoch } = endpoint.identity;
  const prefix = randomUUID();
  const syncFor = typeof isSync === "function" ? isSync : () => isSync;
  let sequence = 0;
  const {
    remoteTags, remotes, remoteSignals, localTags, localSymbolTags,
  } = remoteRegistry(endpoint);
  const locals = new Map();
  const pendingReleaseTags = new Map();
  const failedContinuationReleases = new Map();
  const inFlightReleases = new Set();
  const continuationInvocations = new Set();
  const handleDonePromises = new Map();
  const strongRemotes = new Map();
  const releaseRecords = new Map();
  const abortRecords = new Map();
  let disposed = false;

  function startAbortNotification(record) {
    if (record.inflight) return record.inflight;
    const key = referenceKey(record.tag);
    record.attempts += 1;
    const attempt = endpoint.request(REFERENCE_SERVICE, "signalAbort", { reference: record.tag }, {
      timeoutMs: 10_000,
      // Abort notifications are lifecycle cleanup and must never inherit an
      // expired/completed business request's parent id or deadline.
      parentRequestId: null,
    }, REFERENCE_VERSION).then(value => {
      record.inflight = undefined;
      record.lastError = undefined;
      if (abortRecords.get(key) === record) abortRecords.delete(key);
      return value;
    }, error => {
      record.inflight = undefined;
      // binding_retired means the remote grant is already withdrawn.
      if (error?.code === "binding_retired") {
        record.lastError = undefined;
        if (abortRecords.get(key) === record) abortRecords.delete(key);
        return { handled: "withdrawn" };
      }
      // Event listeners cannot reject into callers; retain structured failure
      // state so referenceStats and diagnostics surface it and retry can clear it.
      record.lastError = error;
      return undefined;
    });
    record.inflight = attempt;
    return attempt;
  }

  function notifyAbort(tag) {
    if (disposed) return Promise.resolve(false);
    const key = referenceKey(tag);
    let record = abortRecords.get(key);
    if (!record) {
      record = { tag, inflight: undefined, lastError: undefined, attempts: 0 };
      abortRecords.set(key, record);
    }
    return startAbortNotification(record);
  }

  function exportReference(value, kind, path = [], forceAsync = false, trackScope = true, scopeKey = undefined) {
    if (scopeKey !== undefined && (typeof scopeKey !== "string" || scopeKey.length === 0)) {
      throw invalid("Reference result scope key must be a non-empty string");
    }
    const synchronous = kind === "signal" || kind === "promise" || forceAsync
      ? false
      : Boolean(syncFor(path, value));
    const registry = typeof value === "symbol" ? localSymbolTags : localTags;
    const tagKey = `${kind}:${synchronous}:${scopeKey ?? ""}`;
    let tags = registry.get(value);
    const existing = tags?.get(tagKey);
    if (existing) {
      if (trackScope) trackCallbackSignal(existing);
      if (kind === "signal" && value.aborted) {
        const entry = locals.get(existing.token);
        if (entry && !entry.tag.aborted) {
          entry.tag = Object.freeze({ ...entry.tag, aborted: true });
          tags.set(tagKey, entry.tag);
        }
        const current = entry?.tag ?? existing;
        queueMicrotask(() => notifyAbort(current));
        return current;
      }
      return existing;
    }
    if (!tags) {
      tags = new Map();
      registry.set(value, tags);
    }
    const exportSnapshotReference = (refValue, refKind = "signal", refName = refKind) =>
      exportReference(refValue, refKind, [...path, refName], false, false);
    const projected = kind === "handle"
      ? referenceSnapshot?.(path, value, exportSnapshotReference, scopeKey)
      : undefined;
    const tag = Object.freeze({
      kind,
      owner: worker,
      ownerEpoch: epoch,
      token: `${prefix}:${++sequence}`,
      sync: synchronous,
      ...(kind === "signal" && value.aborted ? { aborted: true } : {}),
      ...(projected === undefined
        ? {}
        : { snapshot: validateSnapshot(snapshotValue(projected)) }),
    });
    const entry = { tag, value, tagKey, onAbort: undefined };
    if (trackScope) trackCallbackSignal(tag);
    locals.set(tag.token, entry);
    tags.set(tagKey, tag);
    if (kind === "signal") {
      entry.onAbort = () => {
        if (!entry.tag.aborted) {
          entry.tag = Object.freeze({ ...entry.tag, aborted: true });
          tags.set(tagKey, entry.tag);
        }
        notifyAbort(entry.tag);
      };
      if (value.aborted) queueMicrotask(entry.onAbort);
      else value.addEventListener("abort", entry.onAbort, { once: true });
    }
    return tag;
  }

  // One-shot continuation callbacks use a fresh tag per invocation so two
  // overlapping continuations can never release each other's callback.
  function exportContinuationFunction(value) {
    const tag = Object.freeze({
      kind: "callback",
      owner: worker,
      ownerEpoch: epoch,
      token: `${prefix}:${++sequence}`,
      sync: false,
    });
    locals.set(tag.token, { tag, value, onAbort: undefined });
    return tag;
  }

  function encode(value, path = [], forceAsync = false, allowUndefined = preserveUndefined, scopeKey = undefined) {
    if (value === undefined) return allowUndefined ? { [UNDEFINED_KEY]: true } : null;
    if (value === null) return null;
    const type = typeof value;
    if (type === "string" || type === "number" || type === "boolean") return value;
    if (type === "bigint") return { [BIGINT_KEY]: String(value) };
    if (type === "symbol") return { [REF_KEY]: exportReference(value, "handle", path, forceAsync) };
    if (type !== "object" && type !== "function") {
      throw invalid(`Cannot encode a ${type} value`);
    }
    const returnedTag = remoteTags.get(value);
    if (returnedTag) {
      trackCallbackSignal(returnedTag);
      const handlePath = remoteHandlePaths.get(value);
      return handlePath?.length
        ? { [REF_KEY]: returnedTag, [HANDLE_PATH_KEY]: handlePath }
        : { [REF_KEY]: returnedTag };
    }
    if (type === "function") {
      return { [REF_KEY]: exportReference(value, "callback", path, forceAsync) };
    }
    if (isAbortSignal(value)) return { [REF_KEY]: exportReference(value, "signal", path, true) };
    if (value instanceof Promise) {
      return { [REF_KEY]: exportReference(value, "promise", path, true) };
    }
    if (isHandle?.(path, value) || (!Array.isArray(value) && !isPlainObject(value))) {
      return { [REF_KEY]: exportReference(value, "handle", path, forceAsync, true, scopeKey) };
    }
    if (isPlainObject(value) && (hasOwn(value, REF_KEY) || hasOwn(value, BIGINT_KEY)
      || (allowUndefined && hasOwn(value, UNDEFINED_KEY)))) {
      return { [REF_KEY]: exportReference(value, "handle", path, forceAsync, true, scopeKey) };
    }
    if (Array.isArray(value)) {
      return value.map((item, index) => encode(item, [...path, index], forceAsync, undefined, scopeKey));
    }
    return Object.fromEntries(Object.entries(value)
      .filter(([, item]) => item !== undefined)
      .map(([key, item]) => [key, encode(item, [...path, key], forceAsync, undefined, scopeKey)]));
  }

  function localReference(tag) {
    if (tag.owner !== worker) throw invalid("Reference invocation reached the wrong owner");
    if (tag.ownerEpoch !== epoch || tag.ownerEpoch !== endpoint.identity.epoch) {
      throw protocolError("binding_retired", "Reference belongs to a retired owner epoch", {
        stage: "admission",
        started: false,
      });
    }
    const entry = locals.get(tag.token);
    if (!entry || entry.tag.kind !== tag.kind || entry.tag.sync !== tag.sync) {
      throw protocolError("binding_retired", `Unknown local reference ${tag.token}`, {
        stage: "execution",
        started: true,
      });
    }
    if (!sameSnapshot(entry.tag.snapshot, tag.snapshot)) {
      throw protocolError("permission_denied", "Reference snapshot does not match the owner identity", {
        stage: "admission",
        started: false,
      });
    }
    return entry;
  }

  function remoteSignal(tag, trackScope = true) {
    if (trackScope) trackCallbackSignal(tag);
    const key = referenceKey(tag);
    const previous = remotes.get(key)?.deref();
    if (previous) {
      if (tag.aborted && !previous.aborted) remoteSignals.get(key)?.abort();
      return previous;
    }
    const controller = new AbortController();
    remoteSignals.set(key, controller);
    remotes.set(key, new WeakRef(controller.signal));
    remoteTags.set(controller.signal, tag);
    if (tag.aborted) controller.abort();
    return controller.signal;
  }

  function isPromiseMethod(method) {
    return typeof method === "string" && /(?:^|\.)(?:then|catch|finally)$/.test(method);
  }

  function deriveArguments(args) {
    const signals = [];
    const controllers = [];
    const clones = new WeakMap();
    const visit = value => {
      if (value !== null && typeof value === "object" && isHandle?.([], value)) {
        return value;
      }
      if (value !== null && typeof value === 'object' && clones.has(value)) {
        return clones.get(value);
      }
      let signal = false;
      try {
        signal = isAbortSignal(value);
      } catch {
        return value;
      }
      if (signal) {
        const controller = new AbortController();
        const forwardAbort = () => controller.abort(value.reason);
        if (value.aborted) {
          forwardAbort();
        } else {
          value.addEventListener('abort', forwardAbort, { once: true });
          controller.signal.addEventListener('abort', () => {
            value.removeEventListener('abort', forwardAbort);
          }, { once: true });
        }
        signals.push(controller.signal);
        controllers.push(controller);
        callbackScopes.getStore()?.controllers.add(controller);
        clones.set(value, controller.signal);
        return controller.signal;
      }
      if (value === null || typeof value !== 'object') return value;
      if (Array.isArray(value)) {
        const result = [];
        clones.set(value, result);
        for (const item of value) result.push(visit(item));
        return result;
      }
      if (isPlainObject(value)) {
        const result = {};
        clones.set(value, result);
        for (const [key, item] of Object.entries(value)) result[key] = visit(item);
        return result;
      }
      const descriptor = Object.getOwnPropertyDescriptor(value, 'signal');
      if (descriptor && 'value' in descriptor) {
        const next = visit(descriptor.value);
        if (next !== descriptor.value) {
          const clone = Object.create(Object.getPrototypeOf(value), Object.getOwnPropertyDescriptors(value));
          Object.defineProperty(clone, 'signal', { ...descriptor, value: next });
          clones.set(value, clone);
          return clone;
        }
      }
      clones.set(value, value);
      return value;
    };
    return { args: visit(args), signals, controllers };
  }

  async function settleCallback(pending, scope) {
    let outcome;
    let failure;
    try {
      outcome = await pending;
    } catch (error) {
      failure = error;
    }
    const references = new Map(scope.references);
    // Drop receiver-side remote cache entries synchronously so settled calls do
    // not depend on cross-socket signalAbort/release delivery order.
    for (const reference of references.values()) {
      if (reference.owner === worker) continue;
      if (reference.kind === "signal") abortRemote({ reference });
      else remotes.delete(referenceKey(reference));
    }
    let cleanupFailure;
    for (const reference of references.values()) {
      if (reference.kind === "signal") {
        try {
          await endpoint.request(REFERENCE_SERVICE, "signalAbort", { reference }, {
            timeoutMs: 10_000,
            parentRequestId: null,
          }, REFERENCE_VERSION);
        } catch (error) {
          cleanupFailure ??= error;
        }
      }
      try {
        await endpoint.request(REFERENCE_SERVICE, "release", { references: [reference] }, {
          timeoutMs: 10_000,
          parentRequestId: null,
        }, REFERENCE_VERSION);
      } catch (error) {
        cleanupFailure ??= error;
      }
    }
    for (const controller of scope.controllers) controller.abort();
    for (const handle of scope.releaseHandles ?? []) {
      // A successful callback may hand an argument to a later synchronous
      // notification. A rejected callback never makes that handoff.
      if (!failure && !cleanupFailure && deferHandleRelease?.(remoteTags.get(handle))) continue;
      try {
        await releaseReference(handle);
      } catch {
        // The codec retains a retryable failed release record; a cleanup
        // failure must not replace an already computed callback outcome.
      }
    }
    if (failure && cleanupFailure) {
      throw new AggregateError([failure, cleanupFailure], "callback and signal cleanup failed");
    }
    if (failure) throw failure;
    if (cleanupFailure) throw cleanupFailure;
    return outcome;
  }

  function runContinuationRelease(tags) {
    const unique = new Map(tags.map(tag => [referenceKey(tag), tag]));
    if (unique.size === 0) return Promise.resolve(true);
    for (const [key, tag] of unique) pendingReleaseTags.set(key, tag);
    // Group batches by exact owner epoch so one release frame never mixes tags
    // belonging to different owners (host release routes a frame per owner).
    const groups = new Map();
    for (const [key, tag] of unique) {
      const ownerKey = `${tag.owner}\0${tag.ownerEpoch}`;
      const list = groups.get(ownerKey) ?? [];
      list.push([key, tag]);
      groups.set(ownerKey, list);
    }
    let task;
    task = Promise.all([...groups.values()].map(async entries => {
      try {
        await endpoint.request(REFERENCE_SERVICE, "release", {
          references: entries.map(([, tag]) => tag),
        }, {
          timeoutMs: continuationReleaseTimeoutMs,
          parentRequestId: null,
        }, REFERENCE_VERSION);
      } catch (error) {
        if (error?.code === "binding_retired") {
          // Owner restart or revoke already withdrew the binding: drop local
          // bookkeeping instead of keeping a permanently unretriable record.
          for (const [key, tag] of entries) {
            releaseLocal({ reference: tag });
            remotes.delete(key);
            handleDonePromises.delete(key);
            failedContinuationReleases.delete(key);
          }
          return true;
        }
        for (const [key, tag] of entries) failedContinuationReleases.set(key, { tag, error });
        return false;
      }
      for (const [key] of entries) {
        failedContinuationReleases.delete(key);
        remotes.delete(key);
        handleDonePromises.delete(key);
      }
      return true;
    })).then(results => results.every(Boolean)).finally(() => {
      for (const key of unique.keys()) pendingReleaseTags.delete(key);
      inFlightReleases.delete(task);
    });
    task.catch(() => {});
    inFlightReleases.add(task);
    return task;
  }

  async function drainContinuationReleases() {
    await Promise.resolve();
    for (;;) {
      const active = [];
      for (const entry of continuationInvocations) {
        if (entry.invocation.settled || entry.invocation.callbacksFired) active.push(entry.done);
      }
      if (inFlightReleases.size > 0) active.push(...inFlightReleases);
      if (active.length === 0) break;
      await Promise.allSettled(active);
    }
    const retryTags = [...failedContinuationReleases.values()].map(record => record.tag);
    if (retryTags.length > 0) await runContinuationRelease(retryTags);
    return {
      pendingContinuationReleases: pendingReleaseTags.size,
      failedContinuationReleases: failedContinuationReleases.size,
    };
  }

  function valueArgRefs(values) {
    return values.map(value => {
      if (value === null || (typeof value !== "object" && typeof value !== "function")) {
        return undefined;
      }
      const tag = remoteTags.get(value);
      if (!tag) return undefined;
      return { tag, path: remoteHandlePaths.get(value) ?? [] };
    });
  }

  function wireArgRefs(wireArgs) {
    return wireArgs.map(item => {
      if (item === null || typeof item !== "object" || !item[REF_KEY]) return undefined;
      const tag = validateTag(item[REF_KEY]);
      const path = item[HANDLE_PATH_KEY] === undefined
        ? [] : validateHandlePath(item[HANDLE_PATH_KEY]);
      let localValue;
      if (tag.owner === worker) {
        try { localValue = localReference(tag).value; } catch {}
      }
      return { tag, path, localValue };
    });
  }

  function resultTagOf(decoded) {
    return decoded !== null && (typeof decoded === "object" || typeof decoded === "function")
      ? remoteTags.get(decoded) : undefined;
  }

  function invokeRemote(tag, method, args) {
    if (disposed) {
      throw protocolError("binding_retired", "Reference codec is closed", {
        stage: "execution",
        started: false,
      });
    }
    const continuationMethod = (tag.kind === "promise" && isPromiseMethod(method))
      || (tag.kind === "handle" && handleContinuationMethods.has(method));
    const scopedResult = referenceScopeForResult !== undefined
      && referenceScopeForResult(method, tag, args) !== undefined;
    const trackResult = decoded => {
      if (!scopedResult || !decoded || (typeof decoded !== "object" && typeof decoded !== "function")) {
        return decoded;
      }
      const resultTag = remoteTags.get(decoded);
      const scope = callbackScopes.getStore();
      if (resultTag?.kind === "handle" && scope?.releaseHandles) scope.releaseHandles.add(decoded);
      return decoded;
    };
    const argRefs = isMethodSync === undefined ? undefined : valueArgRefs(args);
    const methodSync = isMethodSync?.(method, tag, undefined, args, argRefs);
    const asynchronous = tag.kind === "promise" || isPromiseMethod(method) || methodSync === false;
    const synchronous = !asynchronous && (tag.sync || methodSync === true);
    const asyncCallback = tag.kind === "callback" && method === null && !synchronous;
    const timeoutMs = asyncCallback ? callbackTimeoutMs?.(tag, args) ?? requestTimeoutMs : requestTimeoutMs;
    if (timeoutMs !== Infinity && (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0)) {
      throw new TypeError("callbackTimeoutMs must return a positive safe integer, Infinity or undefined");
    }
    const cleanupCallback = cleanupSignals && asyncCallback;
    const cleanupHandle = !synchronous && tag.kind === "handle" && method !== null
      && !isPromiseMethod(method) && cleanupHandleMethods?.(method) === true;
    const invocationScopeKey = method === null && tag.kind === "callback"
      && typeof callbackScopeKey === "function" ? callbackScopeKey(tag, args) : undefined;
    if (invocationScopeKey !== undefined
      && (typeof invocationScopeKey !== "string" || invocationScopeKey.length === 0)) {
      throw invalid("callbackScopeKey must return a non-empty string or undefined");
    }
    const cleanup = cleanupCallback || cleanupHandle;
    const scope = {
      references: new Map(),
      controllers: new Set(),
      handles: cleanupHandle || invocationScopeKey !== undefined,
      releaseHandles: new Set(),
    };
    const derived = cleanup
      ? callbackScopes.run(scope, () => deriveArguments(args))
      : { args, signals: [], controllers: [] };
    const invocation = { settled: false, callbacksFired: false };
    const continuationTags = [];
    const encodeArgs = () => continuationMethod
      ? derived.args.map((item, index) => {
        if (typeof item !== "function") return encode(item, ["args", index], true);
        const wrapped = (...callArgs) => {
          invocation.callbacksFired = true;
          return Reflect.apply(item, undefined, callArgs);
        };
        const freshTag = exportContinuationFunction(wrapped);
        continuationTags.push(freshTag);
        return { [REF_KEY]: freshTag };
      })
      : derived.args.map((item, index) =>
        encode(item, ["args", index], asynchronous, undefined, invocationScopeKey));
    const payload = {
      reference: tag,
      method,
      ...(methodSync === undefined ? {} : { methodSync }),
      args: cleanup ? callbackScopes.run(scope, encodeArgs) : encodeArgs(),
    };
    if (synchronous) {
      let result;
      try {
        result = endpoint.requestSync(REFERENCE_SERVICE, "invoke", payload, {
          timeoutMs: requestTimeoutMs,
        }, REFERENCE_VERSION);
      } catch (error) {
        throw decodeError(error);
      }
      const decoded = trackResult(decode(result, keepsUndefined(method)));
      onMethodResult?.(method, tag, args, resultTagOf(decoded));
      return decoded;
    }
    const send = () => endpoint.request(REFERENCE_SERVICE, "invoke", payload, { timeoutMs }, REFERENCE_VERSION);
    const request = cleanup ? callbackScopes.run(scope, send) : send();
    const remoteRequest = request.then(undefined, error => {
      throw decodeError(error);
    });
    const pending = (cleanup
      ? settleCallback(remoteRequest, scope)
      : remoteRequest).then(result => {
        const decoded = trackResult(decode(result, keepsUndefined(method)));
        onMethodResult?.(method, tag, args, resultTagOf(decoded));
        return decoded;
      });
    if (continuationMethod && continuationTags.length > 0) {
      // `pending` settles only after the owner's native continuation (returned
      // by then/catch/finally) settles, not when `then` merely returns. Track
      // the whole release chain so drainReleases() also waits for continuations
      // whose business `await` resumed via a callback just before this reply.
      const entry = { invocation, done: undefined };
      entry.done = pending.then(
        () => {
          invocation.settled = true;
          return runContinuationRelease(continuationTags);
        },
        () => {
          invocation.settled = true;
          return runContinuationRelease(continuationTags);
        },
      ).finally(() => continuationInvocations.delete(entry));
      entry.done.catch(() => {});
      continuationInvocations.add(entry);
    }
    // Callers may abandon a derived branch during teardown. Observe rejection
    // here without changing the error delivered to the original caller.
    pending.catch(() => {});
    return pending;
  }

  function remoteHandle(tag, path = []) {
    const target = path.length === 0 ? Object.create(null) : function () {};
    const snapshotValues = new Map();
    const traps = {
      get(_target, property) {
        if ((property === "then" && path.length === 0)
          || property === "toJSON" || property === "valueOf") return undefined;
        if (operationHandles && path.length === 0 && property === "done") {
          const key = referenceKey(tag);
          let donePromise = handleDonePromises.get(key);
          if (!donePromise) {
            donePromise = new Promise((resolve, reject) => {
              try {
                invokeRemote(tag, "done.then", [resolve, reject]).then(undefined, reject);
              } catch (error) {
                reject(error);
              }
            });
            // Mirror lifetime watchers also attach a rejection handler, so an
            // unobserved operation failure never becomes an unhandled rejection.
            donePromise.catch(() => {});
            handleDonePromises.set(key, donePromise);
          }
          return donePromise;
        }
        if (property === "toString") return () => "[object RemoteHandle]";
        if (property === Symbol.toStringTag) return "RemoteHandle";
        if (property === Symbol.for("nodejs.util.inspect.custom")) return () => `[RemoteHandle ${tag.owner}:${tag.token}]`;
        if (typeof property !== "string") return undefined;
        const next = [...path, property];
        if (tag.snapshot) {
          const snapshotPath = next.join(".");
          const entry = tag.snapshot[snapshotPath];
          if (entry) {
            if (!snapshotValues.has(snapshotPath)) {
              snapshotValues.set(snapshotPath, entry.u === true ? undefined
              : hasOwn(entry, "r")
                ? entry.r.kind === "signal" ? remoteSignal(entry.r, false) : decodeReference(entry.r)
                : entry.v);
            }
            return snapshotValues.get(snapshotPath);
          }
        }
        const resolved = resolveHandleProperty?.(path, property, tag);
        if (resolved !== undefined) return resolved.value;
        return remoteHandle(tag, next);
      },
      has(target, property) {
        if (property in target) return true;
        if (typeof property !== "string" || !tag.snapshot) return false;
        return Object.hasOwn(tag.snapshot, [...path, property].join("."));
      },
    };
    if (path.length > 0) {
      traps.apply = (_target, _this, args) => {
        const method = path.join(".");
        const pending = invokeRemote(tag, method, args);
        if (isPromiseMethod(method)) pending.catch(() => {});
        return pending;
      };
    }
    const proxy = new Proxy(target, traps);
    remoteTags.set(proxy, tag);
    remoteHandlePaths.set(proxy, path);
    return proxy;
  }

  function remotePromise(tag) {
    const target = Object.create(null);
    const proxy = new Proxy(target, {
      get(_target, property) {
        if (property === "then" || property === "catch" || property === "finally") {
          return (...args) => {
            const pending = invokeRemote(tag, property, args);
            // Native await ignores the value returned by `then`. Keep a
            // rejection handler attached even when that return is discarded.
            pending.catch(() => {});
            return pending;
          };
        }
        if (property === Symbol.toStringTag) return "RemotePromise";
        if (property === Symbol.for("nodejs.util.inspect.custom")) return () => `[RemotePromise ${tag.owner}:${tag.token}]`;
        if (property === "toJSON" || property === "valueOf" || typeof property !== "string") return undefined;
        return (...args) => invokeRemote(tag, property, args);
      },
    });
    remoteTags.set(proxy, tag);
    return proxy;
  }

  function decodeReference(wireTag) {
    const tag = validateTag(wireTag);
    if (tag.owner === worker) {
      if (tag.ownerEpoch !== epoch) {
        throw protocolError("binding_retired", "Reference belongs to a retired local epoch", {
          stage: "admission",
          started: false,
        });
      }
      const registry = codecRegistries.get(endpoint);
      if (registry) {
        const owner = [...registry.codecs].find(candidate => candidate.ownsReference(tag));
        if (owner) return owner.decodeLocalReference(tag);
      }
      return localReference(tag).value;
    }
    if (tag.kind === "signal") return remoteSignal(tag);
    trackCallbackSignal(tag);
    const key = referenceKey(tag);
    const pinned = strongRemotes.get(key);
    if (pinned) return pinned;
    let proxy = remotes.get(key)?.deref();
    if (!proxy) {
      if (tag.kind === "callback") {
        proxy = (...args) => invokeRemote(tag, null, args);
      } else if (tag.kind === "promise") {
        proxy = remotePromise(tag);
      } else {
        proxy = remoteHandle(tag);
      }
      remoteTags.set(proxy, tag);
      remotes.set(key, new WeakRef(proxy));
    }
    if (tag.kind === "handle" && retainRemoteHandle?.(tag)) {
      strongRemotes.set(key, proxy);
      const scope = callbackScopes.getStore();
      if (scope?.releaseHandles) scope.releaseHandles.add(proxy);
    }
    return proxy;
  }

  function decode(value, allowUndefined = preserveUndefined) {
    if (value === null || value === undefined) return null;
    if (typeof value !== "object") return value;
    if (Array.isArray(value)) return value.map(item => decode(item));
    if (!isPlainObject(value)) throw invalid("Decoded wire objects must be plain objects");
    if (hasOwn(value, BIGINT_KEY)) {
      if (Object.keys(value).length !== 1 || typeof value[BIGINT_KEY] !== "string") {
        throw invalid("Malformed $aiosBigInt value");
      }
      try {
        return BigInt(value[BIGINT_KEY]);
      } catch (error) {
        throw invalid(`Malformed $aiosBigInt value: ${error.message}`);
      }
    }
    if (hasOwn(value, REF_KEY)) {
      if (hasOwn(value, HANDLE_PATH_KEY)) {
        if (Object.keys(value).length !== 2) throw invalid("Malformed $aiosRef path value");
        const segments = validateHandlePath(value[HANDLE_PATH_KEY]);
        let current = decodeReference(value[REF_KEY]);
        for (let index = 0; index < segments.length; index += 1) {
          if (index > 0 && typeof current === "function") {
            throw invalid("Malformed remote handle property path");
          }
          current = current?.[segments[index]];
          if (index < segments.length - 1 && typeof current === "function") {
            throw invalid("Malformed remote handle property path");
          }
        }
        return current;
      }
      if (Object.keys(value).length !== 1) throw invalid("Malformed $aiosRef value");
      return decodeReference(value[REF_KEY]);
    }
    if (hasOwn(value, UNDEFINED_KEY)) {
      if (!allowUndefined || value[UNDEFINED_KEY] !== true || Object.keys(value).length !== 1) {
        throw invalid("Malformed or unauthorized $aiosUndefined value");
      }
      return undefined;
    }
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, decode(item)]));
  }

  function operationFor(context) {
    return context?.method ?? "invoke";
  }

  function releaseLocal(payload) {
    const tag = validateTag(payload?.reference);
    if (tag.owner !== worker || tag.ownerEpoch !== epoch) return { released: false };
    const entry = locals.get(tag.token);
    if (!entry) return { released: false };
    if (entry.tag.kind === "signal" && entry.onAbort) {
      entry.value.removeEventListener("abort", entry.onAbort);
    }
    locals.delete(tag.token);
    const registry = typeof entry.value === "symbol" ? localSymbolTags : localTags;
    const tags = registry.get(entry.value);
    tags?.delete(entry.tagKey);
    if (tags?.size === 0) registry.delete(entry.value);
    onReferenceRelease?.(entry.tag);
    return { released: true };
  }

  function forgetRemoteSignal(tag) {
    const key = referenceKey(tag);
    remoteSignals.delete(key);
    remotes.delete(key);
  }

  function abortRemote(payload) {
    const tag = validateTag(payload?.reference);
    const controller = remoteSignals.get(referenceKey(tag));
    if (!controller) return { handled: "ignored" };
    forgetRemoteSignal(tag);
    controller.abort();
    return { handled: "aborted" };
  }

  function decodeInvocation(payload, synchronous) {
    if (disposed) {
      throw protocolError("binding_retired", "Reference codec is closed", {
        stage: "execution",
        started: false,
      });
    }
    const tag = validateTag(payload?.reference);
    const entry = localReference(tag);
    const method = payload.method;
    let methodSegments;
    if (method !== null) {
      if (typeof method !== "string" || method.length === 0
        || tag.kind === "callback" || tag.kind === "signal") {
        throw invalid("Handle invocation requires a method name");
      }
      methodSegments = method.split(".");
      if (methodSegments.some(segment => segment.length === 0
        || FORBIDDEN_METHOD_SEGMENTS.has(segment))) {
        throw invalid("Handle invocation contains a forbidden method path");
      }
    }
    if (!Array.isArray(payload.args)) throw invalid("Reference args must be an array");
    const argRefs = isMethodSync !== undefined || authorizeMethodCall !== undefined
      ? wireArgRefs(payload.args) : undefined;
    const declared = isMethodSync?.(method, entry.tag, entry.value, payload.args, argRefs);
    if (payload.methodSync !== undefined
      && (typeof payload.methodSync !== 'boolean' || payload.methodSync !== declared)) {
      throw invalid('Reference invocation methodSync does not match the authorized method contract');
    }
    if (synchronous && declared === false) {
      throw protocolError('unsupported', 'An asynchronous method cannot be invoked on the sync channel', {
        stage: 'admission',
        started: false,
      });
    }
    if (!synchronous && declared === true) {
      throw protocolError('invalid_request', 'A synchronous method cannot be invoked on the control channel', {
        stage: 'admission',
        started: false,
      });
    }
    if (synchronous && !tag.sync && declared !== true) {
      throw protocolError("unsupported", "An asynchronous reference cannot be invoked synchronously", {
        stage: "admission",
        started: false,
      });
    }
    const args = payload.args.map(item => decode(item));
    if (authorizeMethodCall
      && !authorizeMethodCall(method, entry.tag, entry.value, args, argRefs, synchronous)) {
      throw protocolError("unsupported", "Reference method call is outside the authorized contract", {
        stage: "admission",
        started: false,
      });
    }
    if (method === null) {
      if (tag.kind !== "callback" || typeof entry.value !== "function") {
        throw invalid("Local reference is not callable");
      }
      return { entry, args, invoke: () => Reflect.apply(entry.value, undefined, args), tag: entry.tag };
    }
    let owner = entry.value;
    for (const segment of methodSegments.slice(0, -1)) {
      owner = owner?.[segment];
      if (typeof owner === "function") {
        throw protocolError("unsupported", "Handle invocation cannot traverse through a function", {
          stage: "admission",
          started: false,
        });
      }
    }
    const target = owner?.[methodSegments.at(-1)];
    if (typeof target !== "function") {
      throw protocolError("unsupported", `Local reference has no method ${method}`, {
        stage: "execution",
        started: true,
      });
    }
    return { entry, args, invoke: () => Reflect.apply(target, owner, args), tag: entry.tag };
  }

  function encodeResult(result, method, referenceTag, args) {
    const scopeKey = referenceScopeForResult?.(method, referenceTag, args);
    return encode(result, [], false, keepsUndefined(method), scopeKey);
  }

  function invokeLocal(payload, context) {
    const operation = operationFor(context);
    if (operation === "release") return releaseLocal(payload);
    if (operation === "signalAbort") return abortRemote(payload);
    if (context?.sync) return invokeLocalSync(payload, context);
    const tag = validateTag(payload.reference);
    const cleanupCallback = cleanupSignals && payload.method === null
      && tag.kind === "callback" && !tag.sync;
    const cleanupHandle = payload.method !== null && tag.kind === "handle"
      && !isPromiseMethod(payload.method) && cleanupHandleMethods?.(payload.method) === true;
    if (cleanupCallback || cleanupHandle) {
      const scope = { references: new Map(), controllers: new Set(), handles: cleanupHandle, releaseHandles: new Set() };
      return callbackScopes.run(scope, () => {
        const { invoke, args, tag: referenceTag } = decodeInvocation(payload, false);
        const signal = context?.signal;
        const abort = () => {
          for (const reference of scope.references.values()) abortRemote({ reference });
          for (const controller of scope.controllers) controller.abort(signal?.reason);
        };
        if (signal?.aborted) abort();
        else signal?.addEventListener('abort', abort, { once: true });
        return settleCallback(Promise.resolve().then(invoke).then(result => {
          const wire = encodeResult(result, payload.method, referenceTag, args);
          onMethodResult?.(payload.method, referenceTag, args, wire?.[REF_KEY]);
          return wire;
        }), scope)
          .finally(() => signal?.removeEventListener('abort', abort));
      });
    }
    const { invoke, args, tag: referenceTag } = decodeInvocation(payload, false);
    // Once the native continuation settles, its callback proxies are dead and
    // their consumer-side WeakRef cache entries can be dropped before replying.
    const continuationKeys = ((tag.kind === "promise" && isPromiseMethod(payload.method))
      || (tag.kind === "handle" && handleContinuationMethods.has(payload.method)))
      ? payload.args
        .map(item => (item && typeof item === "object" ? item.$aiosRef : undefined))
        .filter(tag => tag?.kind === "callback")
        .map(referenceKey)
      : [];
    const releaseConsumerRemotes = () => {
      for (const key of continuationKeys) remotes.delete(key);
    };
    return Promise.resolve().then(invoke).then(
      result => {
        releaseConsumerRemotes();
        const wire = encodeResult(result, payload.method, referenceTag, args);
        onMethodResult?.(payload.method, referenceTag, args, wire?.[REF_KEY]);
        return wire;
      },
      error => {
        releaseConsumerRemotes();
        throw error;
      },
    );
  }

  function invokeLocalSync(payload, context) {
    const operation = operationFor(context);
    if (operation === "release") return releaseLocal(payload);
    if (operation === "signalAbort") return abortRemote(payload);
    const { invoke, args, tag: referenceTag } = decodeInvocation(payload, true);
    const result = invoke();
    if (result !== null && typeof result === "object" && typeof result.then === "function") {
      Promise.resolve(result).catch(() => {});
      throw invalid("A synchronous local reference returned a Promise");
    }
    const wire = encodeResult(result, payload.method, referenceTag, args);
    onMethodResult?.(payload.method, referenceTag, args, wire?.[REF_KEY]);
    return wire;
  }

  function ownsReference(tag) {
    if (!tag || typeof tag !== "object") return false;
    if (tag.owner === worker && locals.has(tag.token)) return true;
    try {
      return remoteSignals.has(referenceKey(tag));
    } catch {
      return false;
    }
  }

  function dispose() {
    if (disposed) return;
    disposed = true;
    for (const entry of locals.values()) {
      if (entry.tag.kind === "signal" && entry.onAbort) {
        entry.value.removeEventListener("abort", entry.onAbort);
      }
      const registry = typeof entry.value === "symbol" ? localSymbolTags : localTags;
      const tags = registry.get(entry.value);
      tags?.delete(entry.tagKey);
      if (tags?.size === 0) registry.delete(entry.value);
      onReferenceRelease?.(entry.tag);
    }
    if (onReferenceRelease) {
      for (const reference of remotes.values()) {
        const proxy = reference.deref();
        const tag = proxy ? remoteTags.get(proxy) : undefined;
        if (tag) onReferenceRelease(tag);
      }
      for (const record of releaseRecords.values()) onReferenceRelease(record.tag);
    }
    locals.clear();
    const registry = codecRegistries.get(endpoint);
    if (!registry || registry.codecs.size === 0) {
      for (const controller of remoteSignals.values()) {
        controller.abort(protocolError("outcome_unknown", "Endpoint closed", {
          stage: "transport",
          started: null,
          name: "AbortError",
        }));
      }
      remoteSignals.clear();
      remotes.clear();
    }
    for (const [key, proxy] of strongRemotes) {
      if (remotes.get(key)?.deref() === proxy) remotes.delete(key);
    }
    strongRemotes.clear();
    releaseRecords.clear();
    handleDonePromises.clear();
    abortRecords.clear();
  }

  function releaseContinuationReference(value) {
    if (value === null || (typeof value !== "object" && typeof value !== "function")) {
      return Promise.resolve(true);
    }
    let tag = remoteTags.get(value);
    if (!tag) {
      const candidate = hasOwn(value, REF_KEY) ? value[REF_KEY] : value;
      try {
        tag = validateTag(candidate);
      } catch {
        return Promise.resolve(true);
      }
    }
    const key = referenceKey(tag);
    if (disposed) {
      remotes.delete(key);
      return Promise.resolve(true);
    }
    // Idempotent local success once no consumer cache or release bookkeeping
    // still holds the tag (e.g. already released by codec.drainReleases()).
    if (!remotes.has(key) && !pendingReleaseTags.has(key) && !failedContinuationReleases.has(key)) {
      return Promise.resolve(true);
    }
    return runContinuationRelease([tag]);
  }

  function releaseOwnedCallbacks(values) {
    if (!Array.isArray(values)) return 0;
    let released = 0;
    for (const value of values) {
      let tag;
      if (value && typeof value === "object" && typeof value.token === "string") {
        tag = value;
      } else {
        const candidate = value && (typeof value === "object" || typeof value === "function")
          && hasOwn(value, REF_KEY) ? value[REF_KEY] : value;
        try {
          tag = validateTag(candidate);
        } catch {
          continue;
        }
      }
      if (tag.owner !== worker || tag.ownerEpoch !== epoch || tag.kind !== "callback") continue;
      const entry = locals.get(tag.token);
      if (!entry || entry.tag.kind !== "callback" || entry.tag.ownerEpoch !== epoch) continue;
      const registry = typeof entry.value === "symbol" ? localSymbolTags : localTags;
      const tags = registry.get(entry.value);
      tags?.delete(entry.tagKey);
      if (tags?.size === 0) registry.delete(entry.value);
      locals.delete(tag.token);
      onReferenceRelease?.(entry.tag);
      released += 1;
    }
    return released;
  }

  function referenceStats() {
    let localSignals = 0;
    for (const entry of locals.values()) {
      if (entry.tag.kind === "signal") localSignals += 1;
    }
    let pendingReleases = 0;
    let failedReleases = 0;
    for (const record of releaseRecords.values()) {
      if (record.inflight) pendingReleases += 1;
      else if (record.lastError) failedReleases += 1;
    }
    pendingReleases += pendingReleaseTags.size;
    failedReleases += failedContinuationReleases.size;
    let failedAbortSignals = 0;
    for (const record of abortRecords.values()) {
      if (!record.inflight && record.lastError) failedAbortSignals += 1;
    }
    return {
      localSignals,
      remoteSignals: remoteSignals.size,
      localReferences: locals.size,
      remoteReferences: remotes.size,
      pinnedRemoteHandles: strongRemotes.size,
      pendingReleases,
      failedReleases,
      failedAbortSignals,
    };
  }

  function createReleaseRecord(key, tag, releaseSnapshotHandles = false) {
    const children = tag?.snapshot
      ? Object.values(tag.snapshot)
        .filter(entry => entry?.r && (entry.r.kind === "signal"
          || (releaseSnapshotHandles && entry.r.kind === "handle")))
        .map(entry => entry.r)
      : [];
    const tags = [tag];
    for (const child of children) {
      if (!tags.some(existing => referenceKey(existing) === referenceKey(child))) tags.push(child);
    }
    return { key, tag, tags, inflight: undefined, lastError: undefined, attempts: 0 };
  }

  function confirmRelease(record) {
    for (const childTag of record.tags.slice(1)) {
      if (childTag.kind === "signal") forgetRemoteSignal(childTag);
      else remotes.delete(referenceKey(childTag));
    }
    strongRemotes.delete(record.key);
    remotes.delete(record.key);
    releaseRecords.delete(record.key);
    if (onReferenceRelease) {
      for (const tag of record.tags) onReferenceRelease(tag);
    }
  }

  function startRelease(record) {
    if (record.inflight) return record.inflight;
    record.attempts += 1;
    const attempt = Promise.resolve().then(() => endpoint.request(REFERENCE_SERVICE, "release", {
      references: record.tags,
    }, {
      timeoutMs: 10_000,
      parentRequestId: null,
    }, REFERENCE_VERSION)).then(value => {
      record.inflight = undefined;
      confirmRelease(record);
      return true;
    }, error => {
      record.inflight = undefined;
      if (error?.code === "binding_retired") {
        // Owner restart or revoke already withdrew the binding: the bookkeeping
        // is confirmed clean, but the drain must not report this as a success.
        confirmRelease(record);
        return false;
      }
      record.lastError = error;
      throw error;
    });
    record.inflight = attempt;
    return attempt;
  }

  function releaseReference(value, { releaseSnapshotHandles = false, includeCallbacks = false } = {}) {
    if (disposed || value === null || (typeof value !== "object" && typeof value !== "function")) {
      return Promise.resolve(false);
    }
    let tag = remoteTags.get(value);
    if (!tag) {
      const candidate = hasOwn(value, REF_KEY) ? value[REF_KEY] : value;
      try {
        tag = validateTag(candidate);
      } catch {
        // Projection registration wraps its remote token in a local thenable
        // disposer. Once native disposal succeeds there is no remote callback
        // proxy to release, so this is an idempotent no-op, not a failure.
        return Promise.resolve(typeof value === "function");
      }
    }
    if (tag.kind !== "handle" && !(includeCallbacks && tag.kind === "callback")) {
      return releaseContinuationReference(value);
    }
    if (tag.owner === worker) return Promise.resolve(false);
    const key = referenceKey(tag);
    if (!remotes.has(key) && !strongRemotes.has(key)) return Promise.resolve(false);
    let record = releaseRecords.get(key);
    if (!record) {
      record = createReleaseRecord(key, tag, releaseSnapshotHandles);
      releaseRecords.set(key, record);
    }
    return startRelease(record);
  }

  async function drainReleases() {
    await drainContinuationReleases();
    const inFlight = [...releaseRecords.values()]
      .filter(record => record.inflight)
      .map(record => record.inflight);
    if (inFlight.length > 0) await Promise.allSettled(inFlight);

    // Each drain gives remaining failures one fresh attempt; it never reuses a
    // settled rejected Promise. Pins without a prior listener release are also
    // drained here during quiescent teardown.
    const retryTasks = [];
    for (const record of [...releaseRecords.values()]) {
      if (!record.inflight) retryTasks.push(startRelease(record));
    }
    for (const [key, proxy] of [...strongRemotes]) {
      if (releaseRecords.has(key)) continue;
      const tag = remoteTags.get(proxy);
      if (!tag) continue;
      const record = createReleaseRecord(key, tag, true);
      releaseRecords.set(key, record);
      retryTasks.push(startRelease(record));
    }
    const settled = retryTasks.length > 0 ? await Promise.allSettled(retryTasks) : [];
    // Retry unsettled abort notifications on drain as well; success/withdrawal
    // deletes the record from abortRecords.
    const abortInFlight = [...abortRecords.values()]
      .filter(record => record.inflight)
      .map(record => record.inflight);
    if (abortInFlight.length > 0) await Promise.allSettled(abortInFlight);
    const abortRetries = [...abortRecords.values()]
      .filter(record => !record.inflight)
      .map(record => startAbortNotification(record));
    if (abortRetries.length > 0) await Promise.allSettled(abortRetries);
    const errors = settled
      .filter(result => result.status === "rejected")
      .map(result => result.reason);
    for (const record of abortRecords.values()) {
      if (record.lastError) errors.push(record.lastError);
    }
    for (const record of releaseRecords.values()) {
      if (record.lastError && !errors.includes(record.lastError)) errors.push(record.lastError);
    }
    for (const { error } of failedContinuationReleases.values()) {
      if (!errors.includes(error)) errors.push(error);
    }
    if (errors.length > 0 || releaseRecords.size > 0) {
      if (errors.length === 0) errors.push(new Error("remote handle release did not settle"));
      throw new AggregateError(errors, "one or more remote handle releases failed");
    }
    return true;
  }

  function abortDiagnostics() {
    return [...abortRecords.values()]
      .filter(record => record.lastError)
      .map(record => ({
        tag: {
          kind: record.tag.kind,
          owner: record.tag.owner,
          ownerEpoch: record.tag.ownerEpoch,
          token: record.tag.token,
        },
        attempts: record.attempts,
        code: record.lastError?.code,
        message: String(record.lastError?.message ?? record.lastError),
      }));
  }

  function releaseDiagnostics() {
    return [...releaseRecords.values()]
      .filter(record => record.lastError)
      .map(record => ({
        tag: {
          kind: record.tag.kind,
          owner: record.tag.owner,
          ownerEpoch: record.tag.ownerEpoch,
          token: record.tag.token,
        },
        attempts: record.attempts,
        code: record.lastError?.code,
        message: String(record.lastError?.message ?? record.lastError),
      }));
  }

  const codec = {
    referenceTagOf: value => remoteTags.get(value),
    encode,
    decode,
    invokeLocal,
    invokeLocalSync,
    ownsReference,
    referenceStats,
    releaseOwnedCallbacks,
    drainReleases,
    releaseReference,
    decodeLocalReference: tag => localReference(tag).value,
    releaseDiagnostics,
    abortDiagnostics,
    dispose,
  };
  installCodec(endpoint, codec);
  return codec;
}

export function createServiceProxy(endpoint, descriptor, { version, isSync, requestTimeoutMs = 30_000 } = {}) {
  if (!descriptor || typeof descriptor.service !== "string" || !Array.isArray(descriptor.methods)) {
    throw new TypeError("descriptor must contain service and methods");
  }
  if (isSync !== undefined && typeof isSync !== "function" && typeof isSync !== "boolean") {
    throw new TypeError("isSync must be a boolean or a (path, value) function");
  }
  const proxy = Object.create(null);
  for (const [key, value] of Object.entries(descriptor.props ?? {})) proxy[key] = value;
  for (const method of descriptor.methods) {
    if (!method || typeof method.name !== "string") throw new TypeError("Invalid service method descriptor");
    const basePath = [descriptor.service, method.name];
    const codec = createValueCodec(endpoint, {
      requestTimeoutMs,
      isSync(path, value) {
        if (typeof isSync === "function") return isSync([...basePath, ...path], value);
        return isSync === undefined ? method.sync === true : isSync;
      },
    });
    const call = method.sync ? endpoint.requestSync : endpoint.request;
    proxy[method.name] = (...args) => {
      const payload = { args: args.map((item, index) => codec.encode(item, ["args", index])) };
      const result = call.call(
        endpoint,
        descriptor.service,
        method.name,
        payload,
        { timeoutMs: requestTimeoutMs },
        version ?? descriptor.version ?? "1.0",
      );
      return method.sync ? codec.decode(result) : result.then(value => codec.decode(value));
    };
  }
  return proxy;
}

export function describeService(service, object, { version = "1.0", syncMethods = [] } = {}) {
  if (typeof service !== "string" || service.length === 0) throw new TypeError("service is required");
  const synchronous = syncMethods instanceof Set ? syncMethods : new Set(syncMethods);
  const methods = [];
  const props = {};
  const seen = new Set();
  for (const key of Object.keys(object ?? {})) {
    const value = object[key];
    if (typeof value === "function") {
      seen.add(key);
      methods.push({ name: key, sync: synchronous.has(key) });
      continue;
    }
    try {
      if (JSON.stringify(value) !== undefined) props[key] = value;
    } catch {
      // Non-JSON properties are exposed through explicit references instead.
    }
  }
  const prototype = Object.getPrototypeOf(object ?? {});
  if (prototype && prototype !== Object.prototype) {
    for (const key of Object.getOwnPropertyNames(prototype)) {
      if (key === "constructor" || seen.has(key)) continue;
      const property = Object.getOwnPropertyDescriptor(prototype, key);
      if (typeof property?.value === "function") {
        seen.add(key);
        methods.push({ name: key, sync: synchronous.has(key) });
      }
    }
  }
  return { service, version, methods, props };
}
