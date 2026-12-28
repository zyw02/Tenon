import { parentPort } from "node:worker_threads";
import { TestHost } from "./host.mjs";

const host = await TestHost.create();
await host.addWorker("a", 11);
await host.addWorker("b", 22);
parentPort.postMessage({
  type: "ready",
  optionsA: host.options("a"),
  optionsB: host.options("b"),
});

parentPort.on("message", async message => {
  if (message?.op === "provide") {
    host.provide(message.service, message.worker);
    parentPort.postMessage({ id: message.id, type: "provided" });
  } else if (message?.op === "cancels") {
    const value = host.received
      .filter(entry => entry.frame.kind === "cancel")
      .map(entry => ({ channel: entry.channel, ...entry.frame }));
    parentPort.postMessage({ id: message.id, type: "cancels", value });
  } else if (message?.op === "releaseFrameCount") {
    const value = host.received.filter(entry => entry.frame.kind === "request"
      && entry.frame.service === "interop.reference" && entry.frame.method === "release").length;
    parentPort.postMessage({ id: message.id, type: "releaseFrameCount", value });
  } else if (message?.op === "grantTotal") {
    parentPort.postMessage({ id: message.id, type: "grantTotal", value: host.grantTotal() });
  } else if (message?.op === "failNextReleases") {
    host.failNextReleases(message.count, message.code);
    parentPort.postMessage({ id: message.id, type: "ok" });
  } else if (message?.op === "clearReleaseFailures") {
    host.clearReleaseFailures();
    parentPort.postMessage({ id: message.id, type: "ok" });
  } else if (message?.op === "failNextInvokes") {
    host.failNextInvokes(message.count, message.code, message.method);
    parentPort.postMessage({ id: message.id, type: "ok" });
  } else if (message?.op === "close") {
    await host.close();
    parentPort.postMessage({ id: message.id, type: "closed" });
  }
});
