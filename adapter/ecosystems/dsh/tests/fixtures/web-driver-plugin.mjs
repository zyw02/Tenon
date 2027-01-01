import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { isDeepStrictEqual } from 'node:util';
import { createServiceMirror } from '../../node/service-mirror.mjs';

export const name = 'unified-adapter-dsh-web-test-driver';
export const inject = ['agents'];

const RUN_ADDRESS = 'adapter.dsh.test.webAgent.run';
const DISPOSE_ADDRESS = 'adapter.dsh.test.webAgent.dispose';
const EVENTS_ADDRESS = 'adapter.dsh.test.webAgent.events';
const DESCRIBE_ADDRESS = 'adapter.dsh.test.webAgent.describe';
const SKILLS_SNAPSHOT_ADDRESS = 'adapter.dsh.test.webAgent.skillsSnapshot';
const CANCEL_ADDRESS = 'adapter.dsh.test.webAgent.cancel';
const WEB_FETCH_ADDRESS = 'adapter.dsh.test.webAgent.webFetch';
const TODO_PROBE_ADDRESS = 'adapter.dsh.test.webAgent.todoProbe';
const PRESENT_PROBE_ADDRESS = 'adapter.dsh.test.webAgent.presentProbe';
const QUESTION_PROBE_ADDRESS = 'adapter.dsh.test.webAgent.questionProbe';
const WEB_FETCH_KEYS = new Set(['url', 'abortAfterMs']);
const RUN_KEYS = new Set([
  'sessionId', 'text', 'cwd', 'provider', 'model',
  'reasoningEffort', 'maxTokens', 'preset', 'questionAnswerer', 'resume',
]);
const QUESTION_ANSWERER_MODES = new Set(['answer', 'hold', 'provider-error', 'no-provider']);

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
  if (payload.resume !== undefined && typeof payload.resume !== 'boolean') {
    throw invalidRequest('webAgent run resume must be a boolean');
  }
  if (payload.questionAnswerer !== undefined) {
    validateQuestionAnswerer(payload.questionAnswerer);
  }
  return payload;
}

function validateQuestionAnswerer(value) {
  if (!isPlainObject(value)) {
    throw invalidRequest('webAgent questionAnswerer must be a plain object');
  }
  for (const key of Object.keys(value)) {
    if (key !== 'mode' && key !== 'answers' && key !== 'delayMs') {
      throw invalidRequest(`unsupported questionAnswerer field: ${key}`);
    }
  }
  if (value.delayMs !== undefined
    && (value.mode !== 'answer' || !Number.isInteger(value.delayMs)
      || value.delayMs < 0 || value.delayMs > 120_000)) {
    throw invalidRequest('questionAnswerer delayMs requires integer 0..120000 in answer mode');
  }
  if (typeof value.mode !== 'string' || !QUESTION_ANSWERER_MODES.has(value.mode)) {
    throw invalidRequest(`unsupported questionAnswerer mode: ${value.mode ?? '<missing>'}`);
  }
  if (value.answers !== undefined) {
    if (value.mode !== 'answer' || !Array.isArray(value.answers)) {
      throw invalidRequest('questionAnswerer answers are only allowed as an array in answer mode');
    }
    for (const answer of value.answers) {
      if (!isPlainObject(answer)) throw invalidRequest('questionAnswerer answer must be a plain object');
      for (const key of Object.keys(answer)) {
        if (key !== 'id' && key !== 'selected' && key !== 'custom') {
          throw invalidRequest(`unsupported questionAnswerer answer field: ${key}`);
        }
      }
      requireNonEmptyString(answer.id, 'questionAnswerer answer id');
      if (!Array.isArray(answer.selected) || !answer.selected.every(item => typeof item === 'string')) {
        throw invalidRequest('questionAnswerer answer selected must be an array of strings');
      }
      if (answer.custom !== undefined && typeof answer.custom !== 'string') {
        throw invalidRequest('questionAnswerer answer custom must be a string');
      }
    }
  }
  return value;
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

function autoQuestionAnswers(questions) {
  return questions.map(question => {
    if (Array.isArray(question.options) && question.options.length > 0) {
      const count = question.multiSelect ? Math.min(2, question.options.length) : 1;
      return { id: question.id, selected: question.options.slice(0, count).map(option => option.label) };
    }
    return { id: question.id, selected: [], custom: 'AIOS scripted custom answer' };
  });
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

export async function createWebTestDriver(ctx, config = {}, options = {}) {
  const dshRoot = config.dshRoot ?? process.env.AIOS_DSH_ROOT;
  const require = createRequire(resolve(dshRoot, 'package.json'));
  const { scopeOf } = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-scope')).href);
  const { WebError } = await import(pathToFileURL(require.resolve('@deepseek-ai/dsh-web')).href);
  const createUserMessage = await loadCreateUserMessage(dshRoot);
  const handlers = options.handlers ?? new Map();
  if (!(handlers instanceof Map)) {
    throw new TypeError('web test driver handlers must be a Map');
  }
  const install = (address, handler) => {
    if (handlers.has(address)) {
      throw new Error(`web test driver duplicate handler address: ${address}`);
    }
    handlers.set(address, handler);
  };
  const sessions = new Map();
  const inFlight = new Set();
  const questionObservations = [];
  const liveAnswererScopes = new Map();
  let closing = false;
  let closePromise;
  let skillsChanges = 0;
  let presentProbeCounter = 0;
  const questionProbeControllers = new Set();
  let preStepGateMode = 'off';
  let disposePreStepGate;

  function installQuestionAnswerer(agentCtx, sessionId, expectedAgent, mode) {
    const listener = async (request, next) => {
      const record = sessions.get(sessionId);
      const answerer = record?.questionAnswerer;
      if (!answerer || answerer.mode === 'no-provider') return next();
      const observation = {
        sessionId,
        agentId: request.agent?.id ?? null,
        exactAgent: request.agent === expectedAgent && request.agent === record.agent,
        questions: jsonSnapshot(request.questions),
        wait: request.wait === undefined ? null : jsonSnapshot(request.wait),
        waitPresent: request.wait !== undefined,
        timeout: request.timeout === undefined ? null : jsonSnapshot(request.timeout),
        timeoutPresent: request.timeout !== undefined,
        multiSelect: request.questions.map(question => question.multiSelect ?? null),
        signal: {
          present: request.signal !== undefined,
          isAbortSignal: request.signal instanceof AbortSignal,
          abortedAtEntry: request.signal?.aborted ?? null,
          abortedDuringHold: false,
        },
        answers: null,
        mode: answerer.mode,
      };
      const startedAt = Date.now();
      questionObservations.push(observation);
      if (answerer.mode === 'answer') {
        if (answerer.delayMs) {
          await new Promise(resolve => setTimeout(resolve, answerer.delayMs));
          observation.signal.abortedAfterDelay = request.signal?.aborted ?? null;
        }
        const answers = answerer.answers
          ? jsonSnapshot(answerer.answers)
          : autoQuestionAnswers(request.questions);
        observation.answers = answers;
        observation.elapsedMs = Date.now() - startedAt;
        return { answers };
      }
      if (answerer.mode === 'provider-error') {
        throw new Error('scripted user-questions answerer provider failure');
      }
      // hold: never fabricate an answer; reject only when the real request signal aborts.
      return await new Promise((resolve, reject) => {
        const signal = request.signal;
        if (!signal) {
          reject(new Error('hold answerer requires a request signal'));
          return;
        }
        const onAbort = () => {
          observation.signal.abortedDuringHold = true;
          reject(signal.reason ?? new Error('question signal aborted'));
        };
        if (signal.aborted) onAbort();
        else signal.addEventListener('abort', onAbort, { once: true });
      });
    };
    return agentCtx.effect(() => {
      const disposeListener = agentCtx.on('user-questions/request', listener, { prepend: true });
      liveAnswererScopes.set(sessionId, {
        sessionId,
        mode,
        scopeMatchesAgent: scopeOf(agentCtx) === expectedAgent,
      });
      return () => {
        disposeListener();
        liveAnswererScopes.delete(sessionId);
      };
    }, 'unified-adapter-dsh.web-test-driver.question-answerer');
  }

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

    let record = sessions.get(sessionId);
    if (record && payload.resume === true) {
      throw invalidRequest(`cannot resume already live session ${sessionId}`);
    }
    if (record && !isDeepStrictEqual(record.questionAnswerer, payload.questionAnswerer)) {
      throw invalidRequest(`questionAnswerer cannot change for existing session ${sessionId}`);
    }
    inFlight.add(sessionId);
    let createdHere = false;
    try {
      // The endpoint becomes callable before siblings necessarily finish
      // loading. Wait in the request, not apply(), to avoid self-waiting.
      await ctx.get('loader')?.await();
      if (closing) throw invalidRequest('web test driver is closing');
      if (!record) {
        let handle;
        try {
          const agentOptions = {
            provider,
            model,
            ...(reasoningEffort === undefined ? {} : { reasoningEffort }),
            ...(maxTokens === undefined ? {} : { maxTokens }),
          };
          const setup = async (agentCtx, setupAgent) => {
            const agentPresets = ctx.get('agentPresets');
            if (agentPresets) await agentPresets.mount(agentCtx, preset ?? 'standard');
            const answererMode = payload.questionAnswerer?.mode;
            if (answererMode !== undefined && answererMode !== 'no-provider') {
              installQuestionAnswerer(agentCtx, sessionId, setupAgent, answererMode);
            }
          };
          handle = payload.resume === true
            ? await ctx.agents.resume({ resumeSessionId: sessionId, agentOptions, setup })
            : await ctx.agents.create({
              sessionId,
              meta: { cwd, agentPreset: preset ?? 'standard' },
              agentOptions,
              setup,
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
          questionAnswerer: payload.questionAnswerer === undefined
            ? undefined
            : jsonSnapshot(payload.questionAnswerer),
          eventCount: 0,
          events: [],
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

  const eventsHandler = async (payload = {}) => {
    if (!isPlainObject(payload)) {
      throw invalidRequest('webAgent events payload must be a plain object');
    }
    for (const key of Object.keys(payload)) {
      if (key !== 'sessionId') throw invalidRequest(`unsupported webAgent events field: ${key}`);
    }
    const sessionId = requireNonEmptyString(payload.sessionId, 'sessionId');
    const record = sessions.get(sessionId);
    if (!record) throw invalidRequest(`unknown webAgent events sessionId: ${sessionId}`);
    return { sessionId, events: record.events.map(jsonSnapshot) };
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
      pid: process.pid,
      scheduleAvailable: ctx.get('schedule') !== undefined,
      questionAnswerers: liveAnswererScopes.size,
      questionAnswererScopes: [...liveAnswererScopes.values()]
        .map(item => ({ ...item }))
        .sort((left, right) => (left.sessionId < right.sessionId ? -1 : left.sessionId > right.sessionId ? 1 : 0)),
      questionObservations: questionObservations.map(item => jsonSnapshot(item)),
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
          userQuestionProjection: (() => {
            try {
              return ctx.get('sessionProjections')?.stateOf(record.agent.session, 'userQuestions') ?? null;
            } catch {
              return { unregistered: true };
            }
          })(),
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

  install(RUN_ADDRESS, runHandler);
  install(DISPOSE_ADDRESS, disposeHandler);
  install(EVENTS_ADDRESS, eventsHandler);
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

  install(DESCRIBE_ADDRESS, describeHandler);
  install(SKILLS_SNAPSHOT_ADDRESS, skillsSnapshotHandler);
  install(CANCEL_ADDRESS, cancelHandler);
  install(WEB_FETCH_ADDRESS, webFetchHandler);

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
  install(TODO_PROBE_ADDRESS, todoProbeHandler);

  const presentProbeHandler = async payload => {
    if (!isPlainObject(payload) || typeof payload.op !== 'string') {
      throw invalidRequest('presentProbe requires a plain object with op');
    }
    for (const key of Object.keys(payload)) {
      if (!['op', 'args', 'sessionId'].includes(key)) {
        throw invalidRequest(`unsupported presentProbe field: ${key}`);
      }
    }
    if (!isPlainObject(payload.args)) {
      throw invalidRequest('presentProbe requires a plain object args');
    }
    let agent;
    if (payload.op === 'nonAgentExecute') {
      agent = undefined;
    } else if (payload.op === 'closedTurnExecute') {
      const sessionId = requireNonEmptyString(payload.sessionId, 'sessionId');
      const record = sessions.get(sessionId);
      if (!record) throw invalidRequest(`unknown presentProbe sessionId: ${sessionId}`);
      agent = record.agent;
    } else {
      throw invalidRequest(`unsupported presentProbe op: ${payload.op}`);
    }
    const tools = ctx.get('tools');
    const tool = tools?.get?.('present', agent)
      ?? tools?.getAll?.()?.find(item => item.name === 'present');
    if (!tool) throw new Error('present tool is not registered on native B');
    const callId = `present-probe-${process.pid}-${++presentProbeCounter}`;
    const controller = new AbortController();
    const exec = {
      token: Symbol('dsh.tool.execution'),
      callId,
      rootCallId: callId,
      name: 'present',
      arguments: payload.args,
      signal: controller.signal,
      agent,
      deferContext() {},
    };
    const boundary = agent === undefined
      ? undefined
      : ctx.get('agents').turnBoundaryOf(agent.session);
    try {
      const value = await tool.execute(payload.args, exec);
      return {
        ok: true,
        callId,
        agentPresent: agent !== undefined,
        openTurnStartSeq: boundary?.openTurnStartSeq ?? null,
        value: jsonSnapshot(value),
      };
    } catch (error) {
      return {
        ok: false,
        callId,
        agentPresent: agent !== undefined,
        openTurnStartSeq: boundary?.openTurnStartSeq ?? null,
        error: {
          name: error?.domainName ?? error?.name ?? null,
          code: error?.domainCode ?? error?.code ?? null,
          message: typeof error?.message === 'string' ? error.message : String(error),
        },
      };
    }
  };
  install(PRESENT_PROBE_ADDRESS, presentProbeHandler);

  const questionErrorInfo = error => ({
    name: typeof error?.name === 'string' ? error.name : 'Error',
    code: error?.code ?? null,
    message: typeof error?.message === 'string' ? error.message : String(error),
  });

  const questionProbeHandler = async rawPayload => {
    if (!isPlainObject(rawPayload) || typeof rawPayload.op !== 'string') {
      throw invalidRequest('questionProbe requires a plain object with op');
    }
    for (const key of Object.keys(rawPayload)) {
      if (!['op', 'sessionId', 'callId', 'answer', 'timeoutMs'].includes(key)) {
        throw invalidRequest(`unsupported questionProbe field: ${key}`);
      }
    }
    const record = rawPayload.sessionId === undefined
      ? undefined : sessions.get(rawPayload.sessionId);
    if (rawPayload.sessionId !== undefined) {
      requireNonEmptyString(rawPayload.sessionId, 'questionProbe sessionId');
      if (!record) throw invalidRequest(`unknown questionProbe sessionId: ${rawPayload.sessionId}`);
    }
    if (rawPayload.op === 'toolSchema') {
      const tools = ctx.get('tools');
      const tool = tools?.get?.('ask_user_question', record?.agent)
        ?? tools?.getAll?.(record?.agent)?.find(item => item.name === 'ask_user_question')
        ?? tools?.getAll?.()?.find(item => item.name === 'ask_user_question');
      if (!tool) throw invalidRequest('ask_user_question is not registered');
      const renderPending = await tool.output.render({}, {
        pending: true, callId: 'sample-call', message: 'sample pending message',
      });
      const renderAnswers = await tool.output.render({}, {
        answers: [{ id: 'q1', selected: ['A'], custom: 'note' }],
      });
      return {
        name: tool.name,
        description: tool.description,
        parameters: jsonSnapshot(tool.parameters),
        outputSchema: jsonSnapshot(tool.output?.schema),
        renderPending: jsonSnapshot(renderPending),
        renderAnswers: jsonSnapshot(renderAnswers),
      };
    }
    if (!record) throw invalidRequest(`questionProbe ${rawPayload.op} requires sessionId`);
    const userQuestions = ctx.get('userQuestions');
    if (typeof userQuestions?.askTimed !== 'function' || typeof userQuestions?.answer !== 'function') {
      throw invalidRequest('native userQuestions askTimed/answer is unavailable');
    }
    if (rawPayload.op === 'waitIdle') {
      await record.agent.whenIdle();
      return { ok: true };
    }
    if (rawPayload.op === 'answer') {
      requireNonEmptyString(rawPayload.callId, 'questionProbe callId');
      if (!isPlainObject(rawPayload.answer) || !Array.isArray(rawPayload.answer.answers)) {
        throw invalidRequest('questionProbe answer requires { answers: array }');
      }
      for (const answer of rawPayload.answer.answers) {
        if (!isPlainObject(answer)) throw invalidRequest('questionProbe answer item must be a plain object');
        for (const key of Object.keys(answer)) {
          if (key !== 'id' && key !== 'selected' && key !== 'custom') {
            throw invalidRequest(`unsupported questionProbe answer item field: ${key}`);
          }
        }
        requireNonEmptyString(answer.id, 'questionProbe answer item id');
        if (!Array.isArray(answer.selected) || !answer.selected.every(item => typeof item === 'string')) {
          throw invalidRequest('questionProbe answer item selected must be string array');
        }
        if (answer.custom !== undefined && typeof answer.custom !== 'string') {
          throw invalidRequest('questionProbe answer item custom must be string');
        }
      }
      try {
        const result = userQuestions.answer(record.agent, rawPayload.callId, jsonSnapshot(rawPayload.answer));
        return { ok: true, result };
      } catch (error) {
        return { ok: false, error: questionErrorInfo(error) };
      }
    }
    if (rawPayload.op === 'badTimeout') {
      if (typeof rawPayload.timeoutMs !== 'number' || !Number.isFinite(rawPayload.timeoutMs)) {
        throw invalidRequest('questionProbe badTimeout requires finite timeoutMs');
      }
      const controller = new AbortController();
      try {
        const value = await userQuestions.askTimed({
          questions: [{ id: 'probe-timeout', question: 'Probe timeout?' }],
          agent: record.agent,
          signal: controller.signal,
        }, 'unified-adapter-bad-timeout-probe', rawPayload.timeoutMs);
        return { ok: true, value: jsonSnapshot(value) };
      } catch (error) {
        return { ok: false, error: questionErrorInfo(error) };
      } finally {
        controller.abort();
      }
    }
    if (rawPayload.op === 'duplicateWait') {
      requireNonEmptyString(rawPayload.callId, 'questionProbe callId');
      const timeoutMs = rawPayload.timeoutMs === undefined ? 30_000 : rawPayload.timeoutMs;
      if (!Number.isInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 60_000) {
        throw invalidRequest('questionProbe duplicateWait timeoutMs must be integer 1..60000');
      }
      const firstController = new AbortController();
      questionProbeControllers.add(firstController);
      const firstRequest = () => ({
        questions: [{ id: 'probe-dup', question: 'Probe duplicate wait?' }],
        agent: record.agent,
        signal: new AbortController().signal,
      });
      try {
        const first = userQuestions.askTimed({
          ...firstRequest(), signal: firstController.signal,
        }, rawPayload.callId, timeoutMs).then(
          value => ({ ok: true, value: jsonSnapshot(value) }),
          error => ({ ok: false, error: questionErrorInfo(error) }),
        );
        const secondError = await userQuestions.askTimed(
          firstRequest(), rawPayload.callId, timeoutMs,
        ).then(() => null, error => questionErrorInfo(error));
        firstController.abort(new Error('aios duplicate wait probe cleanup'));
        const firstOutcome = await first;
        const third = await userQuestions.askTimed(firstRequest(), rawPayload.callId, 150).then(
          value => ({ ok: true, value: jsonSnapshot(value) }),
          error => ({ ok: false, error: questionErrorInfo(error) }),
        );
        return { ok: true, secondError, firstOutcome, third };
      } finally {
        firstController.abort();
        questionProbeControllers.delete(firstController);
      }
    }
    throw invalidRequest(`unsupported questionProbe op: ${rawPayload.op}`);
  };
  install(QUESTION_PROBE_ADDRESS, questionProbeHandler);

  const disposeSessionListener = ctx.on('session/event', (session, event) => {
    const record = sessions.get(session?.id ?? session?.header?.id);
    if (!record) return;
    record.eventCount += 1;
    if (!session || session === record.agent.session) {
      const snapshot = jsonSnapshot(event);
      record.events.push(snapshot);
      if (record.activeRun) record.activeRun.events.push(snapshot);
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

  function disposeListeners() {
    const failures = [];
    for (const remove of [disposeSessionListener, disposeSkillsListener, disposeErrorListener, disposePreStepGate]) {
      try {
        if (remove) remove();
      } catch (error) {
        failures.push(error);
      }
    }
    return failures;
  }

  async function connect() {
    if (mirror !== undefined || closePromise !== undefined) {
      throw new Error('web test driver is already connected or closed');
    }
    try {
      mirror = await createServiceMirror({
        ctx,
        handlers,
        connection: config,
        dshRoot: config.dshRoot ?? process.env.AIOS_DSH_ROOT,
      });
    } catch (error) {
      const failures = disposeListeners();
      if (failures.length > 0) {
        throw new AggregateError([error, ...failures], 'web test driver listener rollback failed');
      }
      throw error;
    }
    return mirror;
  }

  async function close() {
    if (closePromise) return closePromise;
    closing = true;
    closePromise = (async () => {
      const failures = [];
      for (const controller of questionProbeControllers) controller.abort();
      questionProbeControllers.clear();
      failures.push(...disposeListeners());
      for (const record of [...sessions.values()].reverse()) {
        try {
          await record.handle.dispose();
          sessions.delete(record.sessionId);
        } catch (error) {
          failures.push(error);
        }
      }
      if (mirror !== undefined) {
        try {
          await mirror.close();
        } catch (error) {
          failures.push(error);
        }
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

  return { handlers, connect, close };
}

export async function apply(ctx, config = {}) {
  const driver = await createWebTestDriver(ctx, config);
  await driver.connect();
  ctx.effect(() => () => driver.close(), 'unified-adapter-dsh.web-test-driver');
}
