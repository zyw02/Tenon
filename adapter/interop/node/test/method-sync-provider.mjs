import { parentPort, workerData } from "node:worker_threads";
import { connectEndpoint } from "../endpoint.mjs";
import { createValueCodec } from "../proxy.mjs";

process.env.AIOS_INTEROP_EPOCH = String(workerData.epoch);
const handlers = new Map();
const endpoint = await connectEndpoint({
  ...workerData.options,
  handlers,
  onClose: error => parentPort.postMessage({ type: "closed", error: error?.message ?? null }),
});
const codec = createValueCodec(endpoint, {
  isMethodSync: method => method === "session.append",
});
class Owner {
  session = {
    append: event => `committed:${event}`,
    readEvents: () => Promise.resolve(["later"]),
  };
}
handlers.set("refs.makeOwner", () => codec.encode(new Owner()));
parentPort.postMessage({ type: "ready" });
