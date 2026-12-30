import { mkdtemp, rm } from "node:fs/promises";
import net from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Worker } from "node:worker_threads";
import { connectEndpoint } from "../endpoint.mjs";

export class TestHost {
  static async create() {
    const directory = await mkdtemp(join(tmpdir(), "unified-adapter-interop-node-"));
    return new TestHost(directory);
  }

  constructor(directory) {
    this.directory = directory;
    this.workers = new Map();
    this.services = new Map();
    this.pending = new Map();
    this.grants = new Map();
    this.abortedSignals = new Set();
    this.releaseFailures = 0;
    this.releaseFailureCode = "dependency_unavailable";
    this.invokeFailures = 0;
    this.invokeFailureCode = "dependency_unavailable";
    this.invokeFailureMethod = "done.then";
    this.servers = [];
    this.sockets = new Set();
    this.received = [];
  }

  async addWorker(worker, epoch, token = `token-${worker}`) {
    const entry = { worker, epoch, token, control: undefined, sync: undefined };
    this.workers.set(worker, entry);
    for (const channel of ["control", "sync"]) {
      const socketPath = join(this.directory, `${worker}-${channel}.sock`);
      const server = net.createServer(socket => this.#accept(entry, channel, socket));
      await new Promise((resolve, reject) => {
        server.once("error", reject);
        server.listen(socketPath, resolve);
      });
      entry[`${channel}Path`] = socketPath;
      this.servers.push(server);
    }
    return entry;
  }

  provide(service, worker) {
    this.services.set(service, worker);
  }

  options(worker) {
    const entry = this.workers.get(worker);
    return {
      worker,
      socketPath: entry.controlPath,
      syncSocketPath: entry.syncPath,
      token: entry.token,
    };
  }

  #accept(entry, channel, socket) {
    this.sockets.add(socket);
    socket.on("close", () => {
      this.sockets.delete(socket);
      if (entry[channel] === socket) entry[channel] = undefined;
    });
    let input = "";
    let greeted = false;
    socket.on("data", chunk => {
      input += chunk.toString("utf8");
      while (true) {
        const newline = input.indexOf("\n");
        if (newline < 0) return;
        const line = input.slice(0, newline);
        input = input.slice(newline + 1);
        if (!line) continue;
        let frame;
        try {
          frame = JSON.parse(line);
        } catch {
          socket.destroy();
          return;
        }
        if (!greeted) {
          if (frame.kind !== "hello" || frame.worker !== entry.worker || frame.epoch !== entry.epoch
            || frame.token !== entry.token || frame.channel !== channel) {
            socket.destroy();
            return;
          }
          greeted = true;
          entry[channel] = socket;
          continue;
        }
        this.#route(entry, channel, frame);
      }
    });
    socket.on("error", () => {});
  }

  #send(worker, channel, frame) {
    const entry = this.workers.get(worker);
    const socket = entry?.[channel];
    if (!socket || socket.destroyed) return false;
    const targetFrame = { ...frame, v: 1, worker, epoch: entry.epoch };
    socket.write(`${JSON.stringify(targetFrame)}\n`);
    return true;
  }

  #walkReferences(value, source, target) {
    if (!value || typeof value !== "object") return;
    const record = tag => {
      if (tag && typeof tag.owner === "string" && tag.owner === source && tag.owner !== target) {
        const key = `${tag.owner}\0${tag.ownerEpoch}\0${tag.token}`;
        let grantees = this.grants.get(key);
        if (!grantees) {
          grantees = new Set();
          this.grants.set(key, grantees);
        }
        grantees.add(target);
      }
    };
    if (value.$aiosRef && typeof value.$aiosRef === "object") record(value.$aiosRef);
    if (typeof value.kind === "string" && typeof value.owner === "string" && value.snapshot) {
      for (const entry of Object.values(value.snapshot)) {
        if (entry && typeof entry === "object" && entry.r) record(entry.r);
      }
    }
    for (const item of Object.values(value)) this.#walkReferences(item, source, target);
  }

  grantTotal() {
    let total = 0;
    for (const grantees of this.grants.values()) total += grantees.size;
    return total;
  }

  failNextReleases(count = 1, code = "dependency_unavailable") {
    this.releaseFailures += count;
    this.releaseFailureCode = code;
  }

  clearReleaseFailures() {
    this.releaseFailures = 0;
    this.releaseFailureCode = "dependency_unavailable";
  }

  failNextInvokes(count = 1, code = "dependency_unavailable", method = "done.then") {
    this.invokeFailures += count;
    this.invokeFailureCode = code;
    this.invokeFailureMethod = method;
  }

  #upgradeAbortedTags(value) {
    if (!value || typeof value !== "object") return value;
    if (Array.isArray(value)) return value.map(item => this.#upgradeAbortedTags(item));
    const tag = value.$aiosRef;
    if (tag && typeof tag === "object" && tag.kind === "signal"
      && this.abortedSignals.has(`${tag.owner}\0${tag.ownerEpoch}\0${tag.token}`)) {
      return {
        ...Object.fromEntries(Object.entries(value).map(([key, item]) => [key, this.#upgradeAbortedTags(item)])),
        $aiosRef: { ...tag, aborted: true },
      };
    }
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, this.#upgradeAbortedTags(item)]));
  }

  async injectFrame(worker, frame, channel = "control") {
    const deadline = Date.now() + 2_000;
    while (!this.#send(worker, channel, frame)) {
      if (Date.now() >= deadline) return false;
      await new Promise(resolve => setTimeout(resolve, 1));
    }
    return true;
  }

  #route(sourceEntry, channel, frame) {
    const source = sourceEntry.worker;
    this.received.push({ source, channel, frame: { ...frame } });
    if (frame.kind === "bye") {
      this.#send(source, channel, { kind: "bye" });
      return;
    }
    if (frame.kind === "response") {
      const route = this.pending.get(frame.requestId);
      if (!route || route.provider !== source) return;
      this.pending.delete(frame.requestId);
      this.#walkReferences(frame.payload, source, route.caller);
      this.#send(route.caller, route.channel, {
        ...frame,
        payload: this.#upgradeAbortedTags(frame.payload),
      });
      return;
    }
    if (frame.kind === "cancel") {
      const route = this.pending.get(frame.requestId);
      if (route && route.caller === source) this.#send(route.provider, route.channel, frame);
      return;
    }
    if (frame.kind !== "request") return;
    if (this.invokeFailures > 0 && frame.service === "interop.reference"
      && frame.method === "invoke" && frame.payload?.method === this.invokeFailureMethod) {
      this.invokeFailures -= 1;
      const code = this.invokeFailureCode;
      if (this.invokeFailures === 0) this.invokeFailureCode = "dependency_unavailable";
      this.#send(source, channel, {
        kind: "response",
        requestId: frame.requestId,
        status: "error",
        error: {
          code,
          message: `Injected test invoke failure (${code})`,
          stage: "transport",
          started: false,
        },
      });
      return;
    }
    if (frame.service === "interop.reference" && frame.method === "release") {
      if (this.releaseFailures > 0) {
        this.releaseFailures -= 1;
        const code = this.releaseFailureCode;
        if (this.releaseFailures === 0) this.releaseFailureCode = "dependency_unavailable";
        this.#send(source, channel, {
          kind: "response",
          requestId: frame.requestId,
          status: "error",
          error: {
            code,
            message: `Injected test release failure (${code})`,
            stage: "transport",
            started: false,
          },
        });
        return;
      }
      const references = Array.isArray(frame.payload?.references)
        ? frame.payload.references
        : [frame.payload?.reference];
      for (const entry of references) {
        const tag = entry?.$aiosRef ?? entry;
        if (!tag) continue;
        const key = `${tag.owner}\0${tag.ownerEpoch}\0${tag.token}`;
        const grantees = this.grants.get(key);
        if (!grantees) continue;
        if (source === tag.owner) grantees.clear();
        else grantees.delete(source);
        if (grantees.size === 0) this.grants.delete(key);
      }
    }
    let provider;
    if (frame.service === "interop.reference") {
      const tag = frame.payload?.reference ?? frame.payload?.references?.[0];
      const key = tag ? `${tag.owner}\0${tag.ownerEpoch}\0${tag.token}` : "";
      if (frame.method === "signalAbort" && source === tag?.owner) {
        this.abortedSignals.add(key);
        provider = [...(this.grants.get(key) ?? [])].find(grantee => grantee !== source);
        if (!provider) {
          this.#send(source, channel, {
            kind: "response",
            requestId: frame.requestId,
            status: "ok",
            payload: { handled: "ignored" },
          });
          return;
        }
      } else {
        provider = tag?.owner;
      }
    } else {
      provider = this.services.get(frame.service);
    }
    if (!provider || !this.workers.has(provider)) {
      this.#send(source, channel, {
        kind: "response",
        requestId: frame.requestId,
        status: "error",
        error: {
          code: "dependency_unavailable",
          message: `No test route for ${frame.service}.${frame.method}`,
          stage: "admission",
          started: false,
        },
      });
      return;
    }
    this.pending.set(frame.requestId, { caller: source, provider, channel });
    this.#walkReferences(frame.payload, source, provider);
    const forwarded = frame.service === "interop.reference" && frame.method === "signalAbort"
      ? frame
      : { ...frame, payload: this.#upgradeAbortedTags(frame.payload) };
    if (!this.#send(provider, channel, forwarded)) {
      this.pending.delete(frame.requestId);
      this.#send(source, channel, {
        kind: "response",
        requestId: frame.requestId,
        status: "error",
        error: {
          code: "dependency_unavailable",
          message: `Provider ${provider} is disconnected`,
          stage: "transport",
          started: false,
        },
      });
    }
  }

  async close() {
    for (const socket of this.sockets) socket.destroy();
    await Promise.all(this.servers.map(server => new Promise(resolve => server.close(resolve))));
    await rm(this.directory, { recursive: true, force: true });
  }
}

async function connectWithEpoch(options, epoch, handlers, onClose) {
  const previous = process.env.AIOS_INTEROP_EPOCH;
  process.env.AIOS_INTEROP_EPOCH = String(epoch);
  try {
    return await connectEndpoint({ ...options, handlers, onClose });
  } finally {
    if (previous === undefined) delete process.env.AIOS_INTEROP_EPOCH;
    else process.env.AIOS_INTEROP_EPOCH = previous;
  }
}

export async function createSyncProviderPair(t, {
  handlersA = new Map(),
  providerUrl = new URL("./sync-provider.mjs", import.meta.url),
} = {}) {
  const hostWorker = new Worker(new URL("./host-worker.mjs", import.meta.url));
  const rpcPending = new Map();
  let nextRpcId = 1;
  const options = await new Promise((resolve, reject) => {
    const onMessage = message => {
      if (message?.type !== "ready") return;
      hostWorker.off("message", onMessage);
      resolve(message);
    };
    hostWorker.on("message", onMessage);
    hostWorker.once("error", reject);
  });
  hostWorker.on("message", message => {
    const pending = rpcPending.get(message?.id);
    if (!pending) return;
    rpcPending.delete(message.id);
    pending.resolve(message);
  });
  const rpc = (op, body = {}) => new Promise((resolve, reject) => {
    const id = nextRpcId++;
    rpcPending.set(id, { resolve, reject });
    hostWorker.postMessage({ id, op, ...body });
  });
  const host = {
    provide(service, worker) {
      return rpc("provide", { service, worker });
    },
    async cancels() {
      return (await rpc("cancels")).value;
    },
    async close() {
      await rpc("close");
      await hostWorker.terminate();
    },
  };
  const a = await connectWithEpoch(options.optionsA, 11, handlersA);
  const provider = new Worker(providerUrl, {
    workerData: { options: options.optionsB, epoch: 22 },
  });
  await new Promise((resolve, reject) => {
    const onMessage = message => {
      if (message?.type !== "ready") return;
      provider.off("message", onMessage);
      resolve();
    };
    const onError = error => reject(error);
    provider.on("message", onMessage);
    provider.once("error", onError);
  });
  t.after(async () => {
    await a.close();
    await provider.terminate();
    await host.close();
  });
  return { host, a, provider };
}

export async function createEndpointPair(t, {
  handlersA = new Map(),
  handlersB = new Map(),
  onCloseA,
  onCloseB,
} = {}) {
  const host = await TestHost.create();
  await host.addWorker("a", 11);
  await host.addWorker("b", 22);
  const a = await connectWithEpoch(host.options("a"), 11, handlersA, onCloseA);
  const b = await connectWithEpoch(host.options("b"), 22, handlersB, onCloseB);
  t.after(async () => {
    await Promise.all([a.close(), b.close()]);
    await host.close();
  });
  return { host, a, b, handlersA, handlersB };
}
