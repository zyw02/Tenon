import { AsyncLocalStorage } from "node:async_hooks";
import { randomUUID } from "node:crypto";
import net from "node:net";
import { MessageChannel, Worker, receiveMessageOnPort } from "node:worker_threads";
import {
  LineParser,
  MAX_BUFFERED_BYTES,
  abortError,
  errorObject,
  frameLine,
  isThenable,
  protocolError,
  remoteError,
} from "./protocol.mjs";

export const kEndpointState = Symbol("aios.interop.endpoint.state");

const DEFAULT_TIMEOUT_MS = 30_000;
const CANCEL_REASONS = new Set(["cancelled", "deadline_exceeded"]);

class ControlConnection {
  #socket;
  #opened = false;

  constructor(socketPath, onFrame, onClose) {
    this.#socket = net.createConnection(socketPath);
    this.#socket.on("data", chunk => this.parser.push(chunk));
    this.parser = new LineParser(onFrame, error => {
      this.#socket.destroy();
      onClose(error);
    });
    this.#socket.on("connect", () => {
      this.#opened = true;
      this.openResolve();
    });
    this.#socket.on("error", error => {
      if (!this.#opened) this.openReject(error);
      onClose(error);
    });
    this.#socket.on("close", () => onClose(null));
    this.openPromise = new Promise((resolve, reject) => {
      this.openResolve = resolve;
      this.openReject = reject;
    });
  }

  async open() {
    await this.openPromise;
  }

  send(frame) {
    if (this.#socket.destroyed || !this.#socket.writable) {
      throw protocolError("binding_retired", "Control connection is closed", {
        stage: "transport",
        started: false,
      });
    }
    const line = frameLine(frame);
    if (this.#socket.writableLength + Buffer.byteLength(line) > MAX_BUFFERED_BYTES) {
      throw protocolError("queue_full", "Control connection write buffer is full", {
        stage: "transport",
        started: false,
      });
    }
    this.#socket.write(line, "utf8");
  }

  destroy() {
    this.#socket.destroy();
  }
}

function readEpoch() {
  const value = process.env.AIOS_INTEROP_EPOCH;
  const epoch = Number(value);
  if (!Number.isSafeInteger(epoch) || epoch < 1) {
    throw new TypeError("AIOS_INTEROP_EPOCH must be a positive safe integer");
  }
  return epoch;
}

function normalizeHandlers(handlers) {
  if (handlers instanceof Map) return handlers;
  if (handlers === undefined || handlers === null) return new Map();
  if (typeof handlers === "object") return new Map(Object.entries(handlers));
  throw new TypeError("handlers must be a Map or an object");
}

function normalizeVersion(version) {
  if (typeof version !== "string" || version.length === 0) {
    throw new TypeError("version must be a non-empty string");
  }
  return version;
}

function normalizeCall(optionsOrVersion, explicitVersion, inherited) {
  let options = optionsOrVersion;
  let version = explicitVersion;
  if (typeof optionsOrVersion === "string") {
    if (explicitVersion !== undefined) throw new TypeError("version was supplied twice");
    version = optionsOrVersion;
    options = {};
  }
  if (options === undefined || options === null) options = {};
  if (typeof options !== "object" || Array.isArray(options)) {
    throw new TypeError("request options must be an object or a version string");
  }
  version = normalizeVersion(version ?? "1.0");
  const timeoutMs = options.timeoutMs === undefined ? DEFAULT_TIMEOUT_MS : options.timeoutMs;
  if (timeoutMs !== Infinity && (!Number.isFinite(timeoutMs) || timeoutMs < 0)) {
    throw new TypeError("timeoutMs must be a non-negative finite number or Infinity");
  }
  if (options.parentRequestId !== undefined && options.parentRequestId !== null
    && typeof options.parentRequestId !== "string") {
    throw new TypeError("parentRequestId must be a string or null");
  }
  const independent = options.parentRequestId === null;
  const requestedDeadline = timeoutMs === Infinity ? undefined : Date.now() + timeoutMs;
  if (requestedDeadline !== undefined && !Number.isSafeInteger(requestedDeadline)) {
    throw new TypeError("timeoutMs produces an unsafe deadline");
  }
  const deadline = independent
    ? requestedDeadline
    : inherited?.deadline === undefined
    ? requestedDeadline
    : requestedDeadline === undefined
      ? inherited.deadline
      : Math.min(inherited.deadline, requestedDeadline);
  return {
    version,
    deadline,
    signal: options.signal,
    parentRequestId: independent ? undefined : options.parentRequestId ?? inherited?.requestId,
  };
}

function validateAddress(service, method) {
  if (typeof service !== "string" || service.length === 0
    || typeof method !== "string" || method.length === 0) {
    throw new TypeError("service and method must be non-empty strings");
  }
}

export async function connectEndpoint({
  worker,
  socketPath,
  syncSocketPath,
  token,
  handlers,
  onClose,
  ready,
} = {}) {
  if (typeof worker !== "string" || worker.length === 0) throw new TypeError("worker must be a non-empty string");
  if (ready !== undefined && typeof ready.then !== "function") throw new TypeError("ready must be a Promise");
  if (typeof socketPath !== "string" || socketPath.length === 0) throw new TypeError("socketPath is required");
  if (typeof token !== "string" || token.length === 0) throw new TypeError("token must be a non-empty string");
  if (onClose !== undefined && typeof onClose !== "function") throw new TypeError("onClose must be a function");
  const epoch = readEpoch();
  const handlerMap = normalizeHandlers(handlers);
  const identity = Object.freeze({ worker, epoch });
  const common = { v: 1, worker, epoch };
  const pending = new Map();
  const active = new Map();
  const syncPending = new Set();
  const syncResponses = new Map();
  const closeListeners = new Set();
  const handlerContext = new AsyncLocalStorage();
  let closed = false;
  let closePromise;
  let control;
  let syncWorker;
  let syncPort;
  let syncSignal;
  let syncReady = false;

  const bestEffort = operation => {
    try {
      operation();
    } catch {
      // The peer observes EOF when a best-effort control frame cannot be sent.
    }
  };

  function cleanup(error) {
    if (closed) return;
    closed = true;
    const failure = error ?? protocolError("outcome_unknown", "Endpoint closed", {
      stage: "transport",
      started: null,
    });
    for (const request of pending.values()) {
      clearTimeout(request.timer);
      request.signal?.removeEventListener("abort", request.onAbort);
      request.reject(failure);
    }
    pending.clear();
    for (const request of active.values()) {
      clearTimeout(request.timer);
      request.controller.abort(protocolError("cancelled", "Endpoint closed", {
        stage: "transport",
        started: true,
        name: "AbortError",
      }));
    }
    active.clear();
    syncPending.clear();
    syncResponses.clear();
    for (const listener of closeListeners) {
      try {
        listener(error ?? null);
      } catch {
        // Close listeners cannot prevent transport cleanup.
      }
    }
    closeListeners.clear();
    try {
      onClose?.(error ?? null);
    } catch {
      // The close callback is observational and cannot revive the endpoint.
    }
  }

  function loseTransport(error) {
    if (closed) return;
    cleanup(error);
    control?.destroy();
    if (syncWorker) void syncWorker.terminate();
  }

  function sendControl(frame) {
    if (closed) {
      throw protocolError("binding_retired", "Endpoint is closed", {
        stage: "transport",
        started: false,
      });
    }
    control.send({ ...common, ...frame });
  }

  function writeSync(frame) {
    if (closed || !syncReady) {
      throw protocolError("binding_retired", "Sync channel is closed", {
        stage: "transport",
        started: false,
      });
    }
    const complete = { ...common, ...frame };
    frameLine(complete);
    syncPort.postMessage({ type: "write", frame: complete });
  }

  function sendResponse(frame, channel, outcome) {
    if (closed) return;
    const response = {
      kind: "response",
      requestId: frame.requestId,
      ...(outcome.error
        ? { status: "error", error: errorObject(outcome.error, outcome.fallback) }
        : { status: "ok", payload: outcome.payload ?? null }),
    };
    const write = channel === "sync" ? writeSync : sendControl;
    try {
      write(response);
    } catch (error) {
      if (error.code === "too_large" && !outcome.error) {
        bestEffort(() => write({
          kind: "response",
          requestId: frame.requestId,
          status: "error",
          error: errorObject(error),
        }));
        return;
      }
      loseTransport(error);
    }
  }

  function startRequest(frame, channel) {
    if (typeof frame.requestId !== "string" || typeof frame.service !== "string"
      || typeof frame.method !== "string" || typeof frame.version !== "string") {
      throw protocolError("invalid_request", "Request frame is missing required fields", {
        stage: "admission",
        started: false,
      });
    }
    if (frame.parentRequestId !== undefined && typeof frame.parentRequestId !== "string") {
      throw protocolError("invalid_request", "parentRequestId must be a string", {
        stage: "admission",
        started: false,
      });
    }
    if (frame.deadline !== undefined && !Number.isSafeInteger(frame.deadline)) {
      throw protocolError("invalid_request", "deadline must be a safe integer", {
        stage: "admission",
        started: false,
      });
    }
    if ((channel === "sync") !== (frame.sync === true)) {
      throw protocolError("invalid_request", "Request sync flag does not match its channel", {
        stage: "admission",
        started: false,
      });
    }
    if (active.has(frame.requestId)) {
      sendResponse(frame, channel, {
        error: protocolError("invalid_request", `Duplicate request id ${frame.requestId}`, {
          stage: "admission",
          started: false,
        }),
      });
      return;
    }
    const controller = new AbortController();
    const request = {
      controller,
      channel,
      abortReason: undefined,
      timer: undefined,
    };
    request.abortRequest = reason => {
      if (request.abortReason !== undefined) return;
      request.abortReason = reason;
      clearTimeout(request.timer);
      request.timer = undefined;
      controller.abort(protocolError(reason, reason === "deadline_exceeded"
        ? "Request deadline exceeded" : "Request cancelled", {
        stage: "execution",
        started: true,
        name: "AbortError",
      }));
    };
    active.set(frame.requestId, request);
    if (frame.deadline !== undefined) {
      request.timer = setTimeout(() => {
        if (active.get(frame.requestId) !== request) return;
        request.abortRequest("deadline_exceeded");
      }, Math.max(0, frame.deadline - Date.now()));
    }

    const context = Object.freeze({
      requestId: frame.requestId,
      parentRequestId: frame.parentRequestId,
      service: frame.service,
      method: frame.method,
      version: frame.version,
      deadline: frame.deadline,
      sync: channel === "sync",
      signal: controller.signal,
      worker,
      epoch,
    });
    const finish = (error, payload) => {
      if (active.get(frame.requestId) !== request) return;
      active.delete(frame.requestId);
      clearTimeout(request.timer);
      if (error) {
        let fallback;
        if (request.abortReason && (error === controller.signal.reason || error.name === "AbortError")) {
          fallback = {
            code: request.abortReason,
            stage: "execution",
            started: true,
          };
        }
        sendResponse(frame, channel, { error, fallback });
      } else {
        sendResponse(frame, channel, { payload });
      }
    };

    const handler = handlerMap.get(`${frame.service}.${frame.method}`);
    if (typeof handler !== "function") {
      finish(protocolError("unsupported", `Unsupported method ${frame.service}.${frame.method}`, {
        stage: "admission",
        started: false,
      }));
      return;
    }
    let result;
    try {
      result = handlerContext.run({
        requestId: frame.requestId,
        deadline: frame.deadline,
      }, () => handler(frame.payload ?? null, context));
    } catch (error) {
      finish(error);
      return;
    }
    if (channel === "sync") {
      if (isThenable(result)) {
        Promise.resolve(result).catch(() => {});
        finish(protocolError("invalid_request", "A synchronous handler returned a Promise", {
          stage: "execution",
          started: true,
        }));
        return;
      }
      finish(undefined, result);
      return;
    }
    Promise.resolve(result).then(
      payload => finish(undefined, payload),
      error => finish(error),
    );
  }

  function handleFrame(frame, channel) {
    if (frame.v !== 1 || frame.worker !== worker || frame.epoch !== epoch) {
      throw protocolError("invalid_request", "Frame identity does not match this endpoint", {
        stage: "admission",
        started: false,
      });
    }
    switch (frame.kind) {
      case "response": {
        if (channel === "sync") {
          if (syncPending.has(frame.requestId)) syncResponses.set(frame.requestId, frame);
          return;
        }
        const request = pending.get(frame.requestId);
        if (!request) return;
        pending.delete(frame.requestId);
        clearTimeout(request.timer);
        request.signal?.removeEventListener("abort", request.onAbort);
        if (frame.status === "ok") request.resolve(frame.payload ?? null);
        else if (frame.status === "error") request.reject(remoteError(frame.error));
        else throw protocolError("invalid_request", "Response has an invalid status", {
          stage: "admission",
          started: false,
        });
        return;
      }
      case "request":
        startRequest(frame, channel);
        return;
      case "cancel": {
        if (frame.reason !== undefined && !CANCEL_REASONS.has(frame.reason)) {
          throw protocolError("invalid_request", "Cancel reason must be cancelled or deadline_exceeded", {
            stage: "admission",
            started: false,
          });
        }
        const request = active.get(frame.requestId);
        if (!request) return;
        request.abortRequest(frame.reason ?? "cancelled");
        return;
      }
      case "bye":
        loseTransport(null);
        return;
      default:
        throw protocolError("invalid_request", `Unsupported frame kind ${frame.kind}`, {
          stage: "admission",
          started: false,
        });
    }
  }

  function receiveSyncPacket(packet) {
    receiveSyncMessage(packet.message);
  }

  function receiveSyncMessage(message) {
    if (message?.type === "frame") {
      try {
        handleFrame(message.frame, "sync");
      } catch (error) {
        loseTransport(error);
      }
    } else if (message?.type === "error") {
      loseTransport(protocolError("internal", message.error ?? "Sync I/O worker failed", {
        stage: "transport",
        started: false,
      }));
    } else if (message?.type === "close") {
      loseTransport(null);
    }
  }

  async function openSync() {
    const channel = new MessageChannel();
    syncPort = channel.port1;
    syncSignal = new Int32Array(new SharedArrayBuffer(4));
    syncWorker = new Worker(new URL("./sync-worker.mjs", import.meta.url), {
      workerData: {
        socketPath: syncSocketPath,
        signal: syncSignal.buffer,
        port: channel.port2,
        hello: {
          ...common,
          kind: "hello",
          token,
          pid: process.pid,
          channel: "sync",
        },
      },
      transferList: [channel.port2],
    });
    syncWorker.on("error", error => loseTransport(error));
    syncWorker.on("exit", () => {
      if (!closed) loseTransport(null);
    });
    await new Promise((resolve, reject) => {
      const settle = callback => {
        syncPort.off("message", onPacket);
        syncWorker.off("error", onError);
        syncWorker.off("exit", onExit);
        callback();
      };
      const onPacket = message => {
        if (message?.type === "ready") settle(resolve);
        else if (message?.type === "error") {
          settle(() => reject(new Error(message.error ?? "Sync I/O worker failed")));
        }
      };
      const onError = error => settle(() => reject(error));
      const onExit = () => settle(() => reject(new Error("Sync I/O worker exited before ready")));
      syncPort.on("message", onPacket);
      syncWorker.on("error", onError);
      syncWorker.on("exit", onExit);
    });
    syncReady = true;
    syncPort.on("message", receiveSyncMessage);
  }

  function request(service, method, payload, optionsOrVersion = {}, explicitVersion) {
    let call;
    try {
      validateAddress(service, method);
      call = normalizeCall(optionsOrVersion, explicitVersion, handlerContext.getStore());
    } catch (error) {
      return Promise.reject(error);
    }
    if (call.signal?.aborted) return Promise.reject(abortError(call.signal.reason));
    if (closed) {
      return Promise.reject(protocolError("binding_retired", "Endpoint is closed", {
        stage: "transport",
        started: false,
      }));
    }
    return new Promise((resolve, reject) => {
      const requestId = randomUUID();
      const entry = {
        resolve,
        reject,
        signal: call.signal,
        timer: undefined,
        onAbort: undefined,
      };
      const settleLocally = (error, reason) => {
        if (!pending.delete(requestId)) return;
        clearTimeout(entry.timer);
        entry.signal?.removeEventListener("abort", entry.onAbort);
        bestEffort(() => sendControl({ kind: "cancel", requestId, reason }));
        reject(error);
      };
      entry.onAbort = () => settleLocally(abortError(entry.signal.reason), "cancelled");
      pending.set(requestId, entry);
      if (call.deadline !== undefined) {
        entry.timer = setTimeout(() => {
          settleLocally(protocolError("deadline_exceeded", `Request ${requestId} timed out`, {
            stage: "execution",
            started: true,
          }), "deadline_exceeded");
        }, Math.max(0, call.deadline - Date.now()));
      }
      call.signal?.addEventListener("abort", entry.onAbort, { once: true });
      try {
        sendControl({
          kind: "request",
          requestId,
          ...(call.parentRequestId === undefined ? {} : { parentRequestId: call.parentRequestId }),
          service,
          method,
          version: call.version,
          payload: payload ?? null,
          ...(call.deadline === undefined ? {} : { deadline: call.deadline }),
        });
      } catch (error) {
        pending.delete(requestId);
        clearTimeout(entry.timer);
        call.signal?.removeEventListener("abort", entry.onAbort);
        reject(error);
      }
    });
  }

  function requestSync(service, method, payload, optionsOrVersion = {}, explicitVersion) {
    validateAddress(service, method);
    const call = normalizeCall(optionsOrVersion, explicitVersion, handlerContext.getStore());
    if (call.signal?.aborted) throw abortError(call.signal.reason);
    if (!syncSocketPath) {
      throw protocolError("dependency_unavailable", "No sync socket was configured", {
        stage: "admission",
        started: false,
      });
    }
    if (closed || !syncReady) {
      throw protocolError("binding_retired", "Sync channel is closed", {
        stage: "transport",
        started: false,
      });
    }
    const requestId = randomUUID();
    syncPending.add(requestId);
    syncPort.off("message", receiveSyncMessage);
    try {
      writeSync({
        kind: "request",
        requestId,
        ...(call.parentRequestId === undefined ? {} : { parentRequestId: call.parentRequestId }),
        service,
        method,
        version: call.version,
        payload: payload ?? null,
        ...(call.deadline === undefined ? {} : { deadline: call.deadline }),
        sync: true,
      });
      let observed = Atomics.load(syncSignal, 0);
      while (true) {
        if (call.signal?.aborted) {
          bestEffort(() => writeSync({ kind: "cancel", requestId, reason: "cancelled" }));
          throw abortError(call.signal.reason);
        }
        const response = syncResponses.get(requestId);
        if (response) {
          syncResponses.delete(requestId);
          if (response.status === "ok") return response.payload ?? null;
          if (response.status === "error") throw remoteError(response.error);
          throw protocolError("invalid_request", "Response has an invalid status", {
            stage: "admission",
            started: false,
          });
        }
        if (closed) {
          throw protocolError("outcome_unknown", "Endpoint closed during a synchronous request", {
            stage: "transport",
            started: true,
          });
        }
        const remaining = call.deadline === undefined ? 10_000 : call.deadline - Date.now();
        if (remaining <= 0) {
          bestEffort(() => writeSync({ kind: "cancel", requestId, reason: "deadline_exceeded" }));
          throw protocolError("deadline_exceeded", `Synchronous request ${requestId} timed out`, {
            stage: "execution",
            started: true,
          });
        }
        const packet = receiveMessageOnPort(syncPort);
        if (packet) {
          receiveSyncPacket(packet);
          observed = Atomics.load(syncSignal, 0);
          continue;
        }
        const current = Atomics.load(syncSignal, 0);
        if (current !== observed) {
          observed = current;
          continue;
        }
        Atomics.wait(syncSignal, 0, observed, remaining);
        observed = Atomics.load(syncSignal, 0);
      }
    } finally {
      syncPending.delete(requestId);
      syncResponses.delete(requestId);
      if (!closed && syncPending.size === 0) syncPort.on("message", receiveSyncMessage);
    }
  }

  function close() {
    if (closePromise) return closePromise;
    closePromise = (async () => {
      if (!closed) {
        bestEffort(() => sendControl({ kind: "bye" }));
        if (syncReady) bestEffort(() => writeSync({ kind: "bye" }));
      }
      cleanup(null);
      control?.destroy();
      if (syncWorker) {
        try {
          await syncWorker.terminate();
        } catch {
          // Worker termination is idempotent during transport failure.
        }
      }
      syncPort?.close();
    })();
    return closePromise;
  }

  control = new ControlConnection(
    socketPath,
    frame => {
      try {
        handleFrame(frame, "control");
      } catch (error) {
        loseTransport(error);
      }
    },
    error => loseTransport(error),
  );
  try {
    await control.open();
    if (syncSocketPath) await openSync();
  } catch (error) {
    await close();
    throw error;
  }

  const endpoint = {
    identity,
    request,
    requestSync,
    close,
    // Invoke a local callback (e.g. an external event emitter's reference)
    // without inheriting an AsyncLocalStorage request that has already ended.
    runWithoutRequestContext(callback) {
      return handlerContext.run(undefined, callback);
    },
    runWithRequestContext(context, callback) {
      return handlerContext.run(context, callback);
    },
    [kEndpointState]: {
      handlers: handlerMap,
      addCloseListener(listener) {
        if (closed) listener(null);
        else closeListeners.add(listener);
      },
    },
  };
  try {
    if (ready) await ready;
    control.send({
      ...common,
      kind: "hello",
      token,
      pid: process.pid,
      channel: "control",
    });
    return endpoint;
  } catch (error) {
    await close();
    throw error;
  }
}
