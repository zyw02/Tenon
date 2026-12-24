// Test-only observer. Do not consume input before the worker's own peer is
// listening. The log contains only method, PID and opaque mount identifier.
import { appendFileSync } from "node:fs";
import { createInterface } from "node:readline";
const observer = createInterface({ input: process.stdin, crlfDelay: Infinity });
process.stdin.pause();
observer.on("line", line => {
  const { method, args } = JSON.parse(line);
  if (method === "plugin.call" || method === "plugin.unmount") {
    const instance = method === "plugin.call" ? args.instance : args;
    appendFileSync(process.env.AIOS_MOUNT_LOG, JSON.stringify([process.pid, method, instance]) + "\n");
  }
});
