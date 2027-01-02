import { existsSync, unlinkSync } from 'node:fs';
import { connectEndpoint } from '../../../interop/node/endpoint.mjs';
import { createValueCodec } from '../../../interop/node/proxy.mjs';
import { createOpenClawHookBridge } from './hooks.mjs';

export const name = 'unified-adapter-openclaw-direct-tool';
export const inject = ['tools'];

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

function unavailable(message) {
  return Object.assign(new Error(message), {
    code: 'dependency_unavailable',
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

const NATIVE_DEPENDENCIES = Object.freeze(['tools']);

/**
 * Build the OpenClaw direct-tool handlers without creating a transport.
 * Callers attach the one endpoint that serves these handlers; every handler
 * rejects calls until that endpoint is ready.
 */
export function createOpenClawDirectTool(ctx) {
  let endpoint;
  let codec;
  let closed = false;
  const registered = new Map();
  const calls = new Map();
  const hooks = createOpenClawHookBridge(ctx);

  function requireEndpoint() {
    if (endpoint === undefined) {
      throw unavailable('openclaw direct-tool endpoint is not ready');
    }
    return endpoint;
  }

  function valueCodec() {
    requireEndpoint();
    return codec;
  }

  async function disposeAll() {
    closed = true;
    const failures = [];
    try {
      await hooks.close();
    } catch (error) {
      failures.push(error);
    }
    for (const [name, entry] of [...registered].reverse()) {
      try {
        entry.disposer();
        registered.delete(name);
      } catch (error) {
        failures.push(error);
      }
    }
    if (failures.length > 0) {
      throw new AggregateError(failures, 'OpenClaw direct-tool cleanup failed');
    }
  }

  const handlers = new Map([
    ['adapter.dsh.standin.describe', () => {
      requireEndpoint();
      return {
        pid: process.pid,
        nativeDependencies: [...NATIVE_DEPENDENCIES],
        references: codec.referenceStats(),
        tools: [...registered.values()].map(entry => ({
          name: entry.definition.name,
          description: entry.definition.description,
          parameters: entry.definition.parameters,
          registrationOrigin: entry.registrationOrigin,
        })),
        calls: Object.fromEntries(calls),
        hooks: hooks.describe(),
      };
    }],
    ['openclaw.directTool.configure', payload => {
      if (closed) throw invalidRequest('standin is shutting down');
      const failureFile = process.env.AIOS_OPENCLAW_TEST_CONFIGURE_FAIL_ONCE;
      if (failureFile && existsSync(failureFile)) {
        unlinkSync(failureFile);
        throw Object.assign(new Error('injected OpenClaw configure failure'), {
          code: 'dependency_unavailable',
          stage: 'admission',
          started: false,
        });
      }
      hooks.configure(valueCodec().decode(payload?.description));
      return { configured: true };
    }],
    ['openclaw.directTool.unconfigure', async () => {
      await hooks.close();
      return { configured: false };
    }],
    ['openclaw.directTool.register', payload => {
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
              details: {
                oneOf: [
                  { type: 'object', additionalProperties: true },
                  { type: 'null' },
                ],
              },
            },
            required: ['text', 'details'],
            additionalProperties: false,
          },
          render: (_args, value) => [{ type: 'text', text: value.text }],
          // Null means the original OpenClaw result omitted details; no
          // synthetic empty detail object is attributed to the plugin.
          presentationMeta: (_args, value) => ({ openclaw: { details: value.details } }),
        },
        execute: async (args, exec) => {
          calls.set(tool.name, (calls.get(tool.name) ?? 0) + 1);
          const result = await tool.execute(exec.callId, args, exec.signal, undefined);
          const text = result?.content
            ?.filter(block => block?.type === 'text')
            .map(block => block.text)
            .join('\n');
          const details = result?.details === undefined ? null : result.details;
          if (typeof text !== 'string' || (details !== null
            && (typeof details !== 'object' || Array.isArray(details)))) {
            throw new TypeError('OpenClaw returned an invalid content/details result');
          }
          return { text, details };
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
    }],
    ['openclaw.directTool.unregister', async payload => {
      requireEndpoint();
      const name = payload?.name;
      if (typeof name !== 'string' || name.length === 0) {
        throw invalidRequest('OpenClaw unregister requires a tool name');
      }
      const entry = registered.get(name);
      if (!entry) return { name, registered: false };
      const dropFile = process.env.AIOS_DIRECT_TOOL_TEST_DROP_BEFORE_UNREGISTER;
      if (dropFile && existsSync(dropFile)) {
        unlinkSync(dropFile);
        await requireEndpoint().close();
        return { name, registered: true };
      }
      entry.disposer();
      registered.delete(name);
      return { name, registered: false };
    }],
  ]);

  return {
    handlers,
    attachEndpoint(nextEndpoint) {
      if (nextEndpoint === undefined || nextEndpoint === null) {
        throw new TypeError('openclaw direct-tool endpoint is required');
      }
      if (endpoint !== undefined) {
        throw new Error('openclaw direct-tool endpoint is already attached');
      }
      endpoint = nextEndpoint;
      codec = createValueCodec(endpoint, { cleanupSignals: true });
    },
    disposeAll,
  };
}

/** Translate one concrete OpenClaw SDK registration into a native DSH tool. */
export async function apply(ctx, config = {}) {
  const connection = connectionConfig(config);
  const directTool = createOpenClawDirectTool(ctx);
  ctx.effect(() => () => directTool.disposeAll(), 'unified-adapter-openclaw-direct-tool.cleanup');
  const endpoint = await connectEndpoint({
    ...connection,
    handlers: directTool.handlers,
    onClose: config.onClose,
  });
  directTool.attachEndpoint(endpoint);
}
