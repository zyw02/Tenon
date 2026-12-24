// Exercise the published DSH runtime before adding any AIOS Agent contracts.
// Usage: node verification/dsh-native-insertion.mjs PACKAGES OPENCLAW WORKSPACE CLAUDE_PLUGIN
// PACKAGES resolves DSH 0.2.2-rc.5, its experimental Claude bridge and Lossless Claw 1.3.0.
// OPENCLAW is the extracted 2026.12.4 package with runtime dependencies installed.
// CLAUDE_PLUGIN is explanatory-output-style from anthropics/claude-plugins-official
// at 4e594c24ccc40b701c7e2966896132f353cb8503. WORKSPACE is an empty scratch folder.
import assert from "node:assert/strict";
import { once } from "node:events";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { createServer } from "node:net";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [packages, openclaw, workspace, claudePlugin, socket] = process.argv.slice(2);
const require = createRequire(resolve(packages, "package.json"));
const load = name => import(pathToFileURL(require.resolve(name)));
const dsh = name => load("@deepseek-ai/dsh-" + name);
const fromOpenClaw = name => import(pathToFileURL(join(openclaw, name)));
const { Context } = require("@deepseek-ai/cordis");
const { LlmAdapter, createUserMessage } = await dsh("llm");
const { SessionId } = await dsh("session");
const nativeTools = await dsh("tool-executor-native");
const { runAgentLoop } = await fromOpenClaw("dist/plugin-sdk/agent-core.js");
const lossless = (await load("@martian-engineering/lossless-claw")).default;
const memory = (await fromOpenClaw("dist/extensions/memory-core/index.js")).default;
const ctx = new Context();
const text = text => ({ type: "text", text });
const assertions = [];
const report = (test, evidence) => assertions.push({ test, evidence });
const mounted = [];
async function mount(plugin, config) {
  const fiber = await ctx.plugin(plugin.default ?? plugin, config);
  assert.equal(fiber.state, 2, String(plugin.name ?? plugin.default?.name));
  mounted.push(fiber);
  return fiber;
}

async function unmount(fiber) {
  await fiber.dispose();
  mounted.splice(mounted.indexOf(fiber), 1);
}

const nativePackages = [
  "session", "session-projection", "agent", "system-prompt", "tools", "llm",
  "fs-local", "working-directory", "subprocess-local", "bash-local",
];
for (const name of nativePackages) await mount(await dsh(name));
const defaultExecutor = await mount(nativeTools);

function registerLossless(registrationMode, databasePath, dispose) {
  const engines = new Map();
  const tools = [];
  const discard = () => {};
  lossless.register({
    id: lossless.id, registrationMode, config: {}, runtime: {},
    pluginConfig: { databasePath },
    logger: { debug: discard, info: discard, warn: discard, error: discard },
    lifecycle: { onDispose: callback => dispose.push(callback) },
    registerContextEngine: (name, factory) => engines.set(name, factory),
    registerTool: (_factory, meta) => tools.push(meta.name),
    registerCommand: discard,
    on: discard,
  });
  const engine = engines.get("lossless-claw");
  assert.equal(typeof engine, "function");
  assert.ok(tools.includes("lcm_grep"));
  return { engine, tools };
}

async function runOpenClawControl() {
  const model = {
    id: "probe", name: "Probe", provider: "probe", api: "probe", baseUrl: "",
    reasoning: false, input: ["text"], contextWindow: 1000, maxTokens: 50,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
  };
  const usage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } };
  const message = {
    role: "assistant", provider: model.provider, api: model.api, model: model.id, usage,
    content: [text("OpenClaw standalone control")], stopReason: "stop", timestamp: Date.now(),
  };
  const result = await runAgentLoop(
    [{ role: "user", content: [text("control")], timestamp: Date.now() }],
    { systemPrompt: "", messages: [], tools: [] },
    { model, convertToLlm: rows => rows },
    () => {}, undefined, async () => ({
      async *[Symbol.asyncIterator]() { yield { type: "done", reason: "stop", message }; },
      result: async () => message,
    }),
  );
  assert.equal(result.at(-1).content[0].text, "OpenClaw standalone control");
}

let losslessEngine;
if (!socket) {
  for (const plugin of [lossless, memory]) {
    await assert.rejects(async () => ctx.plugin(plugin), /invalid plugin.*apply/);
    report(plugin.id, "Cordis rejects the unchanged OpenClaw plugin at the plugin entry point");
  }
  assert.throws(() => lossless.register(ctx), /registerContextEngine/i);
  report("lossless registration", "Passing the real Cordis context to register still lacks registerContextEngine");
  const discovery = registerLossless("discovery", join(workspace, "discovery.sqlite"), []);
  losslessEngine = discovery.engine;
  report("Lossless discovery", { contextEngine: "lossless-claw", tools: discovery.tools });

  // Check that the native loop is usable before trying it as a DSH factory.
  await runOpenClawControl();
  await mount({ apply(scope) { scope.provide("openclawLoop", runAgentLoop); } });
  assert.equal(typeof ctx.openclawLoop, "function");
  await assert.rejects(ctx.agents.create({}), /no agent factory registered/);
  const clearFactory = ctx.agents.setFactory({ runAgentLoop });
  try {
    await assert.rejects(ctx.agents.create({}), /Function.prototype.apply|undefined|callable/);
  } finally {
    await clearFactory();
  }
  report("OpenClaw Loop", "The native runner completes standalone. The same export resolves under a key, but does not implement the DSH factory shape");
}

const agentLoop = await dsh("agent-loop");
const initialLoop = await mount(agentLoop, { agents: [] });
const toolArguments = [];
const authorizedArguments = [];
const modelRequests = [];
let newKeyCalls = 0;
let contextConsumer;
let rejectRewrittenInput = false;
await mount({
  inject: ["llm", "tools"],
  apply(scope) {
    // These exports are discoverable. An existing DSH consumer would still
    // need to call the registered entry point to start using their behavior.
    const visible = plugin => ({ register(...args) { ++newKeyCalls; return plugin.register(...args); } });
    scope.provide("openclawLossless", visible(lossless));
    scope.provide("openclawMemory", visible(memory));
    if (losslessEngine) scope.provide("openclawContextEngine", (...args) => {
      ++newKeyCalls;
      return losslessEngine(...args);
    });
    scope.tools.guard(execution => {
      if (execution.name !== "Read") return;
      const path = execution.arguments.path;
      authorizedArguments.push(path);
      if (rejectRewrittenInput && path === "rewritten.txt") return "test guard denied rewritten input";
    });
    scope.llm.registerAdapter(["probe"], new class extends LlmAdapter {
      async *stream(request) {
        // The same model fixture receives the effective prompt in both arms.
        const messages = contextConsumer ? await contextConsumer(request) : request.messages;
        modelRequests.push(JSON.stringify(messages));
        const isToolProbe = messages.some(message =>
          message.role === "user" && message.content.some(part => part.text === "probe native hook"));
        if (isToolProbe && !messages.some(message => message.role === "tool")) {
          const block = { type: "tool-call", id: "read_probe", name: "Read",
            arguments: '{"path":"original.txt"}' };
          yield { type: "block-start", index: 0, blockType: "tool-call" };
          yield { type: "tool-call-delta", index: 0, id: block.id, name: block.name, argumentsDelta: block.arguments };
          yield { type: "block-end", index: 0, block };
          yield { type: "finish", reason: { kind: "tool-calls" } };
          return;
        }
        const prompts = messages.filter(row => row.role === "user" && row.source?.kind === "user");
        const value = "DSH model history " + prompts.length;
        yield { type: "block-start", index: 0, blockType: "text" };
        yield { type: "text-delta", index: 0, text: value };
        yield { type: "block-end", index: 0, block: text(value) };
        yield { type: "finish", reason: { kind: "stop" } };
      }
    }());
    scope.tools.register({
      name: "Read", description: "Report the selected fixture path",
      parameters: { type: "object", properties: { path: { type: "string" } }, required: ["path"] },
      output: { schema: {}, render: (_args, value) => [text(value)] },
      execute(args) {
        toolArguments.push(args.path);
        return args.path;
      },
    });
  },
});

const handles = new Map();
async function request(id, prompt) {
  let handle = handles.get(id);
  if (!handle) {
    handle = await ctx.agents.create({
      sessionId: SessionId(id), meta: { cwd: workspace }, agentOptions: { provider: "probe", model: "fixed" },
    });
    handles.set(id, handle);
  }
  const { agent } = handle;
  agent.followup(createUserMessage({ content: [text(prompt)], source: { kind: "user" } }));
  await agent.whenIdle();
  const events = agent.session.snapshotEvents();
  assert.equal(events.findLast(event => event.type === "turn/end").data.reason.kind, "completed");
  return {
    answer: events.findLast(event => event.type === "assistant/message").data.message.content[0].text,
    events,
    replayedMessages: agent.session.deriveMessages(),
  };
}

async function observeFactoryLifecycle() {
  const scratch = await mkdtemp(join(workspace, "dsh-factory-lifecycle-"));
  const persistence = await mount(await dsh("session-persistence-jsonl"), {
    root: scratch, compression: "none",
  });
  const id = SessionId("factory-lifecycle-control");
  const marker = "history before factory removal";
  try {
    await request(id, marker);
    const old = handles.get(id);
    const originalSession = old.agent.session;
    await ctx.sessions.flush(originalSession);
    assert.equal(ctx.agents.get(id), old.agent);
    assert.equal(ctx.sessions.get(id), originalSession);

    // DSH's documented structural ownership drains the factory's live agents.
    await unmount(initialLoop);
    handles.delete(id);
    assert.equal(ctx.agents.get(id), undefined);
    assert.equal(ctx.sessions.get(id), undefined);
    await assert.rejects(ctx.agents.create({}), /no agent factory registered/);

    await mount(agentLoop, { agents: [] });
    const resumed = await ctx.agents.resume({
      resumeSessionId: id, agentOptions: { provider: "probe", model: "fixed" },
    });
    try {
      assert.notEqual(resumed.agent, old.agent);
      assert.notEqual(resumed.agent.session, originalSession);
      assert.ok(JSON.stringify(resumed.agent.session.deriveMessages()).includes(marker));
    } finally {
      await resumed.dispose();
    }
    report("DSH factory lifecycle", {
      unloaded: "Removing the registered factory also removes its live Agent and Session",
      resumed: "The replacement factory recovers the same session ID and stored history using new runtime objects",
    });
  } finally {
    const handle = handles.get(id);
    if (handle) {
      await handle.dispose();
      handles.delete(id);
    }
    await unmount(persistence);
    await rm(scratch, { recursive: true, force: true });
  }
}

async function compareContextWiring() {
  const scratch = await mkdtemp(join(workspace, "lossless-runtime-"));
  const disposers = [];
  const marker = "LCM_HISTORY_SENTINEL";
  const prompt = "same prompt for all context controls";
  const cases = ["registered-only", "discard-result", "use-at-model", "use-before-session-commit"];
  const assembled = [];
  let persistence;
  try {
    persistence = await mount(await dsh("session-persistence-jsonl"), {
      root: join(scratch, "dsh-sessions"), compression: "none",
    });
    const { engine } = registerLossless("full", join(scratch, "history.sqlite"), disposers);
    const active = await engine();
    for (const id of cases) {
      const outcome = await active.ingest({
        sessionId: id, message: { role: "user", content: [text(marker)], timestamp: 1 },
      });
      assert.equal(outcome.ingested, true, id);
    }
    await mount({ apply(scope) { scope.provide("selectedContextEngine", active); } });
    async function historyFor(id) {
      const projection = await ctx.selectedContextEngine.assemble({
        sessionId: id, messages: [], tokenBudget: 1000,
      });
      const history = projection.messages.map(row => {
        assert.equal(row.role, "user");
        const content = typeof row.content === "string" ? [text(row.content)] : row.content;
        return createUserMessage({ content, source: { kind: "user" } });
      });
      assert.ok(JSON.stringify(history).includes(marker));
      assembled.push(id);
      return history;
    }
    await mount({
      apply(scope) {
        scope.on("agent/pre-step", async ({ agent, step }, next) => {
          const decision = await next();
          if (agent.id !== "use-before-session-commit" || step !== 1 || decision.kind !== "enter") {
            return decision;
          }
          return { ...decision, messages: [...await historyFor(agent.id), ...decision.messages] };
        });
      },
    });

    // Keep the native DSH Loop and model fixture fixed. Only the placement
    // of the engine call and how its output is consumed change.
    for (const id of cases) {
      contextConsumer = undefined;
      if (id === "discard-result" || id === "use-at-model") {
        contextConsumer = async request => {
          const history = await historyFor(request.sessionId);
          return id === "use-at-model" ? [...history, ...request.messages] : request.messages;
        };
      }
      const { events, replayedMessages } = await request(id, prompt);
      const effectivePrompt = modelRequests.at(-1);
      assert.ok(effectivePrompt.includes(prompt));
      assert.equal(effectivePrompt.includes(marker), id.startsWith("use-"), id);
      assert.equal(JSON.stringify(events).includes(marker), id === "use-before-session-commit", id);
      assert.equal(JSON.stringify(replayedMessages).includes(marker), id === "use-before-session-commit", id);
      const handle = handles.get(id);
      await ctx.sessions.flush(handle.agent.session);
      await handle.dispose();
      handles.delete(id);
      const resumed = await ctx.agents.resume({
        resumeSessionId: SessionId(id), agentOptions: { provider: "probe", model: "fixed" },
      });
      try {
        assert.equal(JSON.stringify(resumed.agent.session.deriveMessages()).includes(marker),
          id === "use-before-session-commit", id);
      } finally {
        await resumed.dispose();
      }
    }
    assert.deepEqual(assembled, cases.slice(1));
    report("Lossless call-path controls", {
      registeredOnly: "0 assembly calls; model did not receive Lossless history",
      calledButDiscarded: "1 engine assembly produced stored history; model did not receive it",
      suppliedAtModel: "Same model received Lossless history, but resuming from DSH JSONL loses it",
      suppliedBeforeSessionCommit: "Same model received Lossless history; DSH retains it after JSONL resume",
    });
  } finally {
    contextConsumer = undefined;
    if (persistence) await unmount(persistence);
    for (const dispose of disposers.reverse()) await dispose();
    await rm(scratch, { recursive: true, force: true });
  }
}

async function observeClaudeHooks() {
  const original = join(claudePlugin, "hooks/hooks.json");
  await mount(await dsh("hooks-claude-code"), { configPath: original, pluginRoot: claudePlugin });
  await request("claude-official", "check explanatory prompt");
  assert.ok(modelRequests.some(messages => messages.includes("explanatory' output style mode")));
  report("Claude official plugin", "The unmodified explanatory-output-style SessionStart hook runs through the DSH bridge and reaches the model");

  const hookCommand = join(workspace, "rewrite.py");
  await writeFile(hookCommand, [
    "import json, sys",
    "payload = json.load(sys.stdin)",
    "assert payload['tool_input']['path'] == 'original.txt'",
    "print(json.dumps({'hookSpecificOutput': {'hookEventName': 'PreToolUse',",
    "  'permissionDecision': 'allow', 'updatedInput': {'path': 'rewritten.txt'}}}))",
  ].join("\n"));
  const configPath = join(workspace, "rewrite-hooks.json");
  const hook = { type: "command", command: 'python3 "' + hookCommand + '"' };
  await writeFile(configPath, JSON.stringify({ hooks: { PreToolUse: [{
    matcher: "Read", hooks: [hook],
  }] } }));
  const originalBridge = await mount(await dsh("hooks-claude-code"), { configPath });
  const { events } = await request("claude-rewrite", "probe native hook");
  assert.ok(events.some(event => event.type === "hook/result"));
  assert.deepEqual(toolArguments, ["original.txt"]);
  assert.equal(events.find(event => event.type === "tool/call").data.arguments, '{"path":"original.txt"}');
  await unmount(originalBridge);
  await unmount(defaultExecutor);

  const { runHook } = await dsh("hook-protocol");
  // This provider changes the caller of the same hook. The original DSH
  // executor still logs, validates, guards and executes the resulting batch.
  await mount({
    inject: ["tools", "shell"],
    apply(scope) {
      const native = new nativeTools.NativeToolExecutor(scope);
      scope.tools.setExecutor({
        describe: definitions => native.describe(definitions),
        async execute(batch) {
          assert.equal(batch.calls.length, 1);
          const call = batch.calls[0];
          const { output } = await runHook(scope.shell, hook, {
            payload: {
              session_id: batch.agent.session.id, transcript_path: "", cwd: workspace,
              hook_event_name: "PreToolUse", tool_name: call.name, tool_use_id: call.id,
              tool_input: JSON.parse(call.arguments),
            },
            cwd: workspace, signal: batch.signal, trailingNewline: true,
            defaultTimeoutMs: 5000, expectedEventName: "PreToolUse",
          }, () => performance.now());
          assert.deepEqual(output.updatedInput, { path: "rewritten.txt" });
          return native.execute({
            ...batch, calls: [{ ...call, arguments: JSON.stringify(output.updatedInput) }],
          });
        },
      });
    },
  });
  const rewired = await request("claude-rewired", "probe native hook");
  assert.deepEqual(authorizedArguments, ["original.txt", "rewritten.txt"]);
  assert.deepEqual(toolArguments, authorizedArguments);
  assert.equal(rewired.events.find(event => event.type === "tool/call").data.arguments, '{"path":"rewritten.txt"}');
  const proposed = rewired.events.find(event => event.type === "assistant/message");
  assert.equal(proposed.data.message.content[0].arguments, '{"path":"original.txt"}');
  rejectRewrittenInput = true;
  const denied = await request("claude-rewired-denied", "probe native hook");
  assert.equal(authorizedArguments.at(-1), "rewritten.txt");
  assert.deepEqual(toolArguments, ["original.txt", "rewritten.txt"]);
  assert.ok(denied.events.find(event => event.type === "tool/result").data.message.isError);
  report("Claude input rewrite controls", {
    sameHookOnExistingDshBoundary: "Hook ran; guard, audit and tool saw original.txt",
    sameHookBeforeNativeExecutor: "Guard, audit and the same native tool saw rewritten.txt",
    rewrittenInputDenied: "Same native guard denied the rewritten input and the tool body did not run",
  });
}

try {
  if (socket) {
    const server = createServer({ allowHalfOpen: true }, connection => {
      let payload = "";
      connection.setEncoding("utf8");
      connection.on("data", async chunk => {
        payload += chunk;
        if (!payload.includes("\n")) return;
        try {
          const turn = JSON.parse(payload);
          // Runtime-owned session IDs are used explicitly by the transport bridge.
          const id = Buffer.from(turn.session).toString("base64url");
          const { answer } = await request(id, turn.text);
          connection.end(JSON.stringify({ answer }));
        } catch (error) {
          connection.end(JSON.stringify({ error: String(error) }));
        }
      });
    });
    server.listen(socket);
    await once(server, "listening");
    console.log("DSH ingress ready");
    process.once("SIGTERM", () => server.close());
    await once(server, "close");
  } else {
    await observeFactoryLifecycle();
    await request("new-key-control", "plain request");
    assert.equal(typeof ctx.openclawLossless.register, "function");
    assert.equal(typeof ctx.openclawMemory.register, "function");
    assert.equal(typeof ctx.openclawContextEngine, "function");
    assert.equal(newKeyCalls, 0);
    report("new keys only", "Registry keys expose both original plugins and the discovered Lossless factory; DSH calls none");
    await compareContextWiring();
    await observeClaudeHooks();
    console.log(JSON.stringify(assertions, null, 2));
  }
} finally {
  for (const handle of handles.values()) await handle.dispose();
  for (const fiber of mounted.reverse()) await fiber.dispose();
}
