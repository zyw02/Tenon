import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { createServiceMirror } from '../../node/service-mirror.mjs';

export const name = 'unified-adapter-dsh-web-test-driver';
export const inject = ['agents'];

const RUN_ADDRESS = 'adapter.dsh.test.webAgent.run';
const DISPOSE_ADDRESS = 'adapter.dsh.test.webAgent.dispose';
const DESCRIBE_ADDRESS = 'adapter.dsh.test.webAgent.describe';
const CANCEL_ADDRESS = 'adapter.dsh.test.webAgent.cancel';
const RUN_KEYS = new Set([
  'sessionId', 'text', 'cwd', 'provider', 'model',
  'reasoningEffort', 'maxTokens', 'preset',
]);

function invalidRequest(message) {
  return Object.assign(new Error(message), {
    code: 'invalid_request',
    stage: 'admission',
    started: false,
  });
}

function isPlainObject(value) {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

function requireNonEmptyString(value, field) {
  if (typeof value !== 'string' || value.length === 0) {
    throw invalidRequest(`webAgent run requires a non-empty string ${field}`);
  }
  return value;
}

function validateRunPayload(payload) {
  if (!isPlainObject(payload)) {
    throw invalidRequest('webAgent run payload must be a plain object');
  }
  for (const key of Object.keys(payload)) {
    if (!RUN_KEYS.has(key)) throw invalidRequest(`unsupported webAgent run field: ${key}`);
  }
  for (const key of ['sessionId', 'text', 'cwd', 'provider', 'model']) {
    requireNonEmptyString(payload[key], key);
  }
  if (payload.reasoningEffort !== undefined) {
    requireNonEmptyString(payload.reasoningEffort, 'reasoningEffort');
  }
  if (payload.maxTokens !== undefined
    && (!Number.isInteger(payload.maxTokens) || payload.maxTokens <= 0)) {
    throw invalidRequest('webAgent run maxTokens must be a positive integer');
  }
  if (payload.preset !== undefined) {
    requireNonEmptyString(payload.preset, 'preset');
  }
  return payload;
}

async function loadCreateUserMessage(dshRoot) {
  if (typeof dshRoot !== 'string' || dshRoot.length === 0) {
    throw invalidRequest('web test driver requires dshRoot or AIOS_DSH_ROOT');
  }
  const require = createRequire(resolve(dshRoot, 'package.json'));
  const entry = pathToFileURL(require.resolve('@deepseek-ai/dsh-llm')).href;
  const module = await import(entry);
  if (typeof module.createUserMessage !== 'function') {
    throw new Error('dsh-llm does not export createUserMessage');
  }
  return module.createUserMessage;
}

function jsonSnapshot(value) {
  return JSON.parse(JSON.stringify(value));
}

function errorWithOriginal(failure) {
  const message = failure?.message !== undefined ? String(failure.message) : String(failure);
  const error = new Error(message, { cause: failure });
  if (typeof failure?.stack === 'string' && failure.stack.length > 0) {
    error.stack = failure.stack;
  }
  if (failure?.code !== undefined) error.code = failure.code;
  return error;
}

export async function apply(ctx, config = {}) {
  const dshRoot = config.dshRoot ?? process.env.AIOS_DSH_ROOT;
  const createUserMessage = await loadCreateUserMessage(dshRoot);
  const handlers = new Map();
  const sessions = new Map();
  const inFlight = new Set();
  let closing = false;
  let closePromise;

  const runHandler = async rawPayload => {
    const payload = validateRunPayload(rawPayload);
    const { sessionId, text, cwd, provider, model, reasoningEffort, maxTokens, preset } = payload;
    if (closing) throw invalidRequest('web test driver is closing');
    if (inFlight.has(sessionId) || sessions.get(sessionId)?.running) {
      throw Object.assign(
        new Error(`concurrent run rejected for session ${sessionId}`),
        { code: 'session_busy', sessionId },
      );
    }

    inFlight.add(sessionId);
    let record = sessions.get(sessionId);
    let createdHere = false;
    try {
      // The endpoint becomes callable before siblings necessarily finish
      // loading. Wait in the request, not apply(), to avoid self-waiting.
      await ctx.get('loader')?.await();
      if (closing) throw invalidRequest('web test driver is closing');
      if (!record) {
        let handle;
        try {
          handle = await ctx.agents.create({
            sessionId,
            meta: { cwd, agentPreset: preset ?? 'standard' },
            agentOptions: {
              provider,
              model,
              ...(reasoningEffort === undefined ? {} : { reasoningEffort }),
              ...(maxTokens === undefined ? {} : { maxTokens }),
            },
            setup: async agentCtx => {
              const agentPresets = ctx.get('agentPresets');
              if (agentPresets) await agentPresets.mount(agentCtx, preset ?? 'standard');
            },
          });
        } catch (error) {
          sessions.delete(sessionId);
          throw error;
        }
        record = {
          sessionId,
          handle,
          agent: handle.agent,
          preset: preset ?? 'standard',
          eventCount: 0,
          running: false,
          activeRun: undefined,
        };
        createdHere = true;
        sessions.set(sessionId, record);
      }

      record.running = true;
      const runState = { events: [], failure: undefined };
      record.activeRun = runState;
      try {
        const message = createUserMessage({
          content: [{ type: 'text', text }],
          source: { kind: 'user' },
        });
        record.agent.followup(message);
        await record.agent.whenIdle();
        if (runState.failure !== undefined) throw errorWithOriginal(runState.failure);

        const tools = ctx.get('tools');
        const visibleTools = typeof tools?.getAll === 'function'
          ? tools.getAll(record.agent).map(tool => tool.name).sort()
          : [];
        return {
          messageId: message.id,
          events: runState.events.map(jsonSnapshot),
          visibleTools,
          preset: readPreset(record.agent, record.preset),
          profile: ctx.get('profileContext')?.name ?? null,
          webApp: ctx.get('webApp') !== undefined,
          webServer: ctx.get('webServer') !== undefined,
        };
      } finally {
        record.activeRun = undefined;
        record.running = false;
      }
    } catch (error) {
      if (createdHere) {
        try {
          await record.handle.dispose();
          sessions.delete(sessionId);
        } catch (cleanupError) {
          // A live or outcome-unknown handle stays discoverable for an
          // explicit dispose/close retry instead of escaping cleanup.
          throw new AggregateError([error, cleanupError], `webAgent create/run rollback failed for ${sessionId}`);
        }
      }
      throw error;
    } finally {
      inFlight.delete(sessionId);
    }
  };

  function readPreset(agent, fallback) {
    const agentPresets = ctx.get('agentPresets');
    if (typeof agentPresets?.composedPreset !== 'function') return fallback;
    return agentPresets.composedPreset(agent.ctx) ?? fallback;
  }

  const disposeHandler = async (payload = {}) => {
    if (payload !== undefined && payload !== null && !isPlainObject(payload)) {
      throw invalidRequest('webAgent dispose payload must be an object');
    }
    const targetId = payload?.sessionId;
    if (targetId !== undefined && typeof targetId !== 'string') {
      throw invalidRequest('webAgent dispose sessionId must be a string');
    }
    const records = targetId === undefined
      ? [...sessions.values()].reverse()
      : (sessions.has(targetId) ? [sessions.get(targetId)] : []);
    const disposed = [];
    const failures = [];
    for (const record of records) {
      try {
        await record.handle.dispose();
        sessions.delete(record.sessionId);
        disposed.push(record.sessionId);
      } catch (error) {
        failures.push(error);
      }
    }
    if (failures.length > 0) {
      throw new AggregateError(failures, `webAgent dispose failed: ${failures.map(error => error?.stack ?? error).join('\n')}`);
    }
    return { disposed };
  };

  const cancelHandler = async (payload = {}) => {
    if (!isPlainObject(payload)) {
      throw invalidRequest('webAgent cancel payload must be a plain object');
    }
    for (const key of Object.keys(payload)) {
      if (key !== 'sessionId') throw invalidRequest(`unsupported webAgent cancel field: ${key}`);
    }
    const sessionId = requireNonEmptyString(payload.sessionId, 'sessionId');
    const record = sessions.get(sessionId);
    if (!record) throw invalidRequest(`unknown webAgent cancel sessionId: ${sessionId}`);
    record.agent.cancel({ kind: 'user' });
    return { sessionId, cancelled: true, status: record.agent.status };
  };

  const describeHandler = async () => {
    const bash = ctx.get('tools')?.getAll?.().find(tool => tool.name === 'bash');
    return {
      pid: process.pid,
      scheduleAvailable: ctx.get('schedule') !== undefined,
      rootTools: ctx.get('tools')?.getAll?.().map(tool => tool.name).sort() ?? [],
      bashTool: bash ? {
        description: bash.description,
        presentCard: typeof bash.presentCall === 'function'
          ? await bash.presentCall({ command: 'printf PRESENT_CARD_SAMPLE' })
          : null,
      } : null,
      plugins: [...ctx.registry.values()].flatMap(runtime => [...runtime.fibers].map(fiber => ({
        name: fiber.name,
        state: fiber.state,
        ...(fiber._error ? { error: String(fiber._error.message ?? fiber._error) } : {}),
      }))),
      sessions: [...sessions.values()]
        .map(record => ({
          id: record.sessionId,
          status: record.agent?.status ?? (record.running ? 'running' : 'idle'),
          eventCount: record.eventCount,
          preset: readPreset(record.agent, record.preset),
        }))
        .sort((left, right) => (left.id < right.id ? -1 : left.id > right.id ? 1 : 0)),
    };
  };

  handlers.set(RUN_ADDRESS, runHandler);
  handlers.set(DISPOSE_ADDRESS, disposeHandler);
  handlers.set(DESCRIBE_ADDRESS, describeHandler);
  handlers.set(CANCEL_ADDRESS, cancelHandler);

  const disposeSessionListener = ctx.on('session/event', (session, event) => {
    const record = sessions.get(session?.id ?? session?.header?.id);
    if (!record) return;
    record.eventCount += 1;
    if (record.activeRun && (!session || session === record.agent.session)) {
      record.activeRun.events.push(jsonSnapshot(event));
    }
  });
  const disposeErrorListener = ctx.on('agent/error', payload => {
    const target = payload?.agent;
    for (const record of sessions.values()) {
      if (record.agent === target || (target?.id !== undefined && record.sessionId === target.id)) {
        if (record.activeRun) record.activeRun.failure = payload.error;
      }
    }
  });

  let mirror;
  try {
    mirror = await createServiceMirror({
      ctx,
      handlers,
      connection: config,
      dshRoot: config.dshRoot ?? process.env.AIOS_DSH_ROOT,
    });
  } catch (error) {
    try {
      disposeSessionListener();
      disposeErrorListener();
    } catch (listenerError) {
      throw new AggregateError([error, listenerError], 'web test driver listener rollback failed');
    }
    throw error;
  }

  async function close() {
    if (closePromise) return closePromise;
    closing = true;
    closePromise = (async () => {
      const failures = [];
      for (const remove of [disposeSessionListener, disposeErrorListener]) {
        try {
          remove();
        } catch (error) {
          failures.push(error);
        }
      }
      for (const record of [...sessions.values()].reverse()) {
        try {
          await record.handle.dispose();
          sessions.delete(record.sessionId);
        } catch (error) {
          failures.push(error);
        }
      }
      try {
        await mirror.close();
      } catch (error) {
        failures.push(error);
      }
      if (failures.length > 0) {
        throw new AggregateError(failures, `web test driver cleanup failed: ${failures.map(error => error?.stack ?? error).join('\n')}`);
      }
    })();
    try {
      await closePromise;
    } catch (error) {
      closePromise = undefined;
      throw error;
    }
  }

  ctx.effect(() => () => close(), 'unified-adapter-dsh.web-test-driver');
}
