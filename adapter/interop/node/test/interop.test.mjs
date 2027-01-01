import assert from "node:assert/strict";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";
import test from "node:test";
import {
  snapshotReference,
  createValueCodec,
  createServiceProxy,
  describeService,
  endpointReferenceStats,
} from "../proxy.mjs";
import { errorObject, remoteError } from "../protocol.mjs";
import { createEndpointPair, createSyncProviderPair } from "./host.mjs";

const TEST_OPTIONS = { timeout: 5_000, concurrency: false };

async function waitFor(predicate, timeoutMs = 2_000) {
  const end = Date.now() + timeoutMs;
  while (!await predicate()) {
    if (Date.now() >= end) throw new Error("Timed out waiting for test condition");
    await delay(2);
  }
}

test("protocol error metadata preserves bounded domain fields across hops without spoofing codes", TEST_OPTIONS, () => {
  const domainError = Object.assign(new Error("missing file"), {
    name: "FsError",
    code: "FS_NOT_FOUND",
  });
  const wire = errorObject(domainError);
  assert.equal(wire.code, "internal");
  assert.equal(wire.name, "FsError");
  assert.equal(wire.domainCode, "FS_NOT_FOUND");

  const remote = remoteError(wire);
  assert.equal(remote.code, "internal");
  assert.equal(remote.name, "Error");
  assert.equal(remote.domainName, "FsError");
  assert.equal(remote.domainCode, "FS_NOT_FOUND");

  const forwardedWire = errorObject(remote);
  assert.equal(forwardedWire.code, "internal");
  assert.equal(forwardedWire.name, "FsError");
  assert.equal(forwardedWire.domainCode, "FS_NOT_FOUND");
  const secondRemote = remoteError(forwardedWire);
  assert.equal(secondRemote.name, "Error");
  assert.equal(secondRemote.domainName, "FsError");
  assert.equal(secondRemote.domainCode, "FS_NOT_FOUND");

  const fallback = errorObject(domainError, { code: "permission_denied", started: false });
  assert.equal(fallback.code, "permission_denied");
  assert.equal(fallback.domainCode, "FS_NOT_FOUND");

  for (const protocolCode of ["cancelled", "permission_denied", "outcome_unknown"]) {
    const spoof = remoteError({
      code: "internal",
      domainCode: protocolCode,
      name: "FsError",
      message: "domain failure",
    });
    assert.equal(spoof.code, "internal");
    assert.equal(spoof.name, "Error");
    assert.equal(spoof.domainName, "FsError");
    assert.equal("domainCode" in spoof, false);
  }

  const oversized = errorObject(Object.assign(new Error("oversized"), {
    name: "N".repeat(4096),
    domainCode: "C".repeat(4096),
  }));
  assert.equal("name" in oversized, false);
  assert.equal("domainCode" in oversized, false);

  const cancelled = remoteError({ code: "cancelled", name: "AbortError", message: "cancelled" });
  assert.equal(cancelled.name, "AbortError");
  assert.equal(cancelled.code, "cancelled");
  const permission = remoteError({
    code: "permission_denied",
    name: "FsError",
    domainCode: "FS_NOT_FOUND",
    message: "denied",
  });
  assert.equal(permission.name, "Error");
  assert.equal(permission.code, "permission_denied");
});

test("codec decodeError restores native errors on async and sync reference calls", TEST_OPTIONS, async t => {
  const { a, b } = await createEndpointPair(t);
  class FakeDomainError extends Error {
    constructor(message, code) {
      super(message);
      this.name = "FakeDomainError";
      this.code = code;
    }
  }
  const domainFailure = () => Object.assign(new Error("domain boom"), {
    name: "FakeDomainError",
    code: "FAKE_DOMAIN",
  });
  const decodeError = error => error?.code === "internal"
    && error?.domainName === "FakeDomainError" && error?.domainCode === "FAKE_DOMAIN"
    ? new FakeDomainError(error.message, error.domainCode)
    : error;
  const aCodec = createValueCodec(a, { decodeError });
  const bCodec = createValueCodec(b);

  const asyncCallback = aCodec.decode(bCodec.encode(async () => {
    throw domainFailure();
  }));
  await assert.rejects(asyncCallback(), error => {
    assert.ok(error instanceof FakeDomainError);
    assert.equal(error.name, "FakeDomainError");
    assert.equal(error.code, "FAKE_DOMAIN");
    assert.equal(error.message, "domain boom");
    return true;
  });

  const syncCodec = createValueCodec({
    identity: { worker: "sync-consumer", epoch: 1 },
    request() { return Promise.resolve(null); },
    requestSync() {
      throw remoteError(errorObject(domainFailure()));
    },
  }, { decodeError });
  const syncCallback = syncCodec.decode({
    $aiosRef: {
      kind: "callback",
      owner: "sync-provider",
      ownerEpoch: 2,
      token: "sync-callback",
      sync: true,
    },
  });
  assert.throws(() => syncCallback(), error => {
    assert.ok(error instanceof FakeDomainError);
    assert.equal(error.code, "FAKE_DOMAIN");
    return true;
  });
});

test("async and sync calls carry versions, deadlines, and BigInt values", TEST_OPTIONS, async t => {
  const { host, a } = await createSyncProviderPair(t);
  await host.provide("meta", "b");

  const short = await a.request("meta", "inspect", { value: 1 }, "2.0");
  assert.equal(short.version, "2.0");
  assert.equal(short.sync, false);
  const full = await a.request("meta", "inspect", { value: 2 }, {
    timeoutMs: 1_000,
    parentRequestId: "parent-request",
  }, "3.0");
  assert.deepEqual(full, {
    payload: { value: 2 },
    version: "3.0",
    parentRequestId: "parent-request",
    hasDeadline: true,
    sync: false,
  });
  const sync = a.requestSync("meta", "inspect", null, { timeoutMs: 1_000 }, "4.0");
  assert.equal(sync.version, "4.0");
  assert.equal(sync.sync, true);

  await host.provide("math", "b");
  const descriptor = describeService("math", {
    double() {},
  }, { syncMethods: ["double"] });
  const math = createServiceProxy(a, descriptor);
  assert.equal(math.double(4n), 8n);
});

test("async nested requests inherit their parent id and earliest deadline", TEST_OPTIONS, async t => {
  const { host, a, b, handlersA, handlersB } = await createEndpointPair(t);
  handlersA.set("leaf.async", (payload, context) => ({
    parentRequestId: context.parentRequestId,
    deadline: context.deadline,
  }));
  handlersB.set("nested.async", async (payload, context) => {
    await delay(0);
    return {
      outerRequestId: context.requestId,
      outerDeadline: context.deadline,
      nested: await b.request("leaf", "async", null, { timeoutMs: 5_000 }),
      shortNested: await b.request("leaf", "async", null, { timeoutMs: 50 }),
    };
  });
  host.provide("nested", "b");
  host.provide("leaf", "a");
  const result = await a.request("nested", "async", null, { timeoutMs: 1_000 });
  assert.equal(result.nested.parentRequestId, result.outerRequestId);
  assert.equal(result.nested.deadline, result.outerDeadline);
  assert.equal(result.shortNested.parentRequestId, result.outerRequestId);
  assert.ok(result.shortNested.deadline < result.outerDeadline);
});

test("references return to their owner and remote proxies retain their tags", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  let originalCallback;
  handlersB.set("refs.roundtrip", payload => {
    const decoded = bCodec.decode(payload);
    assert.deepEqual(bCodec.encode(decoded.callback), payload.callback);
    return bCodec.encode(decoded);
  });
  handlersB.set("refs.call", async payload => {
    const callback = bCodec.decode(payload);
    return bCodec.encode(await callback(3n));
  });
  handlersB.set("refs.echo", payload => bCodec.encode(bCodec.decode(payload)));
  class Counter {
    value = 0n;
    add(amount) {
      this.value += amount;
      return this.value;
    }
  }
  handlersB.set("refs.makeCounter", () => bCodec.encode(new Counter()));
  host.provide("refs", "b");

  originalCallback = async value => value * 2n;
  const encoded = aCodec.encode({ callback: originalCallback });
  assert.equal(encoded.callback.$aiosRef.owner, "a");
  assert.equal(encoded.callback.$aiosRef.ownerEpoch, 11);
  const roundtrip = aCodec.decode(await a.request("refs", "roundtrip", encoded));
  assert.strictEqual(roundtrip.callback, originalCallback);
  assert.equal(aCodec.decode(await a.request("refs", "call", aCodec.encode(originalCallback))), 6n);

  const counter = aCodec.decode(await a.request("refs", "makeCounter", null));
  assert.equal(await counter.add(4n), 4n);
  assert.equal(await counter.add(3n), 7n);
  const returnedTag = aCodec.encode(counter);
  assert.equal(returnedTag.$aiosRef.owner, "b");
  assert.equal(returnedTag.$aiosRef.ownerEpoch, 22);
  assert.strictEqual(aCodec.decode(returnedTag), counter);

  const collision = { $aiosBigInt: "not-a-wire-bigint" };
  const encodedCollision = aCodec.encode(collision);
  assert.equal(encodedCollision.$aiosRef.kind, "handle");
  const returnedCollision = aCodec.decode(await a.request("refs", "echo", encodedCollision));
  assert.strictEqual(returnedCollision, collision);
});

test("projected handle snapshots preserve data reads and original method identity", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b, {
    referenceSnapshot(path, value) {
      if (path.at(-1) !== "agent") return undefined;
      return {
        id: value.id,
        "options.subagentDepth": value.options.subagentDepth,
        "session.id": value.session.id,
        "session.header": { ...value.session.header },
      };
    },
  });
  class Agent {
    id = "agent-real";
    options = {};
    session = {
      id: "session-real",
      header: { id: "session-real", cwd: "/work", delegationDepth: 1 },
      append: event => `${this.session.id}:${event}`,
    };
  }
  handlersB.set("refs.makeAgent", () => bCodec.encode({ agent: new Agent() }));
  host.provide("refs", "b");

  const { agent } = aCodec.decode(await a.request("refs", "makeAgent", null));
  assert.equal(agent.id, "agent-real");
  assert.equal(agent.options.subagentDepth, undefined);
  assert.equal(agent.session.id, "session-real");
  assert.equal(agent.session.header.cwd, "/work");
  assert.equal(agent.session.header.delegationDepth, 1);
  assert.equal(await agent.session.append("todo"), "session-real:todo");
  const returned = aCodec.encode(agent);
  assert.equal(returned.$aiosRef.owner, "b");
  assert.strictEqual(aCodec.decode(returned), agent);
});

test("forced plain-object handles preserve nested property paths and explicit release", TEST_OPTIONS, async t => {
  const { host, a, b } = await createEndpointPair(t);
  await host.provide("refs", "b");
  const child = { value: 41 };
  const root = { kind: "forced-handle", label: "root", child };
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b, {
    isHandle: (_path, value) => value?.kind === "forced-handle",
    referenceSnapshot: (_path, value) => value?.kind === "forced-handle" ? { label: value.label } : undefined,
  });
  const handle = aCodec.decode(bCodec.encode(root));
  assert.equal(handle.label, "root");
  const nested = handle.child;
  const roundTrip = bCodec.decode(aCodec.encode({ nested }));
  assert.strictEqual(roundTrip.nested, child);
  assert.throws(
    () => aCodec.decode({ $aiosRef: bCodec.encode(root).$aiosRef, $aiosPath: ["__proto__"] }),
    error => error.code === "invalid_request",
  );
  const before = endpointReferenceStats(b);
  assert.ok(before.localReferences >= 1);
  assert.equal(await aCodec.releaseReference(handle), true);
  assert.equal(await aCodec.releaseReference(handle), false, "an already confirmed release is idempotent");
  assert.equal(endpointReferenceStats(b).localReferences, before.localReferences - 1);
});

test("opt-in strong handle pins and drainReleases retry without stale rejected promises", TEST_OPTIONS, async t => {
  const execTag = {
    kind: "handle", owner: "b", ownerEpoch: 22, token: "exec-pin-1", sync: false,
    snapshot: { callId: { v: "call-pin-1" } },
  };
  const tag = (token) => ({
    kind: "handle", owner: "b", ownerEpoch: 22, token, sync: false,
  });
  const outcome = code => Object.assign(new Error(`injected ${code} release`), { code });
  let releaseAttempts = 0;
  let releaseImpl = async () => ({ released: 1 });
  const fakeEndpoint = {
    identity: { worker: "a", epoch: 11 },
    request(service, method, payload) {
      assert.equal(service, "interop.reference");
      assert.equal(method, "release");
      releaseAttempts += 1;
      return Promise.resolve().then(() => releaseImpl(payload.references[0]));
    },
    requestSync() { throw new Error("unexpected sync request"); },
  };
  const codec = createValueCodec(fakeEndpoint, {
    retainRemoteHandle: tagValue => tagValue.kind === "handle"
      && typeof tagValue.snapshot?.callId?.v === "string",
  });
  t.after(() => codec.dispose());

  const pinned = codec.decode({ $aiosRef: execTag });
  assert.strictEqual(codec.decode({ $aiosRef: execTag }), pinned);
  assert.equal(codec.referenceStats().pinnedRemoteHandles, 1);
  const nested = codec.decode({ $aiosRef: execTag, $aiosPath: ["session"] });
  assert.deepEqual(codec.encode(nested).$aiosPath, ["session"]);
  assert.equal(codec.encode(nested).$aiosRef.token, execTag.token);

  const ordinary = codec.decode({ $aiosRef: tag("ordinary-handle") });
  assert.equal(codec.referenceStats().pinnedRemoteHandles, 1, "ordinary handles are not pinned");

  releaseImpl = async () => { throw outcome("outcome_unknown"); };
  const failedRelease = codec.releaseReference(pinned);
  assert.ok(failedRelease instanceof Promise);
  await assert.rejects(failedRelease, /injected outcome_unknown/);
  let stats = codec.referenceStats();
  assert.equal(stats.pinnedRemoteHandles, 1, "failed release must retain strong pin");
  assert.equal(stats.failedReleases, 1);
  assert.equal(stats.pendingReleases, 0);
  assert.strictEqual(codec.decode({ $aiosRef: execTag }), pinned, "failed release must retain cache entry");
  assert.match(codec.releaseDiagnostics()[0].message, /outcome_unknown/);

  // First drain retries once and also fails; the next drain must issue a new request,
  // not reuse the stale rejected Promise from either prior attempt.
  await assert.rejects(codec.drainReleases(), /release/);
  assert.equal(codec.referenceStats().pinnedRemoteHandles, 1);
  assert.equal(releaseAttempts, 2);
  releaseImpl = async () => ({ released: 1 });
  assert.equal(await codec.drainReleases(), true);
  assert.equal(releaseAttempts, 3, "second drain issued a fresh release attempt");
  stats = codec.referenceStats();
  assert.equal(stats.pinnedRemoteHandles, 0);
  assert.equal(stats.failedReleases, 0);
  assert.equal(codec.releaseDiagnostics().length, 0);
  const redecoded = codec.decode({ $aiosRef: execTag });
  assert.notStrictEqual(redecoded, pinned, "confirmed release drops cached proxy");
  assert.equal(await codec.releaseReference(redecoded), true);

  // binding_retired confirms the remote side already withdrew the handle.
  releaseImpl = async () => { throw outcome("binding_retired"); };
  const retiredProxy = codec.decode({ $aiosRef: tag("retired-handle") });
  assert.equal(await codec.releaseReference(retiredProxy), false);
  assert.equal(codec.referenceStats().failedReleases, 0);

  // Ordinary unpinned handle failures do not become strong pins, and recover via drain.
  releaseImpl = async () => { throw outcome("dependency_unavailable"); };
  await assert.rejects(codec.releaseReference(ordinary), /dependency_unavailable/);
  assert.equal(codec.referenceStats().pinnedRemoteHandles, 0);
  releaseImpl = async () => ({ released: 1 });
  await codec.drainReleases();

  const unpinnedOnDispose = codec.decode({ $aiosRef: execTag });
  assert.equal(codec.referenceStats().pinnedRemoteHandles, 1);
  codec.dispose();
  assert.equal(codec.referenceStats().pinnedRemoteHandles, 0);
  assert.equal(await codec.releaseReference(unpinnedOnDispose), false);
});

test("snapshot signal references are live AbortSignals and clean up on confirmed release", TEST_OPTIONS, async t => {
  let startedResolve;
  const started = new Promise(resolve => { startedResolve = resolve; });
  let receivedExec;
  const execute = async (_args, exec) => {
    receivedExec = exec;
    const initial = {
      isSignal: exec.signal instanceof AbortSignal,
      sameSignal: exec.signal === exec.signal,
      aborted: exec.signal.aborted,
      throwIfAbortedType: typeof exec.signal.throwIfAborted,
    };
    startedResolve(initial);
    await new Promise(resolve => {
      if (exec.signal.aborted === true) resolve();
      else exec.signal.addEventListener("abort", resolve, { once: true });
    });
    return exec.signal.aborted === true ? "observed-live-abort" : "wrong-abort-state";
  };
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const controller = new AbortController();
  class ExecutionFixture {
    constructor() {
      this.kind = "exec-fixture";
      this.signal = controller.signal;
    }
  }
  const bCodec = createValueCodec(b, {
    cleanupSignals: true,
    isHandle: (_path, value) => value instanceof ExecutionFixture,
    referenceSnapshot(path, value, exportReference) {
      if (!(value instanceof ExecutionFixture)) return undefined;
      return { signal: snapshotReference(exportReference(value.signal, "signal")) };
    },
  });
  handlersB.set("exec.invoke", async payload => {
    const callback = bCodec.decode(payload);
    return callback({ files: [] }, new ExecutionFixture());
  });
  host.provide("exec", "b");
  const invokeExec = aCodec.encode(execute);

  const warmA = aCodec.referenceStats();
  const warmB = bCodec.referenceStats();
  const running = a.request("exec", "invoke", invokeExec, { timeoutMs: 5_000 });
  // A executes asynchronously on the same process; startInfo resolves only once
  // the callback is registered and waiting for abort.
  const initial = await started;
  assert.equal(initial.isSignal, true, "exec.signal must be a real local AbortSignal");
  assert.equal(initial.sameSignal, true, "exec.signal snapshot reference resolves stably");
  assert.equal(initial.aborted, false, "exec.signal starts unaborted");
  assert.equal(initial.throwIfAbortedType, "function");
  controller.abort("mid-run-owner-abort");
  assert.equal(await running, "observed-live-abort");
  assert.equal(receivedExec.signal.aborted, true, "released signal stays observably aborted on retained handle");
  assert.throws(() => receivedExec.signal.throwIfAborted());

  assert.equal(await aCodec.releaseReference(receivedExec), true);
  await aCodec.drainReleases();
  assert.equal(aCodec.referenceStats().remoteSignals, warmA.remoteSignals, "confirmed release drops remote signal cache");
  assert.equal(bCodec.referenceStats().localSignals, warmB.localSignals, "confirmed release drops owner signal tag");
  assert.equal(bCodec.referenceStats().localReferences, warmB.localReferences);

  const signalTag = bCodec.encode(new ExecutionFixture()).$aiosRef.snapshot.signal.r;
  for (const badEntry of [
    { r: "not-a-tag" },
    { r: { ...signalTag, kind: "callback" } },
    { r: signalTag, v: 1 },
  ]) {
    assert.throws(
      () => aCodec.decode({ $aiosRef: { ...bCodec.encode(new ExecutionFixture()).$aiosRef, snapshot: { bad: badEntry } } }),
      error => error.code === "invalid_request",
    );
  }
  const ordinary = aCodec.decode({
    $aiosRef: { ...bCodec.encode(new ExecutionFixture()).$aiosRef, snapshot: { nested: { v: { r: "literal" } } } },
  });
  assert.deepEqual(ordinary.nested, { r: "literal" });
});

test("per-method sync rules do not widen asynchronous handle defaults", TEST_OPTIONS, async t => {
  const { host, a } = await createSyncProviderPair(t, {
    providerUrl: new URL("./method-sync-provider.mjs", import.meta.url),
  });
  const aCodec = createValueCodec(a, { isMethodSync: method => method === "session.append" });
  host.provide("refs", "b");
  const owner = aCodec.decode(await a.request("refs", "makeOwner", null));
  const appended = owner.session.append("todo");
  assert.equal(appended, "committed:todo");
  assert.equal(appended instanceof Promise, false);
  const pending = owner.session.readEvents();
  assert.equal(pending instanceof Promise, true);
  assert.deepEqual(await pending, ["later"]);
});

test("sync invocation rejects a method declared asynchronous before side effects", TEST_OPTIONS, () => {
  const endpoint = {
    identity: { worker: "b", epoch: 22 },
    request() { return Promise.resolve(null); },
    requestSync() { throw new Error("not used"); },
  };
  const codec = createValueCodec(endpoint, {
    isSync: true,
    isMethodSync: method => method === "session.append",
  });
  let calls = 0;
  class Owner {
    session = {
      readEvents() {
        calls += 1;
        return ["must-not-run"];
      },
    };
  }
  const tag = codec.encode(new Owner()).$aiosRef;
  assert.throws(
    () => codec.invokeLocalSync({
      reference: tag,
      method: "session.readEvents",
      args: [],
    }, { sync: true }),
    /asynchronous method cannot be invoked on the sync channel/,
  );
  assert.equal(calls, 0);
});

test("path-sensitive sync tags preserve async execute and encode ToolExecution values", TEST_OPTIONS, () => {
  const calls = [];
  const endpoint = {
    identity: { worker: "local", epoch: 1 },
    request() { return Promise.resolve(null); },
    requestSync(service, method, payload) {
      calls.push({ service, method, payload });
      return null;
    },
  };
  const directCodec = createValueCodec(endpoint, {
    isSync: path => path.at(-1) !== "execute",
  });
  const sharedCallback = () => {};
  const direct = directCodec.encode({ execute: sharedCallback, render: sharedCallback });
  assert.equal(direct.execute.$aiosRef.sync, false);
  assert.equal(direct.render.$aiosRef.sync, true);
  assert.notEqual(direct.execute.$aiosRef.token, direct.render.$aiosRef.token);
  const plain = directCodec.decode(directCodec.encode({ host: undefined, items: [undefined] }));
  assert.equal(Object.hasOwn(plain, "host"), false);
  assert.equal(plain.host, undefined);
  assert.deepEqual(plain.items, [null]);

  const outputMethods = [
    "render",
    "presentationMeta",
    "presentCall",
    "presentResult",
    "isConcurrencySafe",
    "projectContent",
    "finalizeContent",
    "resolveHost",
  ];
  const isSync = path => {
    if (path[0] === "tools") return path.at(-1) !== "execute";
    return path[0] === "output" && outputMethods.includes(path[1]);
  };
  const tools = createServiceProxy(endpoint, describeService("tools", {
    register() {},
  }, { syncMethods: ["register"] }), { isSync });
  const execute = () => {};
  const marker = Symbol("execution-marker");
  assert.strictEqual(directCodec.decode(directCodec.encode(marker)), marker);
  tools.register({ execute, host: undefined, items: [undefined], marker });
  const registration = calls[0].payload.args[0];
  assert.equal(registration.execute.$aiosRef.sync, false);
  assert.equal(registration.marker.$aiosRef.kind, "handle");
  assert.equal(registration.marker.$aiosRef.sync, true);
  assert.equal(Object.hasOwn(registration, "host"), false);
  assert.deepEqual(registration.items, [null]);

  const output = createServiceProxy(endpoint, describeService("output",
    Object.fromEntries(outputMethods.map(name => [name, () => {}])),
    { syncMethods: outputMethods }), { isSync });
  for (const method of outputMethods) output[method](() => {});
  const outputCalls = calls.filter(call => call.service === "output");
  assert.deepEqual(outputCalls.map(call => call.method), outputMethods);
  for (const call of outputCalls) assert.equal(call.payload.args[0].$aiosRef.sync, true);
});

test("terminal-like values preserve async promises and nested sync methods", TEST_OPTIONS, async t => {
  const { host, a } = await createSyncProviderPair(t);
  await host.provide("terminal", "b");
  const terminal = createServiceProxy(a, describeService("terminal", {
    startSend() {},
    owner() {},
  }, { syncMethods: ["startSend", "owner"] }));
  const operation = terminal.startSend();
  assert.deepEqual(operation.readOutput(), { delta: "chunk", truncated: false });
  assert.deepEqual(await operation.done, { viewport: "done" });
  const owner = terminal.owner();
  let disposed = "";
  const disposer = owner.ctx.effect(value => { disposed = value; });
  assert.equal(typeof disposer, "function");
  assert.equal(disposer(), "released");
  assert.equal(disposed, "disposed");
  assert.throws(() => owner.ctx.constructor(), error => error.code === "invalid_request");
});

test("sync render executes a nested sync callback while the caller waits", TEST_OPTIONS, async t => {
  const { host, a, provider } = await createSyncProviderPair(t);
  const requestIds = [];
  provider.on("message", message => {
    if (message?.type === "requestId") requestIds.push(message.value);
  });
  await host.provide("output", "b");
  const output = createServiceProxy(a, describeService("output", {
    render() {},
  }, { syncMethods: ["render"] }));

  const first = output.render(value => value, "ok");
  assert.equal(first, "rendered:ok");
  assert.equal(output.render(value => value.toUpperCase(), "again"), "rendered:AGAIN");
  await delay(0);
  assert.notEqual(requestIds[0], requestIds[1]);
  assert.throws(
    () => output.render(async value => value, "bad"),
    error => error.code === "invalid_request" && /Promise/.test(error.message),
  );
});

test("sync nested requests inherit their parent id and earliest deadline", TEST_OPTIONS, async t => {
  const handlersA = new Map();
  const { host, a } = await createSyncProviderPair(t, { handlersA });
  handlersA.set("leaf.sync", (payload, context) => ({
    parentRequestId: context.parentRequestId,
    deadline: context.deadline,
  }));
  await host.provide("outer", "b");
  await host.provide("leaf", "a");
  const result = a.requestSync("outer", "sync", null, { timeoutMs: 1_000 });
  assert.equal(result.nested.parentRequestId, result.outerRequestId);
  assert.equal(result.nested.deadline, result.outerDeadline);
});

test("sync timeout ignores a late response and keeps subsequent ids independent", TEST_OPTIONS, async t => {
  const { host, a } = await createSyncProviderPair(t);
  await host.provide("meta", "b");
  assert.throws(
    () => a.requestSync("meta", "delayed", null, { timeoutMs: 10 }),
    error => error.code === "deadline_exceeded",
  );
  await delay(100);
  const healthy = a.requestSync("meta", "inspect", null, { timeoutMs: 1_000 }, "5.0");
  assert.equal(healthy.version, "5.0");
  assert.equal(healthy.sync, true);
});

test("timeout sends cancel and a late response does not poison the channel", TEST_OPTIONS, async t => {
  const { host, a, handlersB } = await createEndpointPair(t);
  let observeCancel;
  const cancelled = new Promise(resolve => { observeCancel = resolve; });
  handlersB.set("slow.reply", (payload, context) => new Promise(resolve => {
    context.signal.addEventListener("abort", () => observeCancel(context.signal.reason.code), { once: true });
    setTimeout(() => resolve({ late: true }), 60);
  }));
  handlersB.set("slow.healthy", payload => payload);
  host.provide("slow", "b");

  await assert.rejects(
    a.request("slow", "reply", null, { timeoutMs: 10 }),
    error => error.code === "deadline_exceeded",
  );
  assert.equal(await cancelled, "deadline_exceeded");
  await waitFor(() => host.received.some(entry => entry.source === "a" && entry.frame.kind === "cancel"));
  const cancelFrame = host.received.find(entry => entry.source === "a" && entry.frame.kind === "cancel");
  assert.equal(cancelFrame?.frame.reason, "deadline_exceeded");
  await delay(90);
  assert.deepEqual(await a.request("slow", "healthy", { still: "open" }), { still: "open" });
});

test("AbortSignal cancellation settles locally and aborts the remote handler", TEST_OPTIONS, async t => {
  const { host, a, handlersB } = await createEndpointPair(t);
  let observeCancel;
  const cancelled = new Promise(resolve => { observeCancel = resolve; });
  handlersB.set("work.wait", (payload, context) => new Promise((resolve, reject) => {
    context.signal.addEventListener("abort", () => {
      observeCancel(context.signal.reason.code);
      reject(context.signal.reason);
    }, { once: true });
  }));
  handlersB.set("work.healthy", () => "healthy");
  host.provide("work", "b");
  const controller = new AbortController();
  const pending = a.request("work", "wait", null, {
    signal: controller.signal,
    timeoutMs: 1_000,
  });
  setTimeout(() => controller.abort(), 10);
  await assert.rejects(pending, error => error.name === "AbortError" && error.code === "cancelled");
  assert.equal(await cancelled, "cancelled");
  await waitFor(() => host.received.some(entry => entry.source === "a" && entry.frame.kind === "cancel"));
  const cancelFrame = host.received.find(entry => entry.source === "a" && entry.frame.kind === "cancel");
  assert.equal(cancelFrame?.frame.reason, "cancelled");
  await delay(20);
  assert.equal(await a.request("work", "healthy", null), "healthy");
});

test("cancel reasons preserve terminal codes in both arrival orders and legacy frames", TEST_OPTIONS, async t => {
  const { host, a, handlersB } = await createEndpointPair(t);
  const entries = new Map();
  handlersB.set("race.wait", (payload, context) => {
    let reject;
    const done = new Promise((resolve, rejectPromise) => {
      reject = rejectPromise;
    });
    let markAborted;
    const aborted = new Promise(resolve => { markAborted = resolve; });
    context.signal.addEventListener("abort", markAborted, { once: true });
    entries.set(context.requestId, { context, reject, aborted });
    return done;
  });
  handlersB.set("race.healthy", () => "healthy");
  host.provide("race", "b");

  const responseFor = requestId => host.received.find(entry => entry.source === "b"
    && entry.frame.kind === "response" && entry.frame.requestId === requestId)?.frame;
  const injectRequest = async (requestId, timeoutMs) => {
    assert.equal(await host.injectFrame("b", {
      kind: "request",
      requestId,
      service: "race",
      method: "wait",
      version: "1",
      payload: null,
      deadline: Date.now() + timeoutMs,
      sync: false,
    }), true);
  };
  const drainInbound = async afterId => {
    const barrierId = `${afterId}-barrier`;
    assert.equal(await host.injectFrame("b", {
      kind: "request",
      requestId: barrierId,
      service: "race",
      method: "healthy",
      version: "1",
      payload: null,
      sync: false,
    }), true);
    await waitFor(() => responseFor(barrierId));
  };
  const finishAndReadCode = async (requestId, entry) => {
    entry.reject(entry.context.signal.reason);
    await waitFor(() => responseFor(requestId));
    assert.equal(responseFor(requestId).status, "error");
    return responseFor(requestId).error.code;
  };

  // A forwarded deadline cancel arrives while the provider's own timer is later.
  const cancelDeadlineId = "cancel-deadline-before-local-deadline";
  await injectRequest(cancelDeadlineId, 2_000);
  await waitFor(() => entries.has(cancelDeadlineId));
  await host.injectFrame("b", { kind: "cancel", requestId: cancelDeadlineId, reason: "deadline_exceeded" });
  const first = entries.get(cancelDeadlineId);
  await first.aborted;
  assert.equal(first.context.signal.reason.code, "deadline_exceeded");
  // Later cancels, including explicit and legacy frames, cannot rewrite the cause.
  await host.injectFrame("b", { kind: "cancel", requestId: cancelDeadlineId, reason: "cancelled" });
  await host.injectFrame("b", { kind: "cancel", requestId: cancelDeadlineId });
  await drainInbound(cancelDeadlineId);
  assert.equal(first.context.signal.reason.code, "deadline_exceeded");
  assert.equal(await finishAndReadCode(cancelDeadlineId, first), "deadline_exceeded");

  // The provider's local deadline wins before a delayed explicit/legacy cancel.
  const localDeadlineId = "local-deadline-before-delayed-cancel";
  await injectRequest(localDeadlineId, 40);
  await waitFor(() => entries.has(localDeadlineId));
  const second = entries.get(localDeadlineId);
  await second.aborted;
  assert.equal(second.context.signal.reason.code, "deadline_exceeded");
  await host.injectFrame("b", { kind: "cancel", requestId: localDeadlineId, reason: "cancelled" });
  await host.injectFrame("b", { kind: "cancel", requestId: localDeadlineId });
  await drainInbound(localDeadlineId);
  assert.equal(second.context.signal.reason.code, "deadline_exceeded");
  assert.equal(await finishAndReadCode(localDeadlineId, second), "deadline_exceeded");

  for (const [requestId, reason] of [
    ["explicit-cancellation", "cancelled"],
    ["legacy-explicit-cancellation", undefined],
  ]) {
    await injectRequest(requestId, 2_000);
    await waitFor(() => entries.has(requestId));
    const frame = { kind: "cancel", requestId };
    if (reason !== undefined) frame.reason = reason;
    await host.injectFrame("b", frame);
    const entry = entries.get(requestId);
    await entry.aborted;
    assert.equal(entry.context.signal.reason.code, "cancelled");
    assert.equal(await finishAndReadCode(requestId, entry), "cancelled");
  }

  // Late cancels for completed ids and live traffic leave both channels healthy.
  await host.injectFrame("b", { kind: "cancel", requestId: localDeadlineId });
  assert.equal(await a.request("race", "healthy", null), "healthy");
});

test("invalid cancel reasons fail closed without harming the peer channel", TEST_OPTIONS, async t => {
  for (const reason of ["deadline", null, 7, { code: "cancelled" }]) {
    let notifyClose;
    const closed = new Promise(resolve => { notifyClose = resolve; });
    const { host, b } = await createEndpointPair(t, {
      onCloseB: error => notifyClose(error),
    });
    assert.equal(await host.injectFrame("b", {
      kind: "cancel",
      requestId: "unknown-request-is-still-validated",
      reason,
    }), true);
    const error = await closed;
    assert.equal(error?.code, "invalid_request");
    await assert.rejects(b.request("race", "healthy", null), failure => failure.code === "binding_retired");
  }
});

test("sync timeout and AbortSignal send distinct bounded cancel reasons", TEST_OPTIONS, async t => {
  const { host, a } = await createSyncProviderPair(t);
  await host.provide("meta", "b");
  assert.throws(
    () => a.requestSync("meta", "delayed", null, { timeoutMs: 10 }),
    error => error.code === "deadline_exceeded",
  );
  await waitFor(async () => (await host.cancels()).length >= 1);

  const abortAt = Date.now() + 20;
  const signal = {
    get aborted() { return Date.now() >= abortAt; },
    addEventListener() {},
    removeEventListener() {},
  };
  assert.throws(
    () => a.requestSync("meta", "delayed", null, { timeoutMs: 1_000, signal }),
    error => error.code === "cancelled" && error.name === "AbortError",
  );
  await waitFor(async () => (await host.cancels()).length >= 2);
  const cancels = await host.cancels();
  assert.deepEqual(cancels.map(frame => frame.reason), ["deadline_exceeded", "cancelled"]);
  assert.equal(a.requestSync("meta", "inspect", null, { timeoutMs: 1_000 }).hasDeadline, true);
});

test("owner abort notifications outlive the request that triggers cancellation", TEST_OPTIONS, async t => {
  const { host, a, b, handlersA, handlersB } = await createEndpointPair(t);
  const owner = createValueCodec(a);
  const peer = createValueCodec(b);
  const controller = new AbortController();
  let remoteSignal;
  handlersB.set("signals.capture", payload => {
    remoteSignal = peer.decode(payload);
    return null;
  });
  handlersA.set("control.cancel", (_, context) => {
    controller.abort();
    return context.deadline;
  });
  host.provide("signals", "b");
  host.provide("control", "a");
  await a.request("signals", "capture", owner.encode(controller.signal));

  // The host may retire this short RPC before it routes the notification.
  const aborted = once(remoteSignal, "abort");
  const deadline = await b.request("control", "cancel", null, { timeoutMs: 1_000 });
  await aborted;
  const { frame } = host.received.find(({ source, frame }) => source === "a"
    && frame.service === "interop.reference" && frame.method === "signalAbort");
  assert.equal(frame.parentRequestId, undefined);
  assert.ok(Number.isSafeInteger(frame.deadline) && frame.deadline > deadline);
  assert.equal(peer.referenceStats().remoteSignals, 0);
});

test("AbortSignal references propagate abort and ignore duplicate notification", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  let remoteSignal;
  handlersB.set("signals.capture", payload => {
    remoteSignal = bCodec.decode(payload).signal;
    return null;
  });
  host.provide("signals", "b");
  const controller = new AbortController();
  await a.request("signals", "capture", aCodec.encode({ signal: controller.signal }));
  assert.equal(remoteSignal.aborted, false);
  createValueCodec(a);
  createValueCodec(b);
  assert.deepEqual(endpointReferenceStats(a), {
    localReferences: 1,
    remoteReferences: 0,
    localSignals: 1,
    remoteSignals: 0,
    pinnedRemoteHandles: 0,
    pendingReleases: 0,
    failedReleases: 0,
    failedAbortSignals: 0,
  });
  assert.deepEqual(endpointReferenceStats(b), {
    localReferences: 0,
    remoteReferences: 1,
    localSignals: 0,
    remoteSignals: 1,
    pinnedRemoteHandles: 0,
    pendingReleases: 0,
    failedReleases: 0,
    failedAbortSignals: 0,
  });
  const aborted = once(remoteSignal, "abort");
  controller.abort();
  await aborted;
  assert.equal(remoteSignal.aborted, true);
  assert.equal(aCodec.referenceStats().remoteSignals, 0);
  assert.equal(aCodec.referenceStats().remoteReferences, 0);
  assert.equal(bCodec.referenceStats().remoteSignals, 0);
  assert.equal(bCodec.referenceStats().remoteReferences, 0);
  assert.deepEqual(bCodec.invokeLocal({
    reference: aCodec.encode(controller.signal).$aiosRef,
  }, { method: "signalAbort" }), { handled: "ignored" });
});

test("callback cancellation aborts the derived argument signal", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a, { cleanupSignals: true });
  const bCodec = createValueCodec(b, { cleanupSignals: true });
  let observeAbort;
  const aborted = new Promise(resolve => { observeAbort = resolve; });
  handlersB.set("work.callback", async (payload, context) => {
    const callback = bCodec.decode(payload);
    await callback(context.signal);
  });
  host.provide("work", "b");
  const controller = new AbortController();
  const pending = a.request("work", "callback", aCodec.encode(signal => {
    return new Promise((resolve, reject) => {
      signal.addEventListener("abort", () => {
        observeAbort("cancelled");
        reject(signal.reason);
      }, { once: true });
    });
  }), { signal: controller.signal, timeoutMs: 1_000 });
  setTimeout(() => controller.abort(Object.assign(new Error("cancelled"), { code: "cancelled" })), 10);
  await assert.rejects(pending);
  assert.equal(await aborted, "cancelled");
});

test("release revokes both the owner object and its remote grant", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  const callback = value => value + 1;
  const reference = aCodec.encode(callback).$aiosRef;
  handlersB.set("refs.register", () => bCodec.encode({ registered: true }));
  host.provide("refs", "b");
  await a.request("refs", "register", reference);
  await b.request("interop.reference", "invoke", {
    reference,
    method: null,
    args: [1],
  });
  await b.request("interop.reference", "release", { references: [reference] });
  await assert.rejects(b.request("interop.reference", "invoke", {
    reference,
    method: null,
    args: [2],
  }), error => error.code === "binding_retired");
});

test("close rejects pending work, runs cleanup once, and prevents new calls", TEST_OPTIONS, async t => {
  let closeCount = 0;
  const { host, a, handlersB } = await createEndpointPair(t, {
    onCloseA: () => { closeCount += 1; },
  });
  handlersB.set("pending.wait", () => new Promise(() => {}));
  host.provide("pending", "b");
  const pending = a.request("pending", "wait", null, { timeoutMs: 1_000 });
  const rejection = assert.rejects(pending, error => error.code === "outcome_unknown");
  await delay(10);
  await a.close();
  await rejection;
  await a.close();
  assert.equal(closeCount, 1);
  await assert.rejects(a.request("pending", "wait", null), error => error.code === "binding_retired");
});

test("endpoint codecs preserve identity across service boundaries", TEST_OPTIONS, async t => {
  const { a, b } = await createEndpointPair(t);
  const ownerCodec = createValueCodec(b);
  const toolsCodec = createValueCodec(a);
  const directoryCodec = createValueCodec(a);
  const agent = new (class ReactLoopAgentFixture {
    ensureDirectory() { return "/workspace"; }
  })();
  const exported = ownerCodec.encode(agent);
  const remoteAgent = directoryCodec.decode(exported);
  assert.notStrictEqual(remoteAgent, agent);
  assert.deepEqual(toolsCodec.encode(remoteAgent), exported);
  assert.strictEqual(ownerCodec.decode(toolsCodec.encode(remoteAgent)), agent);
  assert.strictEqual(agent.ensureDirectory(), "/workspace");
});

test("endpoint codecs share canonical local handle tags owned until owner release", TEST_OPTIONS, async t => {
  const { a, b } = await createEndpointPair(t);
  const firstOwnerCodec = createValueCodec(a);
  const secondOwnerCodec = createValueCodec(a);
  const consumerCodec = createValueCodec(b);
  const target = new (class CanonicalTarget {
    ping(value) { return `pong:${value}`; }
  })();
  const firstWire = firstOwnerCodec.encode(target);
  const secondWire = secondOwnerCodec.encode(target);
  assert.equal(firstWire.$aiosRef.token, secondWire.$aiosRef.token,
    "all codecs on one endpoint reuse one canonical local tag per object/kind/sync");
  const remoteOne = consumerCodec.decode(firstWire);
  const remoteTwo = consumerCodec.decode(secondWire);
  assert.strictEqual(remoteOne, remoteTwo);
  assert.equal(await remoteOne.ping("one"), "pong:one");

  // Disposing a non-owning codec must not strip the owning codec's local tag.
  secondOwnerCodec.dispose();
  assert.equal(firstOwnerCodec.encode(target).$aiosRef.token, firstWire.$aiosRef.token);
  assert.equal(await remoteOne.ping("two"), "pong:two");
  assert.equal(firstOwnerCodec.referenceStats().localReferences, 1);
});

test("callback signal cleanup is scoped and shares derived clones", TEST_OPTIONS, async t => {
  const { a, b } = await createEndpointPair(t);
  const aCodec = createValueCodec(a, { cleanupSignals: true });
  const bCodec = createValueCodec(b, { cleanupSignals: true });
  const reference = aCodec.encode(async (left, right) => {
    assert.strictEqual(left.signal, right.signal, "shared options must share one derived signal");
    await delay(20);
    return left.signal.aborted;
  }).$aiosRef;
  const callback = bCodec.decode({ $aiosRef: reference });
  const parent = new AbortController();
  const options = { signal: parent.signal };
  const result = await callback(options, options);
  assert.equal(result, false);
  assert.equal(parent.signal.aborted, false, "cleanup must not abort the parent execution");

  const shortParent = new AbortController();
  const longParent = new AbortController();
  const short = callback({ signal: shortParent.signal }, { signal: shortParent.signal });
  const long = callback({ signal: longParent.signal }, { signal: longParent.signal });
  await short;
  assert.equal(shortParent.signal.aborted, false);
  assert.equal(longParent.signal.aborted, false, "a short callback must not abort a concurrent one");
  await long;
  assert.equal(aCodec.referenceStats().localSignals, 0);
  assert.equal(bCodec.referenceStats().localSignals, 0);
  assert.equal(aCodec.referenceStats().remoteSignals, 0);
  assert.equal(bCodec.referenceStats().remoteSignals, 0);
});


test("pre-aborted and abort-before-first-grant signals decode synchronously aborted", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  host.provide("signals", "b");

  handlersB.set("signals.observe", payload => {
    const decoded = bCodec.decode(payload);
    return {
      pre: decoded.pre.aborted,
      nested: decoded.nested.signal.aborted,
      token: bCodec.encode(decoded.pre).$aiosRef.token,
      owner: bCodec.encode(decoded.pre).$aiosRef.owner,
    };
  });

  // Initially aborted signals carry aborted=true in the very first wire tag.
  const initial = new AbortController();
  initial.abort(new Error("already stopped"));
  const initialTag = aCodec.encode(initial.signal).$aiosRef;
  assert.equal(initialTag.aborted, true);
  const initialResult = await a.request("signals", "observe", aCodec.encode({
    pre: initial.signal,
    nested: { signal: initial.signal },
  }));
  assert.deepEqual(initialResult, {
    pre: true,
    nested: true,
    token: initialTag.token,
    owner: "a",
  });

  // Export first, abort while the host still has zero grants, and await the
  // explicit signalAbort response before sending any business request.
  const controller = new AbortController();
  const preEncoded = aCodec.encode({ pre: controller.signal, nested: { signal: controller.signal } });
  const tag = preEncoded.pre.$aiosRef;
  const key = `${tag.owner}\0${tag.ownerEpoch}\0${tag.token}`;
  assert.equal(tag.aborted, undefined);
  assert.equal(host.grants.has(key), false);

  controller.abort(new Error("stopped before grant"));
  const abortOutcome = await a.request("interop.reference", "signalAbort", { reference: tag }, {
    parentRequestId: null,
  });
  assert.deepEqual(abortOutcome, { handled: "ignored" });
  assert.equal(host.grants.has(key), false, "abort notification must not create a grant");
  assert.equal(host.abortedSignals.has(key), true);

  // Re-send the unchanged payload encoded before the abort (no re-encoding).
  const replayResult = await a.request("signals", "observe", preEncoded);
  assert.deepEqual(replayResult, { pre: true, nested: true, token: tag.token, owner: "a" });
  // Later owner exports reflect the monotonic state with canonical identity.
  const laterTag = aCodec.encode(controller.signal).$aiosRef;
  assert.equal(laterTag.aborted, true);
  assert.equal(laterTag.token, tag.token);
  assert.equal(laterTag.ownerEpoch, tag.ownerEpoch);
  assert.equal(bCodec.decode({ $aiosRef: laterTag }).aborted, true);
});

test("derived pre-aborted arguments and subsequent aborted=true tags update signals", TEST_OPTIONS, async t => {
  const { a, b } = await createEndpointPair(t);
  const aCodec = createValueCodec(a, { cleanupSignals: true });
  const bCodec = createValueCodec(b, { cleanupSignals: true });

  // B invokes A's callback; B derives a child signal from a pre-aborted parent.
  const callbackReference = aCodec.encode(options => options.signal.aborted).$aiosRef;
  const callback = bCodec.decode({ $aiosRef: callbackReference });
  const parent = new AbortController();
  parent.abort();
  const abortedInA = await callback({ signal: parent.signal });
  assert.equal(abortedInA, true, "pre-aborted derived argument is synchronously aborted in A");
  assert.equal(bCodec.referenceStats().localSignals, 0);

  // An already-decoded remote signal aborts when a later tag carries aborted=true.
  const live = new AbortController();
  const liveTag = aCodec.encode(live.signal).$aiosRef;
  const decodedSignal = bCodec.decode({ $aiosRef: liveTag });
  assert.equal(decodedSignal.aborted, false);
  const updated = bCodec.decode({ $aiosRef: { ...liveTag, aborted: true } });
  assert.strictEqual(updated, decodedSignal);
  assert.equal(decodedSignal.aborted, true);
  assert.equal(live.signal.aborted, false, "remote metadata update must not abort owner signal");

  // Malformed or misplaced aborted metadata fails closed without weakening
  // kind, sync, or epoch checks.
  assert.throws(() => bCodec.decode({ $aiosRef: { ...liveTag, aborted: "true" } }), error => error.code === "invalid_request");
  assert.throws(() => bCodec.decode({ $aiosRef: { ...liveTag, kind: "callback", aborted: true } }), error => error.code === "invalid_request");
  assert.throws(() => bCodec.decode({ $aiosRef: { ...liveTag, kind: "callback", aborted: false } }), error => error.code === "invalid_request");
  assert.throws(() => bCodec.decode({ $aiosRef: { ...liveTag, sync: "false", aborted: true } }), error => error.code === "invalid_request");
  assert.throws(() => bCodec.decode({ $aiosRef: { ...liveTag, ownerEpoch: 0, aborted: true } }), error => error.code === "invalid_request");
});

test("remote Promise await, then, catch, and finally restore exact baselines", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  host.provide("promises", "b");

  const unhandled = [];
  const onUnhandled = error => unhandled.push(error);
  process.on("unhandledRejection", onUnhandled);
  t.after(() => process.off("unhandledRejection", onUnhandled));

  const rejected = Promise.reject("native boom");
  rejected.catch(() => {});
  let remoteFulfilled;
  let remoteRejected;
  handlersB.set("promises.capture", payload => {
    const decoded = bCodec.decode(payload);
    remoteFulfilled = decoded.fulfilled;
    remoteRejected = decoded.rejected;
    return null;
  });
  await a.request("promises", "capture", aCodec.encode({
    fulfilled: Promise.resolve(21),
    rejected,
  }));
  const baselineA = aCodec.referenceStats();
  const baselineB = bCodec.referenceStats();
  const baselineGrants = host.grantTotal();
  assert.equal(baselineA.localReferences, 2);
  assert.equal(baselineB.remoteReferences, 2);
  assert.equal(baselineGrants, 2);

  // Repeated native await must not leak callbacks or grants.
  for (let index = 0; index < 5; index += 1) {
    assert.equal(await remoteFulfilled, 21);
    await bCodec.drainReleases();
    assert.deepEqual(aCodec.referenceStats(), baselineA);
    assert.deepEqual(bCodec.referenceStats(), baselineB);
    assert.equal(host.grantTotal(), baselineGrants);
  }

  // Fulfilled then, rejected catch, rejected then, and finally (both outcomes).
  assert.equal(await remoteFulfilled.then(value => value * 2), 42);
  const rejectionReason = promise => promise.then(() => {
    throw new Error("expected promise to reject");
  }, reason => reason);
  assert.equal(await remoteRejected.catch(() => "caught"), "caught");
  const thrown = await rejectionReason(remoteFulfilled.then(() => { throw new Error("thrown in continuation"); }));
  assert.equal(thrown.message, "thrown in continuation");
  assert.equal(await remoteFulfilled.finally(() => "ignored"), 21);
  assert.equal(await remoteRejected.then(null, () => "onrejected"), "onrejected");
  assert.equal((await rejectionReason(remoteRejected.finally(() => {}))).message, "native boom");
  await bCodec.drainReleases();
  assert.deepEqual(aCodec.referenceStats(), baselineA);
  assert.deepEqual(bCodec.referenceStats(), baselineB);
  assert.equal(host.grantTotal(), baselineGrants);

  // Each release batch contains deduplicated tags.
  const releases = host.received.filter(entry => entry.source === "b"
    && entry.frame.method === "release" && entry.frame.service === "interop.reference");
  assert.ok(releases.length > 0);
  for (const entry of releases) {
    assert.equal(entry.frame.kind, "request");
    assert.equal(entry.frame.parentRequestId, undefined, "release uses parentRequestId:null (independent)");
    assert.equal(typeof entry.frame.deadline, "number", "release has an independent bounded deadline");
    const tokens = entry.frame.payload.references.map(tag => `${tag.owner}:${tag.token}`);
    assert.equal(new Set(tokens).size, tokens.length);
  }
  await delay(20);
  assert.deepEqual(unhandled, []);
});

test("promise continuation callbacks are scoped per invocation while pending", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  host.provide("deferred", "b");

  let resolveFirst;
  let resolveSecond;
  const first = new Promise(resolve => { resolveFirst = resolve; });
  const second = new Promise(resolve => { resolveSecond = resolve; });
  let firstRemote;
  let secondRemote;
  handlersB.set("deferred.capture", payload => {
    const decoded = bCodec.decode(payload);
    firstRemote = decoded.first;
    secondRemote = decoded.second;
    return null;
  });
  await a.request("deferred", "capture", aCodec.encode({ first, second }));
  const baselineA = aCodec.referenceStats();
  const baselineB = bCodec.referenceStats();
  const baselineGrants = host.grantTotal();

  let sharedCalls = 0;
  const shared = value => {
    sharedCalls += 1;
    return value;
  };
  const callOne = firstRemote.then(shared);
  const callTwo = secondRemote.then(shared);
  // Merely returning from then() must not release the callbacks.
  await delay(30);
  assert.equal(sharedCalls, 0);
  assert.equal(bCodec.referenceStats().localReferences, baselineB.localReferences + 2);
  assert.equal(bCodec.referenceStats().failedReleases, 0);

  // Settle only the first continuation; the overlapping second invocation must
  // keep its own callback tag alive.
  resolveFirst("one");
  assert.equal(await callOne, "one");
  await bCodec.drainReleases();
  assert.equal(sharedCalls, 1);
  assert.equal(bCodec.referenceStats().localReferences, baselineB.localReferences + 1);
  // The still-pending second continuation retains its own remote cache entry.
  assert.equal(aCodec.referenceStats().remoteReferences, baselineA.remoteReferences + 1);
  assert.equal(aCodec.referenceStats().localReferences, baselineA.localReferences);

  resolveSecond("two");
  assert.equal(await callTwo, "two");
  await bCodec.drainReleases();
  assert.equal(sharedCalls, 2);
  assert.deepEqual(aCodec.referenceStats(), baselineA);
  assert.deepEqual(bCodec.referenceStats(), baselineB);
  assert.equal(host.grantTotal(), baselineGrants);
});

test("ordinary registration callbacks keep explicit lifetime until released", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  host.provide("handles", "b");

  let ownerProxy;
  const handle = {
    register(callback) {
      ownerProxy = callback;
      return "registered";
    },
  };
  let remoteHandle;
  handlersB.set("handles.bind", payload => {
    remoteHandle = bCodec.decode(payload).handle;
    return null;
  });
  await a.request("handles", "bind", aCodec.encode({ handle }));
  const baselineB = bCodec.referenceStats();
  const baselineGrants = host.grantTotal();

  const registration = value => `handled:${value}`;
  assert.equal(await remoteHandle.register(registration), "registered");
  await bCodec.drainReleases();
  assert.equal(bCodec.referenceStats().localReferences, baselineB.localReferences + 1);
  assert.ok(ownerProxy);
  assert.equal(await ownerProxy("fromA"), "handled:fromA", "registration callback remains live");

  // Explicit release restores the local baseline and host grants.
  await b.request("interop.reference", "release", { references: [bCodec.encode(registration).$aiosRef] }, {
    parentRequestId: null,
  });
  assert.equal(bCodec.referenceStats().localReferences, baselineB.localReferences);
  assert.equal(host.grantTotal(), baselineGrants);
});

test("failed continuation release retains records and drainReleases retries", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  host.provide("promises", "b");

  const unhandled = [];
  const onUnhandled = error => unhandled.push(error);
  process.on("unhandledRejection", onUnhandled);
  t.after(() => process.off("unhandledRejection", onUnhandled));

  let remotePromise;
  handlersB.set("promises.capture", payload => {
    remotePromise = bCodec.decode(payload).p;
    return null;
  });
  await a.request("promises", "capture", aCodec.encode({ p: Promise.resolve(10) }));
  const baselineA = aCodec.referenceStats();
  const baselineB = bCodec.referenceStats();
  const baselineGrants = host.grantTotal();

  host.failNextReleases(1);
  assert.equal(await remotePromise.then(value => value + 5), 15);
  await waitFor(() => {
    const stats = bCodec.referenceStats();
    return stats.failedReleases === 1 && stats.pendingReleases === 0;
  });
  assert.equal(bCodec.referenceStats().localReferences, baselineB.localReferences + 1);
  assert.equal(host.grantTotal(), baselineGrants + 1);
  assert.equal(endpointReferenceStats(b).failedReleases, 1);
  assert.equal(endpointReferenceStats(b).pendingReleases, 0);
  assert.deepEqual(aCodec.referenceStats(), baselineA);

  // A failed retry must be visible to callers as well as to diagnostics.
  host.failNextReleases(1);
  await assert.rejects(bCodec.drainReleases(), error =>
    error instanceof AggregateError && error.errors.some(cause => cause.code === "dependency_unavailable"));
  assert.equal(bCodec.referenceStats().pendingReleases, 0);
  assert.equal(bCodec.referenceStats().failedReleases, 1);
  assert.equal(bCodec.referenceStats().localReferences, baselineB.localReferences + 1);
  assert.equal(host.grantTotal(), baselineGrants + 1);

  // A subsequent drain retry restores every baseline.
  assert.equal(await bCodec.drainReleases(), true);
  assert.deepEqual(aCodec.referenceStats(), baselineA);
  assert.deepEqual(bCodec.referenceStats(), baselineB);
  assert.equal(host.grantTotal(), baselineGrants);

  // Rejected continuation and finally also clean up and survive failed release.
  host.failNextReleases(1);
  await assert.rejects(remotePromise.then(() => { throw new Error("reject callback"); }), /reject callback/);
  await bCodec.drainReleases();
  assert.equal(await remotePromise.finally(() => {}), 10);
  await bCodec.drainReleases();
  assert.deepEqual(aCodec.referenceStats(), baselineA);
  assert.deepEqual(bCodec.referenceStats(), baselineB);
  assert.equal(host.grantTotal(), baselineGrants);
  await delay(20);
  assert.deepEqual(unhandled, []);
});

test("handle then/catch/finally registration methods keep explicit callback lifetime", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  host.provide("handles", "b");

  const stored = {};
  const handle = {
    hooks: {
      then(callback) {
        stored.then = callback;
        return "then-registered";
      },
      catch(callback) {
        stored.catch = callback;
        return "catch-registered";
      },
      finally(callback) {
        stored.finally = callback;
        return "finally-registered";
      },
    },
  };
  let remoteHandle;
  handlersB.set("handles.bind", payload => {
    remoteHandle = bCodec.decode(payload).handle;
    return null;
  });
  await a.request("handles", "bind", aCodec.encode({ handle }));
  const baselineB = bCodec.referenceStats();
  const baselineGrants = host.grantTotal();

  const makeCallback = label => value => `${label}:${value}`;
  const callbacks = {
    then: makeCallback("then-cb"),
    catch: makeCallback("catch-cb"),
    finally: makeCallback("finally-cb"),
  };
  // Method names match isPromiseMethod (dotted ...then/...finally), but the tag
  // kind is handle, so callbacks must not be auto-released.
  assert.equal(await remoteHandle.hooks.then(callbacks.then), "then-registered");
  assert.equal(await remoteHandle.hooks.catch(callbacks.catch), "catch-registered");
  assert.equal(await remoteHandle.hooks.finally(callbacks.finally), "finally-registered");
  await bCodec.drainReleases();
  await delay(20);
  await bCodec.drainReleases();

  assert.equal(bCodec.referenceStats().localReferences, baselineB.localReferences + 3);
  assert.equal(bCodec.referenceStats().failedReleases, 0);
  assert.equal(bCodec.referenceStats().pendingReleases, 0);
  assert.equal(host.grantTotal(), baselineGrants + 3);
  assert.equal(await stored.then("1"), "then-cb:1");
  assert.equal(await stored.catch("2"), "catch-cb:2");
  assert.equal(await stored.finally("3"), "finally-cb:3");

  // Explicit release still works and restores baselines.
  const tags = Object.values(callbacks).map(fn => bCodec.encode(fn).$aiosRef);
  await b.request("interop.reference", "release", { references: tags }, { parentRequestId: null });
  assert.equal(bCodec.referenceStats().localReferences, baselineB.localReferences);
  assert.equal(host.grantTotal(), baselineGrants);
});

test("binding_retired during continuation release is treated as already withdrawn", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  host.provide("promises", "b");

  let remotePromise;
  handlersB.set("promises.capture", payload => {
    remotePromise = bCodec.decode(payload).p;
    return null;
  });
  await a.request("promises", "capture", aCodec.encode({ p: Promise.resolve(7) }));
  const baselineA = aCodec.referenceStats();
  const baselineB = bCodec.referenceStats();

  host.failNextReleases(1, "binding_retired");
  assert.equal(await remotePromise.then(value => value + 1), 8);
  await bCodec.drainReleases();

  // binding_retired must not leave a failed retry record or local leak, and
  // drainReleases must not keep retrying a withdrawn tag.
  assert.equal(await bCodec.drainReleases(), true);
  assert.deepEqual(aCodec.referenceStats(), baselineA);
  assert.deepEqual(bCodec.referenceStats(), baselineB);
  assert.equal(endpointReferenceStats(b).failedReleases, 0);

  host.failNextReleases(1, "binding_retired");
  await assert.rejects(remotePromise.then(() => { throw new Error("after retire"); }), /after retire/);
  await bCodec.drainReleases();
  assert.deepEqual(bCodec.referenceStats(), baselineB);
});

test("preserveUndefined encodes opt-in top-level undefined and rejects collision or non-enabled tags", TEST_OPTIONS, async t => {
  const { a, b } = await createEndpointPair(t);
  const aCodec = createValueCodec(a, { preserveUndefined: true });
  const bCodec = createValueCodec(b, { preserveUndefined: true });
  const plainCodec = createValueCodec(a);

  const wireUndefined = aCodec.encode(undefined);
  assert.deepEqual(wireUndefined, { $aiosUndefined: true });
  assert.equal(bCodec.decode(wireUndefined), undefined);
  assert.equal(bCodec.decode(aCodec.encode(null)), null);
  assert.throws(() => plainCodec.decode(wireUndefined), error => error.code === "invalid_request");
  assert.throws(() => bCodec.decode({ $aiosUndefined: true, extra: 1 }), error => error.code === "invalid_request");
  assert.throws(() => bCodec.decode({ $aiosUndefined: "yes" }), error => error.code === "invalid_request");

  const collision = { $aiosUndefined: true, label: "user-data" };
  const collisionWire = aCodec.encode(collision);
  assert.equal(collisionWire.$aiosRef?.kind, "handle");
  assert.equal(collisionWire.$aiosUndefined, undefined);
  assert.equal(aCodec.decode(collisionWire), collision);
});

test("cleanupHandleMethods cleans only selected async handle methods and preserves parent signals", TEST_OPTIONS, async t => {
  const { a, b } = await createEndpointPair(t);
  const options = {
    cleanupHandleMethods: method => method === "list" || method === "get",
    isMethodSync: method => (method === "list" || method === "get" ? false : undefined),
  };
  const aCodec = createValueCodec(a, options);
  const bCodec = createValueCodec(b, options);
  class ScopeAgent {}
  class Provider {
    async list(opts) {
      await delay(5);
      return { signalAbortedDuringCall: opts?.signal?.aborted ?? false };
    }
    async get(opts) {
      await delay(5);
      return { ok: true, hadScope: Boolean(opts?.scope) };
    }
    async other() {
      return { ok: true };
    }
  }
  const handle = bCodec.decode(aCodec.encode(new Provider()));
  assert.deepEqual(await handle.get({}), { ok: true, hadScope: false });
  await delay(30);
  const baselineA = endpointReferenceStats(a);
  const baselineB = endpointReferenceStats(b);

  for (let index = 0; index < 4; index += 1) {
    const parent = new AbortController();
    const scope = new ScopeAgent();
    const result = await handle.list({ signal: parent.signal, scope });
    assert.equal(result.signalAbortedDuringCall, false);
    assert.equal((await handle.get({ signal: parent.signal, scope })).ok, true);
    assert.equal(parent.signal.aborted, false, "handle cleanup must not abort the caller parent signal");
  }
  await delay(50);
  assert.deepEqual(endpointReferenceStats(a), baselineA);
  assert.deepEqual(endpointReferenceStats(b), baselineB);

  // Unselected handle methods do not get scoped signal/handle cleanup.
  const uncleanParent = new AbortController();
  await handle.other({ signal: uncleanParent.signal, scope: new ScopeAgent() });
  await delay(30);
  const afterOtherB = endpointReferenceStats(b);
  assert.ok(afterOtherB.localSignals > baselineB.localSignals);
  assert.ok(afterOtherB.localReferences > baselineB.localReferences);
  assert.equal(uncleanParent.signal.aborted, false);
});

test("signal notifyAbort escapes expired parent context and reaches B with zero abort failures", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const bCodec = createValueCodec(b);
  let remoteSignal;
  let enteredB;
  const arrived = new Promise(resolve => { enteredB = resolve; });
  handlersB.set("signals.expiredParent", async payload => {
    remoteSignal = bCodec.decode(payload).signal;
    enteredB();
    await new Promise(resolve => {
      if (remoteSignal.aborted) resolve();
      else remoteSignal.addEventListener("abort", resolve, { once: true });
    });
    return { abortedOnB: remoteSignal.aborted };
  });
  host.provide("signals", "b");

  const controller = new AbortController();
  const expiredParent = {
    requestId: "11111111-1111-1111-1111-111111111111",
    deadline: Date.now() - 5_000,
  };
  // Exporting the signal reference inside an expired request scope must not tie
  // later abort notification lifetime to that already-expired business parent.
  const wireSignal = a.runWithRequestContext(
    expiredParent,
    () => aCodec.encode(controller.signal),
  );
  const bCall = a.request("signals", "expiredParent", { signal: wireSignal }, { parentRequestId: null });
  await arrived;
  assert.equal(remoteSignal.aborted, false);

  a.runWithRequestContext(expiredParent, () => controller.abort());
  let timer;
  let outcome;
  try {
    outcome = await Promise.race([
      bCall,
      new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error("B never observed abort notified inside expired parent context")), 2_000);
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
  assert.deepEqual(outcome, { abortedOnB: true });
  assert.equal(remoteSignal.aborted, true);
  assert.equal(aCodec.referenceStats().failedAbortSignals, 0);
  assert.equal(endpointReferenceStats(a).failedAbortSignals, 0);
});

test("notifyAbort surfaces non-withdrawn failures, ignores binding_retired, and clears after retry", TEST_OPTIONS, async t => {
  const { a } = await createEndpointPair(t);
  const aCodec = createValueCodec(a);
  const realRequest = a.request;
  let abortMode = "fail";
  const observedOptions = [];
  a.request = function (service, method, payload, options, version) {
    if (service === "interop.reference" && method === "signalAbort") {
      observedOptions.push(options);
      if (abortMode === "fail") {
        return Promise.reject(Object.assign(new Error("injected abort delivery failure"), { code: "dependency_unavailable" }));
      }
      if (abortMode === "retired") {
        return Promise.reject(Object.assign(new Error("grant withdrawn"), { code: "binding_retired" }));
      }
      return Promise.resolve({ handled: "aborted" });
    }
    return realRequest.call(this, service, method, payload, options, version);
  };
  t.after(() => { a.request = realRequest; });

  const failing = new AbortController();
  aCodec.encode(failing.signal);
  failing.abort();
  await delay(20);
  assert.equal(aCodec.referenceStats().failedAbortSignals, 1);
  assert.equal(endpointReferenceStats(a).failedAbortSignals, 1);
  assert.equal(aCodec.abortDiagnostics().length, 1);
  assert.equal(aCodec.abortDiagnostics()[0].code, "dependency_unavailable");
  assert.match(aCodec.abortDiagnostics()[0].message, /injected abort delivery failure/);

  abortMode = "retired";
  const withdrawn = new AbortController();
  aCodec.encode(withdrawn.signal);
  withdrawn.abort();
  await delay(20);
  assert.equal(aCodec.referenceStats().failedAbortSignals, 1, "binding_retired is already withdrawn, not a failure");
  assert.equal(aCodec.abortDiagnostics().length, 1);

  // drainReleases retries retained failed abort notifications on a fresh request.
  abortMode = "ok";
  await aCodec.drainReleases();
  assert.equal(aCodec.referenceStats().failedAbortSignals, 0);
  assert.equal(aCodec.abortDiagnostics().length, 0);
  assert.equal(endpointReferenceStats(a).failedAbortSignals, 0);
  assert.ok(observedOptions.length >= 3);
  assert.ok(observedOptions.every(options => options?.parentRequestId === null));
});

test("snapshot projections keep top-level r data distinct from nested references", TEST_OPTIONS, async t => {
  const { host, a, b, handlersB } = await createEndpointPair(t);
  const bCodec = createValueCodec(b, {
    referenceSnapshot(path, value, exportReference) {
      if (path.at(-1) !== "projected") return undefined;
      return {
        arguments: value.arguments,
        host: value.host,
        signal: snapshotReference(exportReference(value.signal, "signal")),
      };
    },
  });
  const aCodec = createValueCodec(a);
  const controller = new AbortController();
  class Projected {
    constructor() {
      this.arguments = { r: 1, nested: { r: { ok: true } } };
      this.host = { r: "configured-host" };
      this.signal = controller.signal;
    }
  }
  handlersB.set("refs.projected", () => bCodec.encode({ projected: new Projected() }));
  host.provide("refs", "b");
  const { projected } = aCodec.decode(await a.request("refs", "projected", null));
  assert.deepEqual({ ...projected.arguments }, { r: 1, nested: { r: { ok: true } } });
  assert.deepEqual({ ...projected.host }, { r: "configured-host" });
  assert.equal(projected.signal.aborted, false);
  const aborted = once(projected.signal, "abort");
  controller.abort();
  await aborted;
  assert.equal(projected.signal.aborted, true);
});

test("codec dispose removes local AbortSignal abort listeners", TEST_OPTIONS, async t => {
  const { a } = await createEndpointPair(t);
  const codec = createValueCodec(a);
  const controller = new AbortController();
  const add = controller.signal.addEventListener.bind(controller.signal);
  const remove = controller.signal.removeEventListener.bind(controller.signal);
  let added = 0;
  let removed = 0;
  controller.signal.addEventListener = (type, listener, options) => {
    if (type === "abort") added += 1;
    return add(type, listener, options);
  };
  controller.signal.removeEventListener = (type, listener, options) => {
    if (type === "abort") removed += 1;
    return remove(type, listener, options);
  };
  codec.encode(controller.signal);
  assert.equal(added, 1);
  codec.dispose();
  assert.equal(removed, 1, "codec disposal must detach exported signal abort listeners");
  controller.abort(new Error("after dispose"));
});
