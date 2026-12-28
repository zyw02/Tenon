import { randomUUID } from 'node:crypto';
import { isDeepStrictEqual } from 'node:util';
import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import { createValueCodec } from '../../../interop/node/proxy.mjs';

export const name = 'unified-adapter-claude-code-direct-tool';
export const inject = ['tools'];

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

function connectionConfig(config) {
  for (const key of ['worker', 'socketPath', 'syncSocketPath', 'token']) {
    if (typeof config[key] !== 'string' || config[key].length === 0) {
      throw new Error(`claude-code-standin: config.${key} must be a non-empty string`);
    }
  }
  return {
    worker: config.worker,
    socketPath: config.socketPath,
    syncSocketPath: config.syncSocketPath,
    token: config.token,
  };
}

function textOf(result) {
  return (result?.content ?? []).filter(block => block?.type === 'text')
    .map(block => block.text).join('\n');
}

function unchanged(actual, expected) {
  return isDeepStrictEqual(actual, expected);
}

/** Translate the supported Mod SDK surface onto native DSH services/events. */
export async function apply(ctx, config = {}) {
  const connection = connectionConfig(config);
  let endpoint;
  let codec;
  let closed = false;
  let configured = false;
  const registered = new Map();
  const continuations = new Map();
  const hookDisposers = [];
  const calls = new Map();
  let sessionStarts = 0;
  let toolCallDispatches = 0;
  let fallbackExecutions = 0;

  function valueCodec() {
    return codec ??= createValueCodec(endpoint, { cleanupSignals: true });
  }

  async function disposeAll() {
    closed = true;
    let failure;
    for (const dispose of hookDisposers.splice(0).reverse()) {
      try { dispose(); } catch (error) { failure ??= error; }
    }
    continuations.clear();
    for (const [name, entry] of [...registered].reverse()) {
      try {
        entry.disposer();
        registered.delete(name);
      } catch (error) {
        failure ??= error;
      }
    }
    if (failure) throw failure;
  }

  ctx.effect(() => () => disposeAll(), 'unified-adapter-claude-code-direct-tool.cleanup');

  function failureValue(error) {
    return {
      name: error?.name ?? 'Error',
      message: String(error?.message ?? error),
      ...(error?.code === undefined ? {} : { code: error.code }),
    };
  }

  async function invokeHook(hook, event, nextCallback, signal) {
    const token = randomUUID();
    const entry = { callback: nextCallback, called: false, result: undefined };
    continuations.set(token, entry);
    const settle = async outcome => {
      if (outcome?.__claudeCodeModDelegated !== true) return outcome;
      if (!entry.called || !entry.result) {
        throw invalidRequest('a Claude delegation marker has no continuation result');
      }
      const result = await entry.result;
      if (!isDeepStrictEqual(outcome.result, result)) {
        throw invalidRequest('a Claude delegation marker does not match its continuation result');
      }
      return { __claudeCodeModDelegated: true, result };
    };
    try {
      const outcome = await hook.handler(event, token, signal ?? null, { called: entry.called });
      return await settle(outcome);
    } catch (error) {
      if (!hook.catchHandler) throw error;
      if (entry.result) {
        try { await entry.result; } catch {}
      }
      const outcome = await hook.catchHandler(event, token, signal ?? null, {
        called: entry.called,
        error: failureValue(error),
      });
      return await settle(outcome);
    } finally {
      continuations.delete(token);
    }
  }

  function directResult(outcome) {
    if (outcome?.__claudeCodeModDelegated === true) {
      if (outcome.result?.__dshResult) {
        const result = outcome.result.__dshResult;
        if (result.isError) return result;
        return {
          ...result,
          value: {
            text: textOf(result),
            sourceValue: result.value,
            presentation: {
              content: result.content,
              meta: result.meta ?? null,
            },
          },
        };
      }
      return directResult(outcome.result);
    }
    if (typeof outcome?.deny === 'string') {
      return {
        content: [{ type: 'text', text: outcome.deny }],
        isError: true,
        error: { message: outcome.deny },
      };
    }
    if (typeof outcome?.result !== 'string') {
      throw invalidRequest('the supported Claude tool.call subset requires a string result or deny');
    }
    const text = outcome.result;
    if (outcome.isError === true) {
      return {
        content: [{ type: 'text', text }],
        isError: true,
        error: { message: text },
        meta: { claudeCodeMod: { result: text } },
      };
    }
    return {
      value: { text },
      content: [{ type: 'text', text }],
      isError: false,
      meta: { claudeCodeMod: { result: text } },
    };
  }

  function configure(description) {
    if (configured) throw invalidRequest('Claude Mod hooks are already configured');
    if (!description || !Array.isArray(description.hooks)) {
      throw invalidRequest('configure requires a Claude Mod hooks array');
    }
    const sessionHooks = description.hooks.filter(hook => hook.event === 'session.start');
    const toolHooks = description.hooks.filter(hook => hook.event === 'tool.call');
    if (sessionHooks.length + toolHooks.length !== description.hooks.length
      || [...sessionHooks, ...toolHooks].some(hook => typeof hook.handler !== 'function')) {
      throw invalidRequest('configure contains an unsupported Claude Mod hook');
    }

    if (sessionHooks.length > 0) {
      hookDisposers.push(ctx.on('agent/created', async ({ agent, signal }) => {
        sessionStarts += 1;
        const initial = {
          cwd: agent.session.header.cwd ?? process.cwd(),
          surface: null,
          isInteractive: false,
        };
        const dispatch = async (index, event) => {
          if (index >= sessionHooks.length) return { cwd: event.cwd };
          const hook = sessionHooks[index];
          const next = async updated => {
            if (!unchanged(updated, event)) {
              throw invalidRequest('session.start event rewrites are outside the supported subset');
            }
            const outcome = await dispatch(index + 1, event);
            return outcome?.__claudeCodeModDelegated ? outcome.result : outcome;
          };
          const outcome = await invokeHook(hook, event, next, signal);
          return outcome;
        };
        await dispatch(0, initial);
      }, { global: true }));
    }

    if (toolHooks.length > 0) {
      hookDisposers.push(ctx.on('tools/execute', async (exec, next) => {
        const matching = toolHooks.filter(hook => hook.matcher?.tool === exec.name);
        if (matching.length === 0) return next();
        toolCallDispatches += 1;
        calls.set(exec.name, (calls.get(exec.name) ?? 0) + 1);
        const initial = {
          ...exec.arguments,
          tool: exec.name,
          tool_use_id: exec.callId,
          ...(exec.agent?.id === undefined ? {} : { agentId: String(exec.agent.id) }),
        };
        const dispatch = async (index, event) => {
          if (index >= matching.length) {
            const result = await next();
            return {
              result: textOf(result),
              isError: result.isError === true,
              __dshResult: result,
            };
          }
          const hook = matching[index];
          const continuation = async updated => {
            if (!unchanged(updated, event)) {
              throw invalidRequest('tool.call event rewrites are outside the supported subset');
            }
            const outcome = await dispatch(index + 1, event);
            return outcome?.__claudeCodeModDelegated ? outcome.result : outcome;
          };
          const outcome = await invokeHook(hook, event, continuation, exec.signal);
          return outcome;
        };
        return directResult(await dispatch(0, initial));
      }));
    }
    configured = true;
  }

  const handlers = {
    'adapter.dsh.standin.describe': () => ({
      pid: process.pid,
      transport: 'claude-code-mod',
      nativeDependencies: inject.slice(),
      configured,
      sessionStarts,
      toolCallDispatches,
      fallbackExecutions,
      continuations: continuations.size,
      references: codec?.referenceStats() ?? { localSignals: 0, remoteSignals: 0 },
      tools: [...registered.values()].map(entry => ({
        name: entry.definition.name,
        description: entry.definition.description,
        parameters: entry.definition.parameters,
        registrationOrigin: entry.registrationOrigin,
      })),
      calls: Object.fromEntries(calls),
    }),
    'claudeCode.mod.directTool.configure': async payload => {
      if (closed) throw invalidRequest('standin is shutting down');
      configure(valueCodec().decode(payload?.description));
      return { configured: true };
    },
    'claudeCode.mod.directTool.continue': async payload => {
      const entry = continuations.get(payload?.token);
      if (!entry) throw invalidRequest('unknown or retired Claude continuation token');
      if (!entry.called) {
        entry.called = true;
        entry.result = Promise.resolve(entry.callback(payload.event));
      }
      return entry.result;
    },
    'claudeCode.mod.directTool.register': async payload => {
      if (closed) throw invalidRequest('standin is shutting down');
      const description = valueCodec().decode(payload?.description);
      if (!description || description.transport !== 'claude-code-mod'
        || !Array.isArray(description.tools) || description.tools.length !== 1) {
        throw invalidRequest('register requires one direct Claude Code Mod tool');
      }
      const tool = description.tools[0];
      if (typeof tool.name !== 'string' || !tool.name.startsWith(`mcp__`)
        || typeof tool.description !== 'string' || !tool.parameters
        || typeof tool.parameters !== 'object' || Array.isArray(tool.parameters)) {
        throw invalidRequest('invalid Claude Mod tool registration');
      }
      // Claude re-registration replaces the old generation. DSH captures an
      // already-running call's definition, so disposing the old entry does not
      // retroactively cancel that call.
      const previous = registered.get(tool.name);
      if (previous) {
        previous.disposer();
        registered.delete(tool.name);
      }
      const definition = {
        name: tool.name,
        description: tool.description,
        parameters: tool.parameters,
        output: {
          schema: {
            type: 'object',
            properties: {
              text: { type: 'string' },
              sourceValue: {},
              presentation: { type: 'object', additionalProperties: true },
            },
            required: ['text'],
            additionalProperties: false,
          },
          render: (_args, value) => value.presentation?.content
            ?? [{ type: 'text', text: value.text }],
          presentationMeta: (_args, value) => value.presentation
            ? value.presentation.meta
            : { claudeCodeMod: { result: value.text } },
        },
        execute: async () => {
          fallbackExecutions += 1;
          throw new Error(`Claude Mod tool ${tool.name} was not answered by a tool.call hook`);
        },
      };
      const disposer = ctx.tools.register(definition);
      registered.set(tool.name, {
        definition,
        disposer,
        registrationOrigin: payload?.restore === true ? 'restore' : 'sdk',
      });
      return { name: tool.name };
    },
    'claudeCode.mod.directTool.unregister': async payload => {
      const name = payload?.name;
      if (typeof name !== 'string' || name.length === 0) {
        throw invalidRequest('Claude Mod unregister requires a tool name');
      }
      const entry = registered.get(name);
      if (!entry) return { name, registered: false };
      entry.disposer();
      registered.delete(name);
      return { name, registered: false };
    },
  };

  endpoint = await connectEndpoint({
    ...connection,
    handlers,
    onClose: config.onClose,
  });
  codec = createValueCodec(endpoint, { cleanupSignals: true });
}
