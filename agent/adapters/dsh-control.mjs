const feedback = "@deepseek-ai/dsh-command-feedback";

export function describeDshControls(module, commands) {
  const descriptors = commands.list({});
  // This command's only session effects are log-only events. A command
  // requiring live history, a new turn, or attachments needs another bridge.
  if (module !== feedback || descriptors.length !== 1
      || descriptors[0].definitionId !== feedback || descriptors[0].name !== "feedback"
      || descriptors[0].input?.attachments) {
    throw new Error("unsupported DSH command contract: " + module);
  }
  return descriptors.map(({ name, description }) => ({
    address: { kind: "command", name },
    description,
    requires_auth: true,
    required_scopes: ["operator.write"],
    accepts_args: true,
    schema: null,
  }));
}

export async function invokeDshControl(ctx, createScope, { target, request }, signal) {
  if (typeof target.session !== "string" || !target.session
      || !Number.isSafeInteger(target.epoch) || target.epoch < 0) {
    throw new Error("DSH commands require a bound session");
  }
  const { address, args } = request;
  if (address.kind !== "command" || address.name !== "feedback" || Object.hasOwn(request, "payload")) {
    throw new Error("unsupported DSH control operation");
  }
  const id = JSON.stringify([target.agent, target.session, target.epoch]);
  const agent = { id };
  const scope = createScope(ctx, agent);
  agent.ctx = scope.ctx;
  let detach;
  try {
    const store = ctx.sessions;
    const session = store.prepare(id);
    agent.session = session;
    const first = session.seq;
    detach = store.enter(session);
    store.announce(session);
    const line = "/" + address.name + (args == null || args === "" ? "" : " " + args);
    const result = await ctx.commands.execute(agent, line, [], signal);
    signal.throwIfAborted();
    const events = session.snapshotEvents(first);
    const expected = result?.result.kind === "success"
      ? ["command/run", "feedback/record", "command/done"]
      : ["command/run", "command/done"];
    if (!result || events.length !== expected.length || events.some((event, index) => event.type !== expected[index])
        || events[0].data.commandId !== result.commandId || events.at(-1).data.commandId !== result.commandId
        || events.at(-1).data.kind !== result.result.kind) {
      throw new Error("DSH command effects are outside the negotiated session contract");
    }
    return { result, events };
  } finally {
    try { detach?.(); } finally { await scope.dispose(); }
  }
}
