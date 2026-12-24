import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { openClawAgentId, openClawSessionIdentity } from "./openclaw-identity.mjs";

const unavailable = method => async () => { throw new Error("unsupported OpenClaw command operation " + method); };
const key = address => address.kind === "command" ? "command:" + address.name
  : "session_action:" + address.plugin + "/" + address.action;

function commandArgs(raw) {
  let length = 0;
  let result = "";
  for (const character of raw) {
    length += character.length;
    if (length > 4096) break;
    if (!/[\u0000-\u0008\u000b-\u001f\u007f]/u.test(character)) result += character;
  }
  return result;
}

export async function openClawControlOperations(registry, config, root, resolveSession) {
  const sdk = pathToFileURL(join(root, "dist", "plugin-sdk", "json-schema-runtime.js"));
  const { validateJsonSchemaValue } = await import(sdk);
  const operations = new Map();
  const add = (spec, run) => {
    const id = key(spec.address);
    if (operations.has(id)) throw new Error("duplicate OpenClaw control " + id);
    operations.set(id, { spec, run });
  };

  for (const { command } of registry.commands) {
    if (command.runtimeCapabilities?.length || command.clientPresentation
        || command.exposeSenderIsOwner || command.ownership === "reserved" || command.agentPromptGuidance?.length) {
      throw new Error("unsupported OpenClaw command requirements " + command.name);
    }
    add({
      address: { kind: "command", name: command.name },
      description: command.description,
      required_scopes: command.requiredScopes ?? [],
      requires_auth: command.requireAuth !== false,
      accepts_args: command.acceptsArgs === true,
    }, async (request, caller, target, signal) => {
      if (command.channels && !command.channels.includes(caller.channel)) {
        throw new Error("OpenClaw command is unavailable on this channel");
      }
      const args = commandArgs(request.args ?? "");
      const commandBody = "/" + command.name + (args ? " " + args : "");
      signal.throwIfAborted();
      const reply = await command.handler({
        ...target, args: args || undefined, commandBody, config: structuredClone(config),
        channel: caller.channel, senderId: caller.sender ?? undefined, isAuthorizedSender: caller.authorized,
        gatewayClientScopes: caller.scopes,
        requestConversationBinding: unavailable("requestConversationBinding"),
        detachConversationBinding: unavailable("detachConversationBinding"),
        getCurrentConversationBinding: unavailable("getCurrentConversationBinding"),
      });
      signal.throwIfAborted();
      if (!reply || typeof reply !== "object" || Array.isArray(reply)) {
        throw new Error("invalid OpenClaw command reply");
      }
      const next = reply.continueAgent;
      if (next !== undefined && typeof next !== "boolean"
          && !(typeof next?.prompt === "string" && next.prompt.trim())) {
        throw new Error("invalid OpenClaw command continuation");
      }
      return reply;
    });
  }

  for (const { pluginId, action } of registry.sessionActions) {
    const address = { kind: "session_action", plugin: pluginId, action: action.id };
    add({
      address, description: action.description, schema: action.schema,
      required_scopes: action.requiredScopes?.length ? action.requiredScopes : ["operator.write"],
      requires_auth: true, accepts_args: false,
    }, async (request, caller, target, signal) => {
      const payload = request.payload;
      if (action.schema !== undefined) {
        const validated = validateJsonSchemaValue({ schema: action.schema, cacheKey: key(address), value: payload });
        if (!validated.ok) {
          throw new Error("OpenClaw session action payload does not match schema: " +
            validated.errors.map(error => error.text).join("; "));
        }
      }
      signal.throwIfAborted();
      const result = await action.handler({
        pluginId, actionId: action.id, sessionKey: target.sessionKey, agentId: target.agentId, payload,
        client: {
          scopes: caller.scopes,
          allowsAgent: agent => agent === target.agentId,
          isSharedGateway: () => caller.shared_gateway,
          assertCurrent: () => signal.throwIfAborted(),
        },
      });
      signal.throwIfAborted();
      if (result !== undefined && (!result || typeof result !== "object" || Array.isArray(result))) {
        throw new Error("invalid OpenClaw session action result");
      }
      if (result?.ok === false) {
        const { error, code, details } = result;
        if (typeof error !== "string" || (code !== undefined && typeof code !== "string")) {
          throw new Error("invalid OpenClaw session action error");
        }
        return { ok: false, error, code, details };
      }
      if (result?.continueAgent !== undefined && typeof result.continueAgent !== "boolean") {
        throw new Error("invalid OpenClaw session action continuation");
      }
      return { ok: true, result: result?.result, reply: result?.reply, continueAgent: result?.continueAgent };
    });
  }

  return {
    "control.list": () => [...operations.values()].map(({ spec }) => spec),
    async "control.invoke"({ target, caller, request }, _host, { signal }) {
      const operation = operations.get(key(request.address));
      if (!operation) throw new Error("unknown OpenClaw control operation");
      const current = target.session === null ? { agentId: openClawAgentId(target.agent) }
        : resolveSession ? await resolveSession(target) : openClawSessionIdentity(target);
      return operation.run(request, caller, current, signal);
    },
  };
}
