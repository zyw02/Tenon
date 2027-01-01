import { access, mkdir, readFile, rename, rm, writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { isAbsolute, join, resolve } from 'node:path';
import { performance } from 'node:perf_hooks';
import { pathToFileURL } from 'node:url';

export const name = 'unified-adapter-dsh-web-benchmark-driver';
export const inject = ['agents'];

const START_POLL_MS = 20;

function isPlainObject(value) {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

function invalid(message) {
  return Object.assign(new Error(message), { code: 'invalid_scenario' });
}

function requireNonEmptyString(value, field) {
  if (typeof value !== 'string' || value.length === 0) {
    throw invalid(`${field} must be a non-empty string`);
  }
  return value;
}

function jsonSnapshot(value) {
  return JSON.parse(JSON.stringify(value));
}

function errorInfo(failure) {
  if (failure === undefined || failure === null) return null;
  const info = {
    name: typeof failure?.name === 'string' ? failure.name : 'Error',
    message: failure?.message !== undefined ? String(failure.message) : String(failure),
  };
  if (failure?.code !== undefined && failure?.code !== null) info.code = failure.code;
  return info;
}

function errorWithOriginal(failure) {
  const message = failure?.message !== undefined ? String(failure.message) : String(failure);
  const error = new Error(message, { cause: failure });
  if (typeof failure?.stack === 'string' && failure.stack.length > 0) error.stack = failure.stack;
  if (failure?.code !== undefined) error.code = failure.code;
  return error;
}

function validateQuestionAnswerer(value) {
  if (!isPlainObject(value)) throw invalid('questionAnswerer must be a plain object');
  for (const key of Object.keys(value)) {
    if (key !== 'mode' && key !== 'answers') {
      throw invalid(`unsupported questionAnswerer field: ${key}`);
    }
  }
  if (value.mode !== 'answer') {
    throw invalid(`unsupported questionAnswerer mode: ${value.mode ?? '<missing>'}`);
  }
  if (value.answers !== undefined) {
    if (!Array.isArray(value.answers)) {
      throw invalid('questionAnswerer answers must be an array');
    }
    for (const answer of value.answers) {
      if (!isPlainObject(answer)) throw invalid('questionAnswerer answer must be a plain object');
      for (const key of Object.keys(answer)) {
        if (key !== 'id' && key !== 'selected' && key !== 'custom') {
          throw invalid(`unsupported questionAnswerer answer field: ${key}`);
        }
      }
      requireNonEmptyString(answer.id, 'questionAnswerer answer id');
      if (!Array.isArray(answer.selected) || !answer.selected.every(item => typeof item === 'string')) {
        throw invalid('questionAnswerer answer selected must be an array of strings');
      }
      if (answer.custom !== undefined && typeof answer.custom !== 'string') {
        throw invalid('questionAnswerer answer custom must be a string');
      }
    }
  }
  return value;
}

function validateJob(job, label) {
  if (!isPlainObject(job)) throw invalid(`${label} must be a plain object`);
  requireNonEmptyString(job.id, `${label}.id`);
  if (!Array.isArray(job.turns) || job.turns.length === 0) {
    throw invalid(`${label}.turns must be a non-empty array`);
  }
  job.turns.forEach((turn, index) => {
    const field = `${label}.turns[${index}]`;
    if (!isPlainObject(turn)) throw invalid(`${field} must be a plain object`);
    requireNonEmptyString(turn.text, `${field}.text`);
    requireNonEmptyString(turn.provider, `${field}.provider`);
    requireNonEmptyString(turn.model, `${field}.model`);
    if (turn.reasoningEffort !== undefined) {
      requireNonEmptyString(turn.reasoningEffort, `${field}.reasoningEffort`);
    }
    if (turn.maxTokens !== undefined
      && (!Number.isInteger(turn.maxTokens) || turn.maxTokens <= 0)) {
      throw invalid(`${field}.maxTokens must be a positive integer`);
    }
    if (turn.questionAnswerer !== undefined) validateQuestionAnswerer(turn.questionAnswerer);
  });
  return job;
}

export function validateScenario(value) {
  if (!isPlainObject(value)) throw invalid('scenario must be a plain object');
  requireNonEmptyString(value.cwd, 'scenario.cwd');
  requireNonEmptyString(value.preset, 'scenario.preset');
  if (!Array.isArray(value.warmup)) throw invalid('scenario.warmup must be an array');
  if (!Array.isArray(value.iterations)) throw invalid('scenario.iterations must be an array');
  value.warmup.forEach((job, index) => validateJob(job, `scenario.warmup[${index}]`));
  value.iterations.forEach((job, index) => validateJob(job, `scenario.iterations[${index}]`));
  return value;
}

function extractText(content) {
  if (!Array.isArray(content)) return '';
  let text = '';
  for (const block of content) {
    if (block?.type === 'text' && typeof block.text === 'string') text += block.text;
  }
  return text;
}

/**
 * Fold one turn's captured session events into sessionStats-style wall times
 * (step/start -> assistant/message and tool/call -> tool/result by callId) plus
 * assistant text and executed tool names/results.
 */
export function summarize_events(events) {
  if (!Array.isArray(events)) throw new TypeError('events must be an array');
  let turnMs = 0;
  let llmMs = 0;
  let toolMs = 0;
  let openStep = null;
  const openTurns = new Map();
  const pendingCalls = new Map();
  const toolSpans = [];
  const toolNames = [];
  const toolResults = [];
  const assistantMessages = [];
  let assistantText = '';

  for (const event of events) {
    if (!isPlainObject(event) || typeof event.type !== 'string') continue;
    const data = event.data ?? {};
    const time = typeof event.time === 'number' ? event.time : 0;
    switch (event.type) {
      case 'turn/start':
        openTurns.set(data.turn, time);
        break;
      case 'turn/end': {
        if (openTurns.has(data.turn)) {
          turnMs += Math.max(0, time - openTurns.get(data.turn));
          openTurns.delete(data.turn);
        }
        pendingCalls.clear();
        break;
      }
      case 'step/start':
        openStep = { turn: data.turn, step: data.step, startTime: time };
        break;
      case 'step/end':
        openStep = null;
        break;
      case 'assistant/message': {
        if (openStep !== null && openStep.turn === data.turn && openStep.step === data.step) {
          llmMs += Math.max(0, time - openStep.startTime);
          openStep = null;
        }
        const text = extractText(data.message?.content);
        assistantText += text;
        if (text) assistantMessages.push(text);
        break;
      }
      case 'tool/call': {
        const span = {
          callId: data.callId,
          name: data.name,
          arguments: typeof data.arguments === 'string' ? data.arguments : null,
          startTime: time,
          endTime: null,
          durationMs: null,
          ok: null,
          resultText: null,
        };
        toolSpans.push(span);
        pendingCalls.set(data.callId, span);
        toolNames.push(data.name);
        break;
      }
      case 'tool/result': {
        const message = data.message ?? {};
        const callId = message.source?.callId ?? message.toolCallId ?? data.callId;
        const text = extractText(message.content);
        const isError = message.isError === true || Boolean(data.error);
        toolResults.push({
          callId,
          isError,
          text,
          error: data.error === undefined || data.error === null ? null : jsonSnapshot(data.error),
        });
        if (pendingCalls.has(callId)) {
          const span = pendingCalls.get(callId);
          span.endTime = time;
          span.durationMs = Math.max(0, time - span.startTime);
          span.ok = !isError;
          span.resultText = text;
          toolMs += span.durationMs;
          pendingCalls.delete(callId);
        }
        break;
      }
      default:
        break;
    }
  }

  return {
    turnMs,
    llmMs,
    toolMs,
    toolSpans,
    toolNames,
    toolResults,
    assistantText,
    assistantMessages,
    finalAssistantText: assistantMessages.at(-1) ?? '',
  };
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

async function loadCreateUserMessage(dshRoot) {
  if (typeof dshRoot !== 'string' || dshRoot.length === 0) {
    throw new Error('web benchmark driver requires dshRoot or AIOS_DSH_ROOT');
  }
  const require = createRequire(resolve(dshRoot, 'package.json'));
  const entry = pathToFileURL(require.resolve('@deepseek-ai/dsh-llm')).href;
  const module = await import(entry);
  if (typeof module.createUserMessage !== 'function') {
    throw new Error('dsh-llm does not export createUserMessage');
  }
  return module.createUserMessage;
}

async function writeAtomic(target, content) {
  const temp = `${target}.${process.pid}.${Math.random().toString(36).slice(2)}.tmp`;
  try {
    await writeFile(temp, content, { encoding: 'utf8', mode: 0o600 });
    await rename(temp, target);
  } catch (error) {
    await rm(temp, { force: true }).catch(() => {});
    throw error;
  }
}

function sleep(ms) {
  return new Promise(resolvePromise => setTimeout(resolvePromise, ms));
}

export function apply(ctx, config = {}) {
  if (!isPlainObject(config)
    || typeof config.scenarioFile !== 'string' || !isAbsolute(config.scenarioFile)
    || typeof config.controlDir !== 'string' || !isAbsolute(config.controlDir)) {
    throw invalid('web benchmark driver requires absolute scenarioFile and controlDir paths');
  }
  const scenarioFile = config.scenarioFile;
  const controlDir = config.controlDir;
  const dshRoot = config.dshRoot ?? process.env.AIOS_DSH_ROOT;

  let stopped = false;
  let activeCapture = null;
  let activeHandle = null;
  let removeSessionListener;
  let removeErrorListener;

  removeSessionListener = ctx.on('session/event', (session, event) => {
    if (!activeCapture) return;
    const sessionId = session?.id ?? session?.header?.id;
    if (session === activeCapture.agent?.session || sessionId === activeCapture.sessionId) {
      activeCapture.events.push(jsonSnapshot(event));
    }
  });
  removeErrorListener = ctx.on('agent/error', payload => {
    if (!activeCapture) return;
    const target = payload?.agent;
    if (target === activeCapture.agent
      || (target?.id !== undefined && target.id === activeCapture.sessionId)) {
      if (activeCapture.failure === undefined) activeCapture.failure = payload.error;
    }
  });

  let runPromise;
  const timer = setTimeout(() => {
    runPromise = runBenchmark().catch(async error => {
      const resultPath = join(controlDir, 'result.json');
      await writeAtomic(resultPath, JSON.stringify({
        done: true,
        ok: false,
        error: errorInfo(error),
        startedAt: Date.now(),
        finishedAt: Date.now(),
      }, null, 2) + '\n').catch(() => {});
    });
  }, 0);

  async function cleanup() {
    stopped = true;
    clearTimeout(timer);
    try { removeSessionListener?.(); } catch {}
    try { removeErrorListener?.(); } catch {}
    if (activeHandle) {
      try { await activeHandle.dispose(); } catch {}
    }
    if (runPromise) await runPromise.catch(() => {});
  }

  ctx.effect(() => () => cleanup(), 'unified-adapter-dsh.web-benchmark-driver.cleanup');

  function readPreset(agent, fallback) {
    const agentPresets = ctx.get('agentPresets');
    if (typeof agentPresets?.composedPreset !== 'function') return fallback;
    return agentPresets.composedPreset(agent.ctx) ?? fallback;
  }

  function visibleToolsOf(agent) {
    const tools = ctx.get('tools');
    return typeof tools?.getAll === 'function'
      ? tools.getAll(agent).map(tool => tool.name).sort()
      : [];
  }

  async function waitForSignal(file) {
    while (!stopped) {
      try {
        await access(join(controlDir, file));
        return;
      } catch (error) {
        if (error.code !== 'ENOENT') throw error;
        await sleep(START_POLL_MS);
      }
    }
  }

  async function runBenchmark() {
    const startedAt = Date.now();
    await mkdir(controlDir, { recursive: true });
    const planned = [];
    const records = [];

    try {
      await ctx.get('loader')?.await();
      if (stopped) return;
      const scenario = validateScenario(JSON.parse(await readFile(scenarioFile, 'utf8')));
      const createUserMessage = await loadCreateUserMessage(dshRoot);
      for (const job of scenario.warmup) planned.push({ job, phase: 'warmup' });
      for (const job of scenario.iterations) planned.push({ job, phase: 'measured' });

      await writeAtomic(join(controlDir, 'ready.json'), JSON.stringify({
        pid: process.pid,
        profile: ctx.get('profileContext')?.name ?? null,
        webApp: ctx.get('webApp') !== undefined,
        webServer: ctx.get('webServer') !== undefined,
        readyAt: Date.now(),
      }, null, 2) + '\n');

      await waitForSignal('start');
      if (stopped) return;

      const resultsPath = join(controlDir, 'results.jsonl');
      let measuredMarked = false;
      for (const { job, phase } of planned) {
        if (stopped) break;
        if (phase === 'measured' && !measuredMarked) {
          measuredMarked = true;
          // Tell the sampler the warmup jobs are done so resource samples for
          // measured work are not polluted by cold-start warmup peaks.
          await writeAtomic(join(controlDir, 'measured.json'), JSON.stringify({ measuredAt: Date.now() }) + '\n');
          // A short first job could finish before the sampler's next poll.
          if (scenario.warmup.length) {
            await waitForSignal('measure');
            if (stopped) return;
          }
        }
        const record = await runJob(job, phase, scenario, createUserMessage);
        records.push(record);
        const lines = records.map(item => JSON.stringify(item)).join('\n');
        await writeAtomic(resultsPath, lines.length > 0 ? lines + '\n' : '');
      }

      const warmupRecords = records.filter(item => item.phase === 'warmup');
      const measuredRecords = records.filter(item => item.phase === 'measured');
      const okCount = records.filter(item => item.ok).length;
      const failedCount = records.length - okCount;
      await writeAtomic(join(controlDir, 'result.json'), JSON.stringify({
        done: true,
        ok: failedCount === 0 && records.length === planned.length && !stopped,
        counts: {
          total: records.length,
          warmup: warmupRecords.length,
          measured: measuredRecords.length,
          ok: okCount,
          failed: failedCount,
          expectedTotal: planned.length,
          expectedWarmup: scenario.warmup.length,
          expectedMeasured: scenario.iterations.length,
        },
        startedAt,
        finishedAt: Date.now(),
      }, null, 2) + '\n');
    } catch (error) {
      await writeAtomic(join(controlDir, 'result.json'), JSON.stringify({
        done: true,
        ok: false,
        error: errorInfo(error),
        counts: {
          total: records.length,
          warmup: records.filter(item => item.phase === 'warmup').length,
          measured: records.filter(item => item.phase === 'measured').length,
          ok: records.filter(item => item.ok).length,
          failed: records.filter(item => !item.ok).length,
          expectedTotal: planned.length,
          expectedWarmup: planned.filter(item => item.phase === 'warmup').length,
          expectedMeasured: planned.filter(item => item.phase === 'measured').length,
        },
        startedAt,
        finishedAt: Date.now(),
      }, null, 2) + '\n').catch(() => {});
      ctx.logger?.error?.(`${name}: ${error?.message ?? String(error)}`);
    }
  }

  async function runJob(job, phase, scenario, createUserMessage) {
    const preset = scenario.preset;
    const record = {
      id: job.id,
      phase,
      ok: false,
      error: null,
      createMs: 0,
      turns: [],
      disposeMs: 0,
      startedAt: Date.now(),
      finishedAt: null,
    };
    let handle;
    let disposeAnswerer;
    const jobEvents = [];
    const capture = { sessionId: job.id, agent: undefined, events: jobEvents, failure: undefined };
    activeCapture = capture;
    let failure = null;
    let currentQuestionAnswerer;

    try {
      const firstTurn = job.turns[0];
      const createStart = performance.now();
      try {
        handle = await ctx.agents.create({
          sessionId: job.id,
          meta: { cwd: scenario.cwd, agentPreset: preset },
          agentOptions: {
            provider: firstTurn.provider,
            model: firstTurn.model,
            ...(firstTurn.reasoningEffort === undefined ? {} : { reasoningEffort: firstTurn.reasoningEffort }),
            ...(firstTurn.maxTokens === undefined ? {} : { maxTokens: firstTurn.maxTokens }),
          },
          setup: async (agentCtx, setupAgent) => {
            const agentPresets = ctx.get('agentPresets');
            if (agentPresets) await agentPresets.mount(agentCtx, preset);
            capture.agent = setupAgent;
            disposeAnswerer = agentCtx.on('user-questions/request', async (request, next) => {
              const answerer = currentQuestionAnswerer;
              if (!answerer || answerer.mode !== 'answer') return next();
              const answers = answerer.answers
                ? jsonSnapshot(answerer.answers)
                : autoQuestionAnswers(Array.isArray(request?.questions) ? request.questions : []);
              return { answers };
            }, { prepend: true });
          },
        });
      } finally {
        record.createMs = performance.now() - createStart;
      }
      activeHandle = handle;
      if (!capture.agent) capture.agent = handle.agent;
      const agent = handle.agent ?? capture.agent ?? handle;

      for (const turnSpec of job.turns) {
        if (stopped) break;
        currentQuestionAnswerer = turnSpec.questionAnswerer;
        if (typeof agent.model?.select === 'function') {
          agent.model.select({
            provider: turnSpec.provider,
            model: turnSpec.model,
            ...(turnSpec.reasoningEffort === undefined ? {} : { reasoningEffort: turnSpec.reasoningEffort }),
          });
        }
        if (agent.options && typeof agent.options === 'object') {
          try {
            agent.options.provider = turnSpec.provider;
            agent.options.model = turnSpec.model;
            if (turnSpec.reasoningEffort === undefined) delete agent.options.reasoningEffort;
            else agent.options.reasoningEffort = turnSpec.reasoningEffort;
            if (turnSpec.maxTokens === undefined) delete agent.options.maxTokens;
            else agent.options.maxTokens = turnSpec.maxTokens;
          } catch {
            // Options objects that reject live updates still keep creation-time routing.
          }
        }
        const before = jobEvents.length;
        capture.failure = undefined;
        const turnStartedAt = Date.now();
        const runStart = performance.now();
        let messageId = null;
        let turnError = null;
        try {
          const message = createUserMessage({
            content: [{ type: 'text', text: turnSpec.text }],
            source: { kind: 'user' },
          });
          messageId = message.id;
          agent.followup(message);
          await agent.whenIdle();
          if (capture.failure !== undefined) throw errorWithOriginal(capture.failure);
        } catch (error) {
          turnError = error;
        }
        const runMs = performance.now() - runStart;
        const turnEvents = jobEvents.slice(before).map(jsonSnapshot);
        const turnRecord = {
          messageId,
          runMs,
          events: turnEvents,
          visibleTools: safeRead(() => visibleToolsOf(agent), []),
          preset: safeRead(() => readPreset(agent, preset), preset),
          startedAt: turnStartedAt,
          finishedAt: Date.now(),
          summary: summarize_events(turnEvents),
        };
        if (turnError !== null) turnRecord.error = errorInfo(turnError);
        record.turns.push(turnRecord);
        if (turnError !== null) {
          failure = turnError;
          break;
        }
      }
    } catch (error) {
      failure = error;
    } finally {
      currentQuestionAnswerer = undefined;
      if (handle) {
        const disposeStart = performance.now();
        try {
          await handle.dispose();
        } catch (disposeError) {
          failure ??= disposeError;
        } finally {
          record.disposeMs = performance.now() - disposeStart;
        }
      }
      try { disposeAnswerer?.(); } catch {}
      if (activeHandle === handle) activeHandle = null;
      if (activeCapture === capture) activeCapture = null;
      record.ok = failure === null;
      record.error = errorInfo(failure);
      record.finishedAt = Date.now();
    }
    return record;
  }
}

function safeRead(read, fallback) {
  try {
    return read();
  } catch {
    return fallback;
  }
}
