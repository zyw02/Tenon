import { parentPort, workerData } from "node:worker_threads";
import { connectEndpoint } from "../endpoint.mjs";
import { createValueCodec } from "../proxy.mjs";

process.env.AIOS_INTEROP_EPOCH = String(workerData.epoch);
const syncCodecHolder = { value: undefined };
const endpointHolder = { value: undefined };
const handlers = new Map([
  ["meta.inspect", (payload, context) => ({
    payload,
    version: context.version,
    parentRequestId: context.parentRequestId ?? null,
    hasDeadline: Number.isSafeInteger(context.deadline),
    sync: context.sync,
  })],
  ["meta.delayed", () => {
    const wait = new Int32Array(new SharedArrayBuffer(4));
    Atomics.wait(wait, 0, 0, 60);
    return { late: true };
  }],
  ["outer.sync", (payload, context) => ({
    outerRequestId: context.requestId,
    outerDeadline: context.deadline,
    nested: endpointHolder.value.requestSync("leaf", "sync", null, { timeoutMs: 5_000 }),
  })],
  ["math.double", payload => syncCodecHolder.value.encode(
    syncCodecHolder.value.decode(payload).args[0] * 2n,
  )],
  ["output.render", (payload, context) => {
    parentPort.postMessage({ type: "requestId", value: context.requestId });
    const { args } = syncCodecHolder.value.decode(payload);
    const rendered = args[0](args[1]);
    if (rendered !== null && typeof rendered === "object" && typeof rendered.then === "function") {
      throw new Error("The render callback unexpectedly returned a Promise");
    }
    return syncCodecHolder.value.encode(`rendered:${rendered}`);
  }],
]);

const endpoint = await connectEndpoint({
  ...workerData.options,
  handlers,
  onClose: error => parentPort.postMessage({ type: "closed", error: error?.message ?? null }),
});
syncCodecHolder.value = createValueCodec(endpoint, { isSync: true });
endpointHolder.value = endpoint;
parentPort.postMessage({ type: "ready" });
