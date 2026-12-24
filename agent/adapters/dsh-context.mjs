import { activate as activatePlugin } from "../../sdk/cordis/host.mjs";
import { AsyncLocalStorage } from "node:async_hooks";
import { isAbsolute } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { nativeModelConfig, openDshTranscript } from "./dsh-transcript.mjs";

export async function mountDshContext(
  Context, load, dispose, { database, consumer, pressure, ...unknown }, recoversOverflow, modelSwitch,
) {
  if (typeof database !== "string" || !isAbsolute(database) || typeof consumer !== "string"
      || Object.keys(unknown).length
      || !/^[a-zA-Z0-9_.:@-]{1,128}$/.test(consumer)) {
    throw new Error("DSH context needs an absolute database path and a stable consumer ID");
  }
  const pressureOptions = new Set(["thresholdRatio", "headroomTokens", "retainRatio", "retainTokens", "compactionRetries"]);
  if (pressure !== undefined && (!recoversOverflow || pressure === null || typeof pressure !== "object"
      || Array.isArray(pressure) || Object.keys(pressure).some(key => !pressureOptions.has(key)))) {
    throw new Error("invalid DSH context pressure policy");
  }
  if (modelSwitch && !pressure) throw new Error("DSH model switch requires a pressure policy");
  const [llm, session, projections, meter, commands, compaction, command, { createScope },
    { ManualCompactionError }] = await Promise.all([
    "dsh-llm", "dsh-session", "dsh-session-projection", "dsh-token-meter", "dsh-commands",
    "dsh-compaction-basic", "dsh-command-compact", "dsh-scope", "dsh-compaction",
  ].map(name => load("@deepseek-ai/" + name)));
  const agentEvents = modelSwitch ? (await load("@deepseek-ai/dsh-agent")).agentEvents : undefined;
  const ctx = new Context();
  const fibers = [];
  const completion = new AsyncLocalStorage();
  let transcript;

  async function activate(plugin, config) {
    fibers.push(await activatePlugin(ctx, plugin, config, "context"));
  }

  class BoundSummary extends compaction.BasicCompactionEngine {
    async summarize(input, _agent, signal) {
      const { host, tokenBudget, checkpoint, previousModel } = completion.getStore();
      signal?.throwIfAborted();
      // The native engine opened the compaction bracket before asking for a
      // summary. Preserve it even if the host or worker stops during inference.
      checkpoint();
      const messages = input.messages.map(message => ({
        role: message.role === "tool" ? "user" : message.role,
        content: message.content.every(part => part.type === "text") && message.role !== "tool"
          ? message.content.map(part => part.text).join("")
          : JSON.stringify(message),
      }));
      const summary = await host(previousModel ? "model.complete_previous" : "model.complete", {
        system_prompt: "Write a short checkpoint of the conversation. Preserve decisions, constraints and unfinished work.",
        max_tokens: Math.min(512, tokenBudget),
        messages,
      }, signal);
      signal?.throwIfAborted();
      return { provider: summary.provider, model: summary.response_model ?? summary.model,
        maxTokens: Math.min(512, tokenBudget), summary: [{ type: "text", text: summary.text }] };
    }
  }

  class BoundModelInfo extends llm.LlmAdapter {
    async resolveModel(provider, model) {
      const { route, tokenBudget } = completion.getStore();
      const target = nativeModelConfig(route);
      if (provider !== target.provider || model !== target.model) throw new Error("DSH requested an unbound inference route");
      return { provider, id: model, name: model, context: { contextWindow: tokenBudget } };
    }

    async *stream() {
      throw new Error("DSH pressure model binding only supplies model metadata");
    }
  }

  async function withAgent(session, signal, run) {
    const agent = { id: session.id, session, options: {}, runMaintenance: task => task(signal) };
    const scope = createScope(ctx, agent);
    agent.ctx = scope.ctx;
    try { return await run(agent); } finally { await scope.dispose(); }
  }

  function receipt(session, seq, commandId, since) {
    if (seq === undefined) return undefined;
    const events = session.snapshotEvents(since);
    const summary = events.find(event => event.seq === seq && event.type === "compaction/summary");
    const operation = summary?.data.compactionId;
    const bracket = type => events.filter(event => event.type === type && event.data.compactionId === operation
      && event.data.sourceCommandId === commandId);
    const [start] = bracket("compaction/start");
    const [end] = bracket("compaction/end");
    if (!summary || !start || !end || end.data.error || summary.data.sourceCommandId !== commandId
        || !(start.seq < seq && seq < end.seq)) {
      throw new Error("DSH compaction did not cite its persisted summary");
    }
    const replacement = events.find(event => event.seq === seq + 1);
    const { shadowedRange, shadowedSeqs, shadowedTokenCount } = summary.data;
    if (replacement?.type !== "user/message" || replacement.data.source.kind !== "compact-checkpoint"
        || replacement.data.source.compactionId !== operation
        || !isDeepStrictEqual(replacement.surfaceOp, { op: "replace", startSeq: shadowedRange.start, endSeq: shadowedRange.end })
        || !isDeepStrictEqual(replacement.sourceEventSeqs, [start.seq, summary.seq, ...shadowedSeqs])) {
      throw new Error("DSH compaction did not replace the cited history");
    }
    return { format: "dsh-session", session_id: session.id, operation_id: operation,
      source_command_id: commandId, start_seq: start.seq, summary_seq: seq, end_seq: end.seq,
      shadowed_seqs: shadowedSeqs, shadowed_tokens: shadowedTokenCount };
  }

  async function recover(view, agent, host, signal, request) {
    const { identity, estimated_tokens, source, token_budget } = request;
    const since = view.session.seq;
    const before = ctx.tokenMeter.measure(view.session).totalTokens;
    let started = false;
    const operation = { rustTurn: identity.turn, source, estimatedTokens: estimated_tokens, tokenBudget: token_budget };
    const checkpoint = () => {
      if (started) return;
      view.recordRecovery(operation);
      started = true;
    };
    let summary;
    try {
      // The native surface holds only accepted history. Recover by applying
      // its standalone replacement transaction to that prefix.
      summary = await completion.run({ host, tokenBudget: token_budget, checkpoint },
        () => ctx.compaction.compactNow(agent, signal));
    } catch (error) {
      signal.throwIfAborted();
      if (!(error instanceof ManualCompactionError)) throw error;
      if (view.session.seq > since) view.save();
      return { ok: false, compacted: false, reason: String(error.cause?.message ?? error.message) };
    }
    signal.throwIfAborted();
    if (!summary) return { ok: true, compacted: false, reason: "No safe DSH history span to compact" };
    const evidence = receipt(view.session, summary.summarySeq, undefined, since);
    const after = ctx.tokenMeter.measure(view.session).totalTokens;
    if (!evidence || after >= before) throw new Error("DSH recovery did not reduce the committed context");
    view.save();
    return { ok: true, compacted: true, tokens_before: before, tokens_after: after, receipt: evidence };
  }

  async function compact(request, host, { signal }) {
    const { identity, committed, token_budget, reason, instructions, args, estimated_tokens, source } = request;
    const overflow = reason === "overflow";
    if ((!["manual", "command", "overflow"].includes(reason) || !Number.isSafeInteger(token_budget) || token_budget <= 0)
        || (overflow && (!recoversOverflow || !Number.isSafeInteger(estimated_tokens) || estimated_tokens <= 0
          || !["input_budget", "provider"].includes(source) || !Number.isSafeInteger(identity.turn) || identity.turn <= 0))) {
      throw new Error("unsupported DSH compaction request");
    }
    if (instructions?.trim()) throw new Error("the native DSH /compact command does not accept instructions");
    signal.throwIfAborted();
    const view = transcript.open(identity);
    const { session } = view;
    try {
      view.sync(committed);
      return await withAgent(session, signal, async agent => {
        if (overflow) return await recover(view, agent, host, signal, request);
        const before = ctx.tokenMeter.measure(session).totalTokens;
        const since = session.seq;
        const line = args == null || args === "" ? "/compact" : "/compact " + args;
        const execution = await completion.run({
          host, tokenBudget: token_budget, checkpoint: () => view.save(),
        }, () => ctx.commands.execute(agent, line, [], signal));
        signal.throwIfAborted();
        if (!execution) throw new Error("the DSH /compact command is unavailable");
        const evidence = receipt(session, execution.result.sourceEventSeq, execution.commandId, since);
        const after = ctx.tokenMeter.measure(session).totalTokens;
        view.save();
        return { ok: execution.result.kind === "success", compacted: evidence !== undefined,
          reason: execution.result.text, tokens_before: before, tokens_after: after,
          receipt: evidence, ...(reason === "command" && { command_result: execution }) };
      });
    } finally { view.detach(); }
  }

  async function applyPressure(view, input, host, signal) {
    const { model_route: route, previous_model_route: previous, token_budget: tokenBudget, tools } = input;
    if (!route?.provider || !route.model || !Number.isSafeInteger(tokenBudget) || tokenBudget <= 0) {
      throw new Error("DSH pressure compaction requires the bound model route and input budget");
    }
    const switching = modelSwitch && previous
      && (previous.provider !== route.provider || previous.model !== route.model);
    const since = view.session.seq;
    const schemas = tools.map(tool => ({ name: tool.name, description: tool.description, parameters: tool.input_schema }));
    const phase = view.stagePressure(route, schemas, tokenBudget, switching ? previous : undefined);
    let error;
    try {
      await withAgent(view.session, signal, agent => completion.run({
        host, route, tokenBudget, checkpoint: phase.checkpoint, previousModel: switching,
      }, () => switching
        ? agentEvents(ctx, agent).waterfall("agent/request", { turn: phase.turn, step: 1, signal },
          async () => nativeModelConfig(route))
        : ctx.compaction.compactIfNeeded(agent, "pressure", signal)));
    } catch (failure) {
      signal.throwIfAborted();
      error = failure;
    }
    signal.throwIfAborted();
    for (const event of view.session.snapshotEvents(since)) {
      if (event.type === "compaction/summary") receipt(view.session, event.seq, undefined, since);
    }
    if (error) {
      const message = String(error.message ?? error);
      phase.finish(message);
      if (switching) throw new Error(`${error.code ?? "MODEL_SWITCH_COMPACTION_FAILED"}: ${message}`, { cause: error });
      console.error("DSH pressure compaction failed: " + message);
    } else {
      phase.finish();
    }
  }

  try {
    for (const module of [session, projections, llm, meter, commands]) await activate(module.default);
    if (pressure) {
      await activate({ inject: ["llm"], apply(ctx) { ctx.llm.registerAdapter(["aios"], new BoundModelInfo()); } });
      await activate(BoundSummary, { headroomTokens: 0, maxTokens: 512, ...pressure, auto: modelSwitch });
    } else {
      await activate(BoundSummary, { auto: false });
    }
    await activate(command);
    const descriptor = ctx.commands.list({}).find(command => command.name === "compact");
    if (descriptor?.definitionId !== "@deepseek-ai/dsh-command-compact") throw new Error("missing native DSH /compact");
    const controls = [{ address: { kind: "command", name: descriptor.name }, description: descriptor.description,
      requires_auth: true, required_scopes: ["operator.write"], accepts_args: true, schema: null,
      invocation: "context_compaction" }];
    transcript = openDshTranscript(database, ctx.sessions, llm);
    const operations = {
      async "context.project"(input, host, { signal }) {
        const { identity, committed, cursor, after_overflow } = input;
        if (cursor !== committed.length) throw new Error("invalid DSH transcript cursor");
        signal.throwIfAborted();
        const view = transcript.open(identity);
        try {
          view.sync(committed);
          if (pressure && committed.length && !after_overflow) await applyPressure(view, input, host, signal);
          return { previous: view.visible() };
        } finally { view.detach(); }
      },
      "context.commit"({ identity, cursor, messages }, _host, { signal }) {
        signal.throwIfAborted();
        const view = transcript.open(identity);
        try { return view.commit(cursor, messages); } finally { view.detach(); }
      },
      "context.compact": compact,
    };
    const context = { consumer, project_once_per_turn: true };
    return { controls, context, operations, close: async () => {
      try { transcript.close(); } finally { await dispose(fibers); }
    } };
  } catch (error) {
    try { transcript?.close(); } finally { await dispose(fibers); }
    throw error;
  }
}
