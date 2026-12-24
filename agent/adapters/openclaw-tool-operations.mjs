import { openClawRunIdentity } from "./openclaw-identity.mjs";

function selectTools(registrations, optionalNames, turnScoped) {
  const declared = new Set();
  const selected = [];
  for (const registration of registrations) {
    const { factory, names, optional, promptGuidance, contextVersion, workspaceAccess } = registration;
    if (!names.length && !optional) throw new Error("OpenClaw tool registration needs explicit names");
    const chosen = names.filter(name => !optional || optionalNames.includes(name));
    if (!chosen.length) continue;
    if (contextVersion || promptGuidance || (!turnScoped && workspaceAccess !== false)) {
      throw new Error("unsupported OpenClaw tool requirements: " + names.join(", "));
    }
    for (const name of chosen) {
      if (declared.has(name)) throw new Error("duplicate OpenClaw tool " + name);
      declared.add(name);
    }
    selected.push({ factory, names, chosen });
  }
  if (!optionalNames.every(name => declared.has(name))) throw new Error("requested OpenClaw tool is unavailable");
  return { declared, selected };
}

async function instantiate(registrations, context, signal) {
  const tools = new Map();
  for (const { factory, names, chosen } of registrations) {
    signal?.throwIfAborted();
    const built = await factory(context);
    if (built == null) {
      if (signal) continue;
      throw new Error("OpenClaw tool factory needs additional context: " + chosen.join(", "));
    }
    const entries = Array.isArray(built) ? built : [built];
    for (const tool of entries) {
      if (!tool?.name || !names.includes(tool.name) || !tool.parameters || typeof tool.execute !== "function") {
        throw new Error("invalid OpenClaw AgentTool registration: " + names.join(", "));
      }
      if (!chosen.includes(tool.name)) continue;
      if (tools.has(tool.name)) throw new Error("duplicate OpenClaw tool " + tool.name);
      tools.set(tool.name, tool);
    }
    if (!signal && !chosen.every(name => tools.has(name))) {
      throw new Error("OpenClaw tool factory needs additional context: " + chosen.join(", "));
    }
  }
  return tools;
}

function toolSpecs(tools) {
  return [...tools.values()].map(tool => ({
    name: tool.name, description: tool.description, input_schema: tool.parameters,
  }));
}

async function execute(tools, call, signal) {
  const tool = tools.get(call.name);
  if (!tool) throw new Error("unknown OpenClaw tool " + call.name);
  const result = await tool.execute(call.id, call.arguments, signal);
  const status = result.details?.status;
  if (status === "running") throw new Error("OpenClaw tool returned without confirmed settlement");
  const code = status === "cancelled" ? "TOOL_CANCELLED" : undefined;
  const content = result.content ?? [];
  const data = content.length === 1 && content[0].type === "text" ? content[0].text : content;
  return { data, failed: Boolean(code || result.isError || status === "failed"), code };
}

function toolContext(config, nativeIdentity) {
  const context = { ...nativeIdentity, config: structuredClone(config) };
  for (const field of ["workspaceDir", "agentDir", "fsPolicy", "sandbox"]) {
    Object.defineProperty(context, field, { get() {
      throw new Error("unsupported OpenClaw turn tool context " + field);
    } });
  }
  return Object.freeze(context);
}

export async function openClawToolOperations(registrations, config, optionalNames, turnScoped, delegation, delegateTools) {
  const { declared, selected } = selectTools(registrations, optionalNames, turnScoped);
  if (delegateTools.some(tool => !declared.has(tool))) throw new Error("delegated tool grant contains unknown tools");
  if (!declared.size) return { capabilities: [], methods: {} };
  if (!turnScoped) {
    const tools = await instantiate(selected, Object.freeze({ config }));
    return { capabilities: ["tool"], methods: {
      "tool.list": () => toolSpecs(tools),
      "tool.execute": (call, _host, { signal }) => execute(tools, call, signal),
    } };
  }

  const turns = new Map();
  const key = ({ agent, session, epoch, turn }) => JSON.stringify([agent, session, epoch, turn]);
  const allowed = new Set(delegateTools);
  const childFactories = selected.map(registration => ({
    ...registration, chosen: registration.chosen.filter(name => allowed.has(name)),
  })).filter(registration => registration.chosen.length);
  const capabilities = ["tool", "turn_tools"];
  if (delegation) capabilities.push("tool_delegation");
  return { capabilities, methods: {
    "tool.names": () => [...declared],
    async "tool.prepare"(identity, _host, { signal }) {
      const id = key(identity);
      if (turns.has(id)) throw new Error("OpenClaw tools already prepared for this turn");
      const tools = await instantiate(selected, toolContext(config, openClawRunIdentity(identity)), signal);
      signal.throwIfAborted();
      turns.set(id, tools);
      return toolSpecs(tools);
    },
    "tool.execute_turn"({ identity, call }, host, { signal }) {
      const tools = turns.get(key(identity));
      if (!tools) throw new Error("OpenClaw tools unavailable outside their turn");
      const operation = () => execute(tools, call, signal);
      return delegation ? delegation.parent(identity, call.id, host, signal, operation) : operation();
    },
    ...(delegation && {
      "delegate.describe": () => delegateTools,
      "tool.execute_delegated"({ identity, parent_call_id, child_identity, call }, _host, { signal }) {
        if (!allowed.has(call.name)) throw new Error("tool is outside the delegated grant");
        return delegation.child(identity, parent_call_id, child_identity.delegation.session_key,
          context => instantiate(childFactories, toolContext(config, context), signal),
          tools => execute(tools, call, signal));
      },
    }),
    "tool.release": identity => { turns.delete(key(identity)); },
  } };
}
