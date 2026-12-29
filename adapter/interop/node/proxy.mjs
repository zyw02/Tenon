import { AsyncLocalStorage } from "node:async_hooks";
import { randomUUID } from "node:crypto";
import { kEndpointState } from "./endpoint.mjs";
import { hasOwn, protocolError } from "./protocol.mjs";

const REF_KEY = "$aiosRef";
const BIGINT_KEY = "$aiosBigInt";
const REFERENCE_SERVICE = "interop.reference";
const REFERENCE_VERSION = "1.0";
const codecRegistries = new WeakMap();
const callbackScopes = new AsyncLocalStorage();

function trackCallbackSignal(tag) {
  const scope = callbackScopes.getStore();
  if (scope && tag.kind === "signal") {
    scope.references.set(referenceKey(tag), tag);
  }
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
    pendingContinuationReleases: 0,
    failedContinuationReleases: 0,
  };
  const registry = codecRegistries.get(endpoint);
  if (!registry) return total;
  for (const codec of registry.codecs) {
    const stats = codec.referenceStats();
    total.localReferences += stats.localReferences;
    total.localSignals += stats.localSignals;
    total.pendingContinuationReleases += stats.pendingContinuationReleases;
    total.failedContinuationReleases += stats.failedContinuationReleases;
  }
  total.remoteReferences = registry.remotes.size;
  total.remoteSignals = registry.remoteSignals.size;
  return total;
}

export function createValueCodec(endpoint, {
  isSync = false,
  requestTimeoutMs = 30_000,
  cleanupSignals = false,
  continuationReleaseTimeoutMs = 5_000,
  operationHandles = false,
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
  if (!Number.isSafeInteger(continuationReleaseTimeoutMs) || continuationReleaseTimeoutMs <= 0) {
    throw new TypeError("continuationReleaseTimeoutMs must be a positive safe integer");
  }
  if (typeof operationHandles !== "boolean") {
    throw new TypeError("operationHandles must be a boolean");
  }
  const handleContinuationMethods = operationHandles
    ? new Set(["done.then", "done.catch", "done.finally"])
    : new Set();
  if (typeof decodeError !== "function") {
    throw new TypeError("decodeError must be a function");
  }
  const { worker, epoch } = endpoint.identity;
  const prefix = randomUUID();
  const syncFor = typeof isSync === "function" ? isSync : () => isSync;
  let sequence = 0;
  let localTags = new WeakMap();
  const localSymbolTags = new Map();
  const { remoteTags, remotes, remoteSignals } = remoteRegistry(endpoint);
  const locals = new Map();
  const pendingReleaseTags = new Map();
  const failedContinuationReleases = new Map();
  const inFlightReleases = new Set();
  const continuationInvocations = new Set();
  const handleDonePromises = new Map();
  let disposed = false;

  function notifyAbort(tag) {
    endpoint.request(REFERENCE_SERVICE, "signalAbort", { reference: tag }, {
      timeoutMs: 10_000,
    }, REFERENCE_VERSION).catch(() => {});
  }

  function exportReference(value, kind, path, forceAsync = false) {
    const synchronous = kind === "signal" || kind === "promise" || forceAsync
      ? false
      : Boolean(syncFor(path, value));
    const registry = typeof value === "symbol" ? localSymbolTags : localTags;
    let tags = registry.get(value);
    const existing = tags?.get(synchronous);
    if (existing) {
      trackCallbackSignal(existing);
      if (kind === "signal" && value.aborted) {
        const entry = locals.get(existing.token);
        if (entry && !entry.tag.aborted) {
          entry.tag = Object.freeze({ ...entry.tag, aborted: true });
          tags.set(synchronous, entry.tag);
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
    const tag = Object.freeze({
      kind,
      owner: worker,
      ownerEpoch: epoch,
      token: `${prefix}:${++sequence}`,
      sync: synchronous,
      ...(kind === "signal" && value.aborted ? { aborted: true } : {}),
    });
    const entry = { tag, value, onAbort: undefined };
    trackCallbackSignal(tag);
    locals.set(tag.token, entry);
    tags.set(synchronous, tag);
    if (kind === "signal") {
      entry.onAbort = () => {
        if (!entry.tag.aborted) {
          entry.tag = Object.freeze({ ...entry.tag, aborted: true });
          tags.set(synchronous, entry.tag);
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

  function encode(value, path = [], forceAsync = false) {
    if (value === null || value === undefined) return null;
    const type = typeof value;
    if (type === "string" || type === "number" || type === "boolean") return value;
    if (type === "bigint") return { [BIGINT_KEY]: String(value) };
    if (type === "symbol") return { [REF_KEY]: exportReference(value, "handle", path, forceAsync) };
    if (type !== "object" && type !== "function") {
      throw invalid(`Cannot encode a ${type} value`);
    }
    const returnedTag = remoteTags.get(value);
    if (returnedTag) return { [REF_KEY]: returnedTag };
    if (type === "function") {
      return { [REF_KEY]: exportReference(value, "callback", path, forceAsync) };
    }
    if (isAbortSignal(value)) return { [REF_KEY]: exportReference(value, "signal", path, true) };
    if (value instanceof Promise) {
      return { [REF_KEY]: exportReference(value, "promise", path, true) };
    }
    if (!Array.isArray(value) && !isPlainObject(value)) {
      return { [REF_KEY]: exportReference(value, "handle", path, forceAsync) };
    }
    if (isPlainObject(value) && (hasOwn(value, REF_KEY) || hasOwn(value, BIGINT_KEY))) {
      return { [REF_KEY]: exportReference(value, "handle", path, forceAsync) };
    }
    if (Array.isArray(value)) {
      return value.map((item, index) => encode(item, [...path, index], forceAsync));
    }
    return Object.fromEntries(Object.entries(value)
      .filter(([, item]) => item !== undefined)
      .map(([key, item]) => [key, encode(item, [...path, key], forceAsync)]));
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
    return entry;
  }

  function remoteSignal(tag) {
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
    let cleanupFailure;
    for (const reference of references.values()) {
      try {
        await endpoint.request(REFERENCE_SERVICE, "signalAbort", { reference }, {
          timeoutMs: 10_000,
          parentRequestId: null,
        }, REFERENCE_VERSION);
      } catch (error) {
        cleanupFailure ??= error;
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

  async function drainReleases() {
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

  function invokeRemote(tag, method, args) {
    if (disposed) {
      throw protocolError("binding_retired", "Reference codec is closed", {
        stage: "execution",
        started: false,
      });
    }
    const continuationMethod = (tag.kind === "promise" && isPromiseMethod(method))
      || (tag.kind === "handle" && handleContinuationMethods.has(method));
    const asynchronous = tag.kind === "promise" || isPromiseMethod(method);
    const cleanup = cleanupSignals && tag.kind === "callback" && method === null && !tag.sync;
    const scope = { references: new Map(), controllers: new Set() };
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
      : derived.args.map((item, index) => encode(item, ["args", index], asynchronous));
    const payload = {
      reference: tag,
      method,
      args: cleanup ? callbackScopes.run(scope, encodeArgs) : encodeArgs(),
    };
    if (tag.sync && !asynchronous) {
      let result;
      try {
        result = endpoint.requestSync(REFERENCE_SERVICE, "invoke", payload, {
          timeoutMs: requestTimeoutMs,
        }, REFERENCE_VERSION);
      } catch (error) {
        throw decodeError(error);
      }
      return decode(result);
    }
    const request = cleanup
      ? callbackScopes.run(scope, () => endpoint.request(REFERENCE_SERVICE, "invoke", payload, {
        timeoutMs: requestTimeoutMs,
      }, REFERENCE_VERSION))
      : endpoint.request(REFERENCE_SERVICE, "invoke", payload, {
        timeoutMs: requestTimeoutMs,
      }, REFERENCE_VERSION);
    const remoteRequest = request.then(undefined, error => {
      throw decodeError(error);
    });
    const pending = (cleanup
      ? settleCallback(remoteRequest, scope)
      : remoteRequest).then(result => decode(result));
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
        return remoteHandle(tag, [...path, property]);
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
    const key = referenceKey(tag);
    const previous = remotes.get(key)?.deref();
    if (previous) return previous;
    let proxy;
    if (tag.kind === "callback") {
      proxy = (...args) => invokeRemote(tag, null, args);
    } else if (tag.kind === "promise") {
      proxy = remotePromise(tag);
    } else {
      proxy = remoteHandle(tag);
    }
    remoteTags.set(proxy, tag);
    remotes.set(key, new WeakRef(proxy));
    return proxy;
  }

  function decode(value) {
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
      if (Object.keys(value).length !== 1) throw invalid("Malformed $aiosRef value");
      return decodeReference(value[REF_KEY]);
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
    if (tags?.get(entry.tag.sync) === entry.tag) tags.delete(entry.tag.sync);
    if (tags?.size === 0) registry.delete(entry.value);
    return { released: true };
  }

  function abortRemote(payload) {
    const tag = validateTag(payload?.reference);
    const key = referenceKey(tag);
    const controller = remoteSignals.get(key);
    if (!controller) return { handled: "ignored" };
    remoteSignals.delete(key);
    remotes.delete(key);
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
    if (synchronous && !tag.sync) {
      throw protocolError("unsupported", "An asynchronous reference cannot be invoked synchronously", {
        stage: "admission",
        started: false,
      });
    }
    if (!Array.isArray(payload.args)) throw invalid("Reference args must be an array");
    const args = payload.args.map(item => decode(item));
    const method = payload.method;
    if (method === null) {
      if (tag.kind !== "callback" || typeof entry.value !== "function") {
        throw invalid("Local reference is not callable");
      }
      return { entry, args, invoke: () => Reflect.apply(entry.value, undefined, args) };
    }
    if (typeof method !== "string" || method.length === 0 || tag.kind === "callback" || tag.kind === "signal") {
      throw invalid("Handle invocation requires a method name");
    }
    const segments = method.split(".");
    if (segments.some(segment => segment.length === 0
      || segment === "__proto__" || segment === "prototype" || segment === "constructor")) {
      throw invalid("Handle invocation contains a forbidden method path");
    }
    let owner = entry.value;
    for (const segment of segments.slice(0, -1)) owner = owner?.[segment];
    const target = owner?.[segments.at(-1)];
    if (typeof target !== "function") {
      throw protocolError("unsupported", `Local reference has no method ${method}`, {
        stage: "execution",
        started: true,
      });
    }
    return { entry, args, invoke: () => Reflect.apply(target, owner, args) };
  }

  function invokeLocal(payload, context) {
    const operation = operationFor(context);
    if (operation === "release") return releaseLocal(payload);
    if (operation === "signalAbort") return abortRemote(payload);
    if (context?.sync) return invokeLocalSync(payload, context);
    if (cleanupSignals && payload.method === null) {
      const tag = validateTag(payload.reference);
      if (tag.kind === 'callback' && !tag.sync) {
        const scope = { references: new Map(), controllers: new Set() };
        return callbackScopes.run(scope, () => {
          const { invoke } = decodeInvocation(payload, false);
          return settleCallback(Promise.resolve().then(invoke).then(result => encode(result)), scope);
        });
      }
    }
    const { invoke } = decodeInvocation(payload, false);
    // Once the native continuation settles, its callback proxies are dead and
    // their consumer-side WeakRef cache entries can be dropped before replying.
    const tag = validateTag(payload.reference);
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
        return encode(result);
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
    const { invoke } = decodeInvocation(payload, true);
    const result = invoke();
    if (result !== null && typeof result === "object" && typeof result.then === "function") {
      Promise.resolve(result).catch(() => {});
      throw invalid("A synchronous local reference returned a Promise");
    }
    return encode(result);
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
    }
    locals.clear();
    localSymbolTags.clear();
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
    localTags = new WeakMap();
    handleDonePromises.clear();
  }

  function releaseReference(value) {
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

  function referenceStats() {
    let localSignals = 0;
    for (const entry of locals.values()) {
      if (entry.tag.kind === "signal") localSignals += 1;
    }
    return {
      localSignals,
      remoteSignals: remoteSignals.size,
      localReferences: locals.size,
      remoteReferences: remotes.size,
      pendingContinuationReleases: pendingReleaseTags.size,
      failedContinuationReleases: failedContinuationReleases.size,
    };
  }

  const codec = {
    encode,
    decode,
    invokeLocal,
    invokeLocalSync,
    ownsReference,
    referenceStats,
    drainReleases,
    releaseReference,
    decodeLocalReference: tag => localReference(tag).value,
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
