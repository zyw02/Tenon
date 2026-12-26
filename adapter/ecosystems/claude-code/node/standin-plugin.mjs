import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import { createValueCodec } from '../../../interop/node/proxy.mjs';

export const name = 'aios-claude-code-direct-tool';
export const inject = ['tools'];

const EXPECTED_TOOL = 'mcp__dice-tool__roll';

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

/** Translate the original Mod's direct tool.call result into one DSH tool. */
export async function apply(ctx, config = {}) {
  const connection = connectionConfig(config);
  let endpoint;
  let codec;
  let closed = false;
  const registered = new Map();
  const calls = new Map();

  async function disposeAll() {
    closed = true;
    let failure;
    for (const [name, entry] of [...registered].reverse()) {
      try {
        await entry.disposer();
      } catch (error) {
        failure ??= error;
      }
      registered.delete(name);
    }
    if (failure) throw failure;
  }

  async function withSignalCleanup(signal, operation) {
    if (!signal) return operation();
    const reference = codec.encode(signal).$aiosRef;
    let outcome;
    let failure;
    try {
      outcome = await operation();
    } catch (error) {
      failure = error;
    }
    let cleanupFailure;
    try {
      await endpoint.request('interop.reference', 'signalAbort', { reference }, {
        timeoutMs: 10_000,
      }, '1.0');
    } catch (error) {
      cleanupFailure = error;
    }
    try {
      await endpoint.request('interop.reference', 'release', { references: [reference] }, {
        timeoutMs: 10_000,
      }, '1.0');
    } catch (error) {
      cleanupFailure ??= error;
    }
    if (failure && cleanupFailure) {
      throw new AggregateError([failure, cleanupFailure], 'tool execution and signal cleanup failed');
    }
    if (failure) throw failure;
    if (cleanupFailure) throw cleanupFailure;
    return outcome;
  }

  ctx.effect(() => () => disposeAll(), 'aios-claude-code-direct-tool.cleanup');

  const handlers = {
    'adapter.dsh.standin.describe': () => ({
      pid: process.pid,
      transport: 'claude-code-mod',
      nativeDependencies: inject.slice(),
      references: codec?.referenceStats() ?? { localSignals: 0, remoteSignals: 0 },
      tools: [...registered.values()].map(entry => ({
        name: entry.definition.name,
        description: entry.definition.description,
        parameters: entry.definition.parameters,
      })),
      calls: Object.fromEntries(calls),
    }),
    'claudeCode.mod.directTool.register': async payload => {
      if (closed) throw invalidRequest('standin is shutting down');
      if (registered.size > 0) throw invalidRequest('a direct tool is already registered');
      const description = (codec ??= createValueCodec(endpoint)).decode(payload?.description);
      if (!description || description.transport !== 'claude-code-mod'
        || !Array.isArray(description.tools) || description.tools.length !== 1) {
        throw invalidRequest('register requires one direct Claude Code Mod tool');
      }
      const tool = description.tools[0];
      if (tool.name !== EXPECTED_TOOL || typeof tool.execute !== 'function') {
        throw invalidRequest(`unexpected Claude Mod registration: ${tool.name}`);
      }
      const definition = {
        name: tool.name,
        description: tool.description,
        parameters: tool.parameters,
        output: {
          schema: {
            type: 'object',
            properties: { text: { type: 'string' } },
            required: ['text'],
            additionalProperties: false,
          },
          render: (_args, value) => [{ type: 'text', text: value.text }],
          presentationMeta: (_args, value) => ({ claudeCodeMod: { result: value.text } }),
        },
        execute: async (args, exec) => {
          calls.set(tool.name, (calls.get(tool.name) ?? 0) + 1);
          const outcome = await withSignalCleanup(exec.signal,
            () => tool.execute(args, exec.signal));
          if (outcome?.isError === true) {
            const error = new Error(String(outcome.result ?? 'Claude Mod tool failed'));
            error.code = 'CLAUDE_MOD_TOOL_ERROR';
            throw error;
          }
          if (typeof outcome?.result !== 'string') {
            throw new TypeError('Claude Mod returned a non-string roll result');
          }
          return { text: outcome.result };
        },
      };
      const disposer = ctx.tools.register(definition);
      registered.set(tool.name, { definition, disposer });
      return { name: tool.name };
    },
    'claudeCode.mod.directTool.unregister': async payload => {
      const name = payload?.name;
      if (name !== EXPECTED_TOOL) throw invalidRequest(`unknown Claude Mod registration: ${name}`);
      const entry = registered.get(name);
      if (!entry) return { name, registered: false };
      await entry.disposer();
      registered.delete(name);
      return { name, registered: false };
    },
  };

  endpoint = await connectEndpoint({
    ...connection,
    handlers,
    onClose: config.onClose,
  });
  codec = createValueCodec(endpoint);
}
