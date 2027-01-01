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
const WEB_FETCH_ADDRESS = 'adapter.dsh.test.webAgent.webFetch';
const TODO_PROBE_ADDRESS = 'adapter.dsh.test.webAgent.todoProbe';
const SKILLS_SNAPSHOT_ADDRESS = 'adapter.dsh.test.webAgent.skillsSnapshot';
const WEB_FETCH_KEYS = new Set(['url', 'abortAfterMs']);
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

function validateWebFetchPayload(payload) {
  if (!isPlainObject(payload)) {
    throw invalidRequest('webAgent webFetch payload must be a plain object');
  }
  for (const key of Object.keys(payload)) {
    if (!WEB_FETCH_KEYS.has(key)) throw invalidRequest(`unsupported webAgent webFetch field: ${key}`);
  }
  requireNonEmptyString(payload.url, 'webFetch url');
  if (payload.abortAfterMs !== undefined
    && (!Number.isSafeInteger(payload.abortAfterMs)
      || payload.abortAfterMs < 1 || payload.abortAfterMs > 60_000)) {
    throw invalidRequest('webFetch abortAfterMs must be an integer in 1..60000');
  }
  return payload;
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
  const require = createRequire(resolve(dshRoot, 'package.json'));
  const { WebError } = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-web')).href);
  const { scopeOf } = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-scope')).href);
  const createUserMessage = await loadCreateUserMessage(dshRoot);
  const handlers = new Map();
  const sessions = new Map();
  const inFlight = new Set();
  let closing = false;
  let closePromise;
  let preStepGateMode = 'off';
  let skillsChanges = 0;
  let disposePreStepGate;
  const projectionChanges = [];
  ctx.inject(['sessionProjections'], scope => {
    const dispose = scope.sessionProjections.onChanged((session, key, _value, seq) => {
      projectionChanges.push({
        sessionId: session?.id ?? session?.header?.id ?? null,
        key,
        seq,
      });
    });
    scope.effect(() => dispose, 'unified-adapter-dsh.test-driver.projection-changes');
  });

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

  const webFetchHandler = async rawPayload => {
    const payload = validateWebFetchPayload(rawPayload);
    const web = ctx.get('web');
    if (!web || typeof web.fetch !== 'function') {
      throw Object.assign(new Error('native ctx.web is unavailable'), {
        code: 'dependency_unavailable',
      });
    }
    const controller = new AbortController();
    const timer = payload.abortAfterMs === undefined
      ? undefined
      : setTimeout(() => controller.abort(new Error('webFetch driver abort')), payload.abortAfterMs);
    try {
      return jsonSnapshot(await web.fetch({ url: payload.url }, controller.signal));
    } catch (error) {
      return {
        name: typeof error?.name === 'string' ? error.name : 'Error',
        code: typeof error?.code === 'string' ? error.code : null,
        isWebError: error instanceof WebError,
        message: typeof error?.message === 'string' ? error.message : String(error),
      };
    } finally {
      if (timer !== undefined) clearTimeout(timer);
    }
  };

  const describeHandler = async () => {
    const bash = ctx.get('tools')?.getAll?.().find(tool => tool.name === 'bash');
    const web = ctx.get('web');
    const webDescription = web ? {
      fetchProviders: web.listProviders().fetch.map(info => {
        const provider = web.fetchProviders?.get(info.id);
        return {
          ...jsonSnapshot(info),
          available: typeof provider?.available === 'function' ? provider.available() : null,
        };
      }),
      fetchReady: await web.fetchReady(),
      fetchReadyForMockRoute: await web.fetchReady('mock'),
    } : null;
    return {
      web: webDescription,
      projectionChanges: projectionChanges.map(entry => ({ ...entry })),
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
          todoProjection: (() => {
            try {
              return ctx.get('sessionProjections')?.stateOf(record.agent.session, 'todos') ?? null;
            } catch {
              return { unregistered: true };
            }
          })(),
          todoProjectionRefs: ctx.get('sessionProjections')?.viewCells?.get('todos')?.refs ?? 0,
          todoProjectionStateVersion: ctx.get('sessionProjections')?.viewCells?.get('todos')?.def?.stateVersion ?? null,
          todoReminderProjection: (() => {
            try {
              return ctx.get('sessionProjections')?.stateOf(record.agent.session, 'todoReminder') ?? null;
            } catch {
              return null;
            }
          })(),
          todoReminderRefs: ctx.get('sessionProjections')?.viewCells?.get('todoReminder')?.refs ?? 0,
          todoReminderStateVersion: ctx.get('sessionProjections')?.viewCells?.get('todoReminder')?.def?.stateVersion ?? null,
          todoWriteVisible: (() => {
            try {
              return ctx.get('tools')?.get('todo_write', record.agent) !== undefined;
            } catch {
              return false;
            }
          })(),
        }))
        .sort((left, right) => (left.id < right.id ? -1 : left.id > right.id ? 1 : 0)),
    };
  };

  handlers.set(RUN_ADDRESS, runHandler);
  handlers.set(DISPOSE_ADDRESS, disposeHandler);
  handlers.set(DESCRIBE_ADDRESS, describeHandler);
  handlers.set(CANCEL_ADDRESS, cancelHandler);
  handlers.set(WEB_FETCH_ADDRESS, webFetchHandler);

  const setPreStepGate = mode => {
    disposePreStepGate?.();
    disposePreStepGate = undefined;
    preStepGateMode = mode;
    if (mode === 'reject') {
      disposePreStepGate = ctx.on('agent/pre-step', async (_payload, next) => {
        await next();
        return { kind: 'reject' };
      });
    } else if (mode === 'abort') {
      disposePreStepGate = ctx.on('agent/pre-step', async (payload, next) => {
        payload.agent.cancel({ kind: 'user' });
        return next();
      });
    } else if (mode === 'marker') {
      disposePreStepGate = ctx.on('agent/pre-step', async (_payload, next) => {
        const decision = await next();
        if (decision.kind === 'reject') return decision;
        return {
          ...decision,
          messages: [...decision.messages, createUserMessage({
            content: [{ type: 'text', text: 'AIOS_PRE_STEP_MARKER' }],
            source: {
              kind: 'pre-step-marker',
              form: 'snapshot',
              sections: [{ name: 'pre-step-marker', text: 'AIOS_PRE_STEP_MARKER' }],
            },
          })],
        };
      });
    }
  };

  const todoProbeHandler = async payload => {
    if (!isPlainObject(payload) || typeof payload.op !== 'string') {
      throw invalidRequest('todoProbe requires a plain object with op');
    }
    const tools = ctx.get('tools');
    const record = payload.sessionId === undefined
      ? undefined : sessions.get(payload.sessionId);
    if (payload.sessionId !== undefined && !record) {
      throw invalidRequest(`unknown todoProbe sessionId: ${payload.sessionId}`);
    }
    const findTodoTool = () => tools?.get?.('todo_write', record?.agent)
      ?? tools?.getAll?.()?.find(tool => tool.name === 'todo_write');
    if (payload.op === 'toolDescription') {
      return { description: findTodoTool()?.description ?? null };
    }
    if (payload.op === 'presentCall') {
      const tool = findTodoTool();
      const presented = await tool?.presentCall?.(payload.args ?? {});
      return { result: presented === undefined ? null : jsonSnapshot(presented) };
    }
    if (payload.op === 'nonAgentExecute') {
      const tool = findTodoTool();
      try {
        const value = await tool.execute(payload.args, { agent: undefined });
        return { ok: true, value: jsonSnapshot(value) };
      } catch (error) {
        return {
          ok: false,
          error: {
            name: error?.domainName ?? error?.name ?? null,
            code: error?.domainCode ?? error?.code ?? null,
            message: typeof error?.message === 'string' ? error.message : String(error),
          },
        };
      }
    }
    if (payload.op === 'seedTodoWrite') {
      if (!record || !Array.isArray(payload.todos)) {
        throw invalidRequest('seedTodoWrite requires sessionId and todos array');
      }
      record.agent.session.append('todo/write', { todos: payload.todos });
      return { ok: true };
    }
    if (payload.op === 'setPreStepGate') {
      if (!['off', 'reject', 'abort', 'marker'].includes(payload.mode)) {
        throw invalidRequest('setPreStepGate mode must be off, reject, abort or marker');
      }
      setPreStepGate(payload.mode);
      return { mode: preStepGateMode };
    }
    throw invalidRequest(`unsupported todoProbe op: ${payload.op}`);
  };
  const skillsSnapshotHandler = async payload => {
    if (payload !== undefined && payload !== null && !isPlainObject(payload)) {
      throw invalidRequest('webAgent skillsSnapshot payload must be an object');
    }
    for (const key of Object.keys(payload ?? {})) {
      if (key !== 'cwd' && key !== 'sessionId' && key !== 'skillName') {
        throw invalidRequest(`unsupported skillsSnapshot field: ${key}`);
      }
    }
    if (payload?.skillName !== undefined) {
      requireNonEmptyString(payload.skillName, 'skillName');
    }
    if (payload?.cwd !== undefined && typeof payload.cwd !== 'string') {
      throw invalidRequest('webAgent skillsSnapshot cwd must be a string');
    }
    if (payload?.sessionId !== undefined && typeof payload.sessionId !== 'string') {
      throw invalidRequest('webAgent skillsSnapshot sessionId must be a string');
    }
    const record = payload?.sessionId === undefined ? undefined : sessions.get(payload.sessionId);
    if (payload?.sessionId !== undefined && !record) {
      throw invalidRequest(`unknown skillsSnapshot sessionId: ${payload.sessionId}`);
    }
    const skills = ctx.get('skills');
    if (typeof skills?.snapshot !== 'function') {
      throw Object.assign(new Error('native skills registry is unavailable'), {
        code: 'dependency_unavailable',
      });
    }
    const scopeKey = record ? scopeOf(record.agent.ctx) ?? record.agent : undefined;
    const controller = new AbortController();
    try {
      const snapshot = await skills.snapshot({
        ...(payload?.cwd === undefined ? {} : { cwd: payload.cwd }),
        ...(scopeKey === undefined ? {} : { scope: scopeKey }),
        signal: controller.signal,
      });
      const skill = payload?.skillName === undefined
        ? undefined
        : jsonSnapshot(await skills.get(payload.skillName, {
          ...(payload?.cwd === undefined ? {} : { cwd: payload.cwd }),
          ...(scopeKey === undefined ? {} : { scope: scopeKey }),
          signal: controller.signal,
        }));
      return { snapshot, skillsChanges, ...(skill === undefined ? {} : { skill }) };
    } finally {
      controller.abort();
    }
  };

  handlers.set(DESCRIBE_ADDRESS, describeHandler);
  handlers.set(SKILLS_SNAPSHOT_ADDRESS, skillsSnapshotHandler);
  handlers.set(TODO_PROBE_ADDRESS, todoProbeHandler);

  const disposeSessionListener = ctx.on('session/event', (session, event) => {
    const record = sessions.get(session?.id ?? session?.header?.id);
    if (!record) return;
    record.eventCount += 1;
    if (record.activeRun && (!session || session === record.agent.session)) {
      record.activeRun.events.push(jsonSnapshot(event));
    }
  });
  const disposeSkillsListener = ctx.on('skills/change', () => {
    skillsChanges += 1;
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
      disposeSkillsListener();
      disposeErrorListener();
      disposePreStepGate?.();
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
      for (const remove of [disposeSessionListener, disposeSkillsListener, disposeErrorListener, disposePreStepGate]) {
        try {
          if (remove) remove();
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
