import { connectEndpoint } from "../../node/endpoint.mjs";
import { createValueCodec, endpointReferenceStats } from "../../node/proxy.mjs";

let codec;
const signals = new Map();

const handlers = new Map([
  ["fixture.codec.exportSignal", payload => {
    const slot = String(payload?.slot ?? "sig");
    const controller = new AbortController();
    if (payload?.aborted) controller.abort();
    // Encoded before any abort (unless initially aborted) and before any business payload carries the tag.
    const encoded = codec.encode({
      signal: controller.signal,
      nested: { signal: controller.signal },
    });
    signals.set(slot, { controller, encoded });
    return { token: encoded.signal.$aiosRef.token };
  }],
  ["fixture.codec.abortSignal", async payload => {
    const slot = String(payload?.slot ?? "sig");
    const entry = signals.get(slot);
    if (!entry) throw new Error(`unknown signal slot ${slot}`);
    const tag = entry.encoded.signal.$aiosRef;
    entry.controller.abort();
    const outcome = await endpoint.request("interop.reference", "signalAbort", { reference: tag }, {
      timeoutMs: 2_000,
      parentRequestId: null,
    }, "1.0");
    const laterTag = codec.encode(entry.controller.signal).$aiosRef;
    return {
      outcome,
      token: tag.token,
      tagHadAborted: Object.hasOwn(tag, "aborted"),
      laterAborted: laterTag.aborted === true,
      laterToken: laterTag.token,
    };
  }],
  ["fixture.codec.sendOldSignal", async payload => {
    const slot = String(payload?.slot ?? "sig");
    const entry = signals.get(slot);
    if (!entry) throw new Error(`unknown signal slot ${slot}`);
    // Send the exact pre-abort encoded payload from A's real endpoint.
    return await endpoint.request("fixture.codec", "observeSignal", entry.encoded, {
      timeoutMs: 3_000,
      parentRequestId: null,
    }, "1");
  }],
  ["fixture.codec.observeSignal", payload => {
    const decoded = codec.decode(payload);
    const signal = decoded.signal;
    return {
      aborted: signal.aborted,
      nestedAborted: decoded.nested.signal.aborted,
      token: codec.encode(signal).$aiosRef.token,
    };
  }],
  ["fixture.codec.getPromise", payload => {
    const value = payload?.reject
      ? Promise.reject("promise-boom")
      : new Promise(resolve => setTimeout(() => resolve(payload?.value ?? 21), 15));
    value.catch(() => {});
    return codec.encode({ value });
  }],
  ["fixture.codec.consumePromise", async payload => {
    const reject = payload?.reject === true;
    const wire = await endpoint.request("fixture.codec", "getPromise", {
      value: 21,
      reject,
    }, {
      timeoutMs: 5_000,
      parentRequestId: null,
    }, "1");
    const remote = codec.decode(wire).value;
    const outcome = {};
    if (reject) {
      outcome.caught = await remote.catch(() => "caught");
      outcome.finallyReason = await remote.finally(() => {}).then(
        () => "unexpected-fulfillment",
        reason => reason?.message ?? reason,
      );
    } else {
      outcome.awaited = await remote;
      outcome.mapped = await remote.then(value => value * 2);
      outcome.finallyValue = await remote.finally(() => {});
    }
    outcome.drain = await codec.drainReleases();
    outcome.statsAfterDrain = codec.referenceStats();
    outcome.promiseTag = wire.value.$aiosRef;
    return outcome;
  }],
  ["fixture.codec.release", async payload => {
    await endpoint.request("interop.reference", "release", {
      references: payload.references,
    }, {
      timeoutMs: 2_000,
      parentRequestId: null,
    }, "1.0");
    return codec.referenceStats();
  }],
  ["fixture.codec.stats", () => ({
    codec: codec.referenceStats(),
    endpoint: endpointReferenceStats(endpoint),
  })],
]);

const endpoint = await connectEndpoint({
  worker: process.env.AIOS_INTEROP_WORKER,
  socketPath: process.env.AIOS_INTEROP_CONTROL,
  syncSocketPath: process.env.AIOS_INTEROP_SYNC,
  token: process.env.AIOS_INTEROP_TOKEN,
  handlers,
});
codec = createValueCodec(endpoint);

setInterval(() => {}, 60_000);
for (const signal of ["SIGTERM", "SIGINT"]) {
  process.on(signal, () => {
    endpoint.close().finally(() => process.exit(0));
  });
}
