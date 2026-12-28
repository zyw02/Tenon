import { mkdtemp, rm } from "node:fs/promises";
import net from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Worker } from "node:worker_threads";
import { connectEndpoint } from "../endpoint.mjs";

export class TestHost {
  static async create() {
    const directory = await mkdtemp(join(tmpdir(), "aios-interop-node-"));
    return new TestHost(directory);
  }

  constructor(directory) {
    this.directory = directory;
    this.workers = new Map();
    this.services = new Map();
    this.pending = new Map();
    this.grants = new Map();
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
    if (value.$aiosRef && typeof value.$aiosRef === "object") {
      const tag = value.$aiosRef;
      if (tag.owner === source && tag.owner !== target) {
        this.grants.set(`${tag.owner}\0${tag.ownerEpoch}\0${tag.token}`, target);
      }
    }
    for (const item of Object.values(value)) this.#walkReferences(item, source, target);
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
      this.#send(route.caller, route.channel, frame);
      return;
    }
    if (frame.kind === "cancel") {
      const route = this.pending.get(frame.requestId);
      if (route && route.caller === source) this.#send(route.provider, route.channel, frame);
      return;
    }
    if (frame.kind !== "request") return;
    let provider;
    if (frame.service === "interop.reference") {
      const tag = frame.payload?.reference ?? frame.payload?.references?.[0];
      const key = tag ? `${tag.owner}\0${tag.ownerEpoch}\0${tag.token}` : "";
      provider = frame.method === "signalAbort" ? this.grants.get(key) : tag?.owner;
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
    if (!this.#send(provider, channel, frame)) {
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

export async function createSyncProviderPair(t, { handlersA = new Map() } = {}) {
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
  const provider = new Worker(new URL("./sync-provider.mjs", import.meta.url), {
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
