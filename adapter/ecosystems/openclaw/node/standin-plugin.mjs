import { existsSync, unlinkSync } from 'node:fs';
import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import { createValueCodec } from '../../../interop/node/proxy.mjs';

export const name = 'unified-adapter-openclaw-direct-tool';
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
      throw new Error(`openclaw-standin: config.${key} must be a non-empty string`);
    }
  }
  return {
    worker: config.worker,
    socketPath: config.socketPath,
    syncSocketPath: config.syncSocketPath,
    token: config.token,
  };
}

/** Translate one concrete OpenClaw SDK registration into a native DSH tool. */
export async function apply(ctx, config = {}) {
  const connection = connectionConfig(config);
  let endpoint;
  let codec;
  let closed = false;
  const registered = new Map();
  const calls = new Map();

  function valueCodec() {
    return codec ??= createValueCodec(endpoint, { cleanupSignals: true });
  }

  async function disposeAll() {
    closed = true;
    let failure;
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

  ctx.effect(() => () => disposeAll(), 'unified-adapter-openclaw-direct-tool.cleanup');

  const handlers = {
    'adapter.dsh.standin.describe': () => ({
      pid: process.pid,
      nativeDependencies: inject.slice(),
      references: codec?.referenceStats() ?? { localSignals: 0, remoteSignals: 0 },
      tools: [...registered.values()].map(entry => ({
        name: entry.definition.name,
        description: entry.definition.description,
        parameters: entry.definition.parameters,
        registrationOrigin: entry.registrationOrigin,
      })),
      calls: Object.fromEntries(calls),
    }),
    'openclaw.directTool.register': payload => {
      if (closed) throw invalidRequest('standin is shutting down');
      const description = valueCodec().decode(payload?.description);
      if (!description || !Array.isArray(description.tools) || description.tools.length !== 1) {
        throw invalidRequest('register requires exactly one OpenClaw SDK tool description');
      }
      const tool = description.tools[0];
      if (typeof tool.name !== 'string' || tool.name.length === 0
        || typeof tool.execute !== 'function') {
        throw invalidRequest('OpenClaw registration requires a named execute callback');
      }
      if (registered.has(tool.name)) throw invalidRequest(`duplicate OpenClaw tool: ${tool.name}`);
      const definition = {
        name: tool.name,
        description: tool.description,
        parameters: tool.parameters,
        output: {
          schema: {
            type: 'object',
            properties: {
              text: { type: 'string' },
              details: { type: 'object', additionalProperties: true },
            },
            required: ['text', 'details'],
            additionalProperties: false,
          },
          render: (_args, value) => [{ type: 'text', text: value.text }],
          presentationMeta: (_args, value) => ({ openclaw: { details: value.details } }),
        },
        execute: async (args, exec) => {
          calls.set(tool.name, (calls.get(tool.name) ?? 0) + 1);
          const result = await tool.execute(exec.callId, args, exec.signal, undefined);
          const text = result?.content
            ?.filter(block => block?.type === 'text')
            .map(block => block.text)
            .join('\n');
          if (typeof text !== 'string' || !result.details
            || typeof result.details !== 'object' || Array.isArray(result.details)) {
            throw new TypeError('OpenClaw returned an invalid content/details result');
          }
          return { text, details: result.details };
        },
      };
      const disposer = ctx.tools.register(definition);
      registered.set(tool.name, {
        definition,
        disposer,
        registrationOrigin: payload?.restore === true ? 'restore' : 'sdk',
      });
      const unknownFile = process.env.AIOS_DIRECT_TOOL_TEST_UNKNOWN_AFTER_REGISTER;
      if (unknownFile && existsSync(unknownFile)) {
        unlinkSync(unknownFile);
        throw Object.assign(new Error('injected unknown outcome after native registration'), {
          code: 'outcome_unknown',
          stage: 'transport',
          started: true,
        });
      }
      return { name: tool.name };
    },
    'openclaw.directTool.unregister': async payload => {
      const name = payload?.name;
      if (typeof name !== 'string' || name.length === 0) {
        throw invalidRequest('OpenClaw unregister requires a tool name');
      }
      const entry = registered.get(name);
      if (!entry) return { name, registered: false };
      const dropFile = process.env.AIOS_DIRECT_TOOL_TEST_DROP_BEFORE_UNREGISTER;
      if (dropFile && existsSync(dropFile)) {
        unlinkSync(dropFile);
        await endpoint.close();
        return { name, registered: true };
      }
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
