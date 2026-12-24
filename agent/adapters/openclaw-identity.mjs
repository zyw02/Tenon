import { createHash } from "node:crypto";

export function digest(value) {
  return createHash("sha256").update(JSON.stringify(value)).digest("hex");
}

export function openClawAgentId(agent) {
  return "aios-" + digest(agent).slice(0, 24);
}

export function openClawSessionIdentity({ agent, session, epoch }) {
  const agentId = openClawAgentId(agent);
  const key = digest([agent, session, epoch]);
  const sessionId = `${key.slice(0, 8)}-${key.slice(8, 12)}-4${key.slice(13, 16)}-a${key.slice(17, 20)}-${key.slice(20, 32)}`;
  return { agentId, sessionId, sessionKey: `agent:${agentId}:aios:${key}` };
}

export function openClawRunIdentity(identity) {
  const { agent, session, epoch, turn, delegation } = identity;
  const native = openClawSessionIdentity(identity);
  if (delegation) {
    const prefix = "agent:" + native.agentId + ":subagent:";
    const key = delegation.session_key;
    if (key.startsWith(prefix) && /^[a-zA-Z0-9_-]{1,128}$/.test(key.slice(prefix.length))) {
      native.sessionKey = key;
    }
    return { ...native, runId: delegation.run_id };
  }
  return { ...native, runId: "aios:" + digest([agent, session, epoch, turn]) };
}
