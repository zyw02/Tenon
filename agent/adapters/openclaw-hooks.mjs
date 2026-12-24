// Load the declared subset of the OpenClaw Plugin API in the pinned native runner.
import { openClawNotifications, openClawHookOperations } from "./openclaw-hook-operations.mjs";
import { pathToFileURL } from "node:url";
import { serve } from "./peer.mjs";

const [, , runnerPath, ...pluginPaths] = process.argv;
const { createHookRunner } = await import(pathToFileURL(runnerPath));
const typedHooks = [];
const ids = new Set();
for (const path of pluginPaths) {
  const { default: entry } = await import(pathToFileURL(path));
  if (!entry?.id || typeof entry.register !== "function" || ids.has(entry.id)) {
    throw new Error("invalid or duplicate OpenClaw plugin " + path);
  }
  ids.add(entry.id);
  await entry.register(Object.freeze({
    id: entry.id,
    on(hookName, handler, options = {}) {
      if (typeof handler !== "function") {
        throw new Error("unsupported OpenClaw plugin hook " + hookName);
      }
      const { priority, matcher, timeoutMs, ...unsupported } = options;
      if (Object.keys(unsupported).length) {
        throw new Error("unsupported OpenClaw registration options: " + Object.keys(unsupported).join(", "));
      }
      typedHooks.push({ pluginId: entry.id, registrationId: typedHooks.length + 1,
        hookName, handler, priority, matcher, timeoutMs });
    },
  }));
}
if (!typedHooks.length) throw new Error("the OpenClaw group registered no supported hooks");
const projectContext = ({ agent, session, epoch, turn }) => {
  const sessionId = JSON.stringify([agent, session, epoch]);
  return { agentId: agent, sessionId, sessionKey: sessionId,
    runId: JSON.stringify([sessionId, turn]), turnId: String(turn) };
};
const { capabilities, methods } = openClawHookOperations(createHookRunner, typedHooks, { projectContext });
await serve({ describe: () => capabilities, ...methods }, undefined, openClawNotifications);
