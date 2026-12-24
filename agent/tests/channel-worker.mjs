// Protocol fixture. The cancelled handler deliberately stays alive until a
// second request has observed its cancellation, so the host must retain credit.
import { serve } from "../adapters/peer.mjs";

const stopped = Promise.withResolvers();
const release = Promise.withResolvers();
let waiters = 0;
let draining = 0;

await serve({
  async running(_args, host, { signal }) {
    await host("ready", null);
    if (!signal.aborted) {
      await new Promise(resolve => signal.addEventListener("abort", resolve, { once: true }));
    }
    stopped.resolve();
    await release.promise;
    return "late result";
  },
  async witness(_args, host, { signal }) {
    await stopped.promise;
    await host("still_running", null);
    release.resolve();
    return signal.aborted ? "wrong request" : "done";
  },
  echo(value) { return value; },
  async delayedAck(_args, host, { signal }) {
    draining++;
    await host("started", null);
    if (!signal.aborted) {
      await new Promise(resolve => signal.addEventListener("abort", resolve, { once: true }));
    }
    await new Promise(resolve => setTimeout(resolve, 20));
    --draining;
    return null;
  },
  "plugin.unmount"(instance) {
    if (draining || instance !== 7) throw new Error("early or misrouted unmount");
  },
  viaHost(value, host) { return host("forward", value); },
  async hung(_args, host) {
    await host("ready", null);
    return new Promise(() => {});
  },
  async disconnect() {
    if (++waiters === 2) process.exit(0);
    return new Promise(() => {});
  },
}, undefined, [], { multiplex: true });
