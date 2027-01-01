import assert from 'node:assert/strict';
import { access, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, isAbsolute, join, resolve } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { apply, summarize_events, validateScenario } from './web-benchmark-driver.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const defaultDshRoot = process.env.AIOS_DSH_ROOT
  ?? resolve(here, '../../../../../../dsh-releases/0.3.0-rc.4');

async function exists(path) {
  try {
    await access(path);
    return true;
  } catch {
    return false;
  }
}

async function waitForFile(path, timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (await exists(path)) return;
    await new Promise(resolvePromise => setTimeout(resolvePromise, 15));
  }
  throw new Error(`timed out waiting for ${path}`);
}

test('summarize_events folds sessionStats llm/tool spans and extracts text and tools', () => {
  const events = [
    { type: 'turn/start', time: 1000, data: { turn: 1 } },
    { type: 'step/start', time: 1010, data: { turn: 1, step: 1 } },
    {
      type: 'assistant/message',
      time: 1210,
      data: {
        turn: 1,
        step: 1,
        message: { content: [{ type: 'text', text: 'Hello ' }, { type: 'reasoning', text: 'hidden' }] },
      },
    },
    { type: 'tool/call', time: 1220, data: { turn: 1, step: 1, callId: 'call-1', name: 'bash', arguments: '{"command":"pwd"}' } },
    {
      type: 'tool/result',
      time: 1520,
      data: {
        turn: 1,
        step: 1,
        message: {
          source: { kind: 'tool', callId: 'call-1' },
          isError: false,
          content: [{ type: 'text', text: '/tmp' }],
        },
      },
    },
    { type: 'step/end', time: 1530, data: { turn: 1, step: 1 } },
    { type: 'step/start', time: 1540, data: { turn: 1, step: 2 } },
    {
      type: 'assistant/message',
      time: 1680,
      data: { turn: 1, step: 2, message: { content: [{ type: 'text', text: 'world' }] } },
    },
    { type: 'tool/call', time: 1690, data: { turn: 1, step: 2, callId: 'constructor', name: 'read', arguments: '{}' } },
    {
      type: 'tool/result',
      time: 1695,
      data: {
        turn: 1,
        step: 2,
        message: { source: { kind: 'tool', callId: 'unknown' }, isError: true, content: [{ type: 'text', text: 'miss' }] },
        error: { name: 'Error', code: 'NOT_FOUND' },
      },
    },
    { type: 'turn/end', time: 1700, data: { turn: 1, reason: { kind: 'complete' } } },
  ];
  const snapshot = JSON.parse(JSON.stringify(events));
  const summary = summarize_events(events);
  assert.deepEqual(events, snapshot, 'summarize_events must not mutate its input');
  assert.equal(summary.turnMs, 700);
  assert.equal(summary.llmMs, 200 + 140);
  assert.equal(summary.toolMs, 300);
  assert.equal(summary.assistantText, 'Hello world');
  assert.deepEqual(summary.assistantMessages, ['Hello ', 'world']);
  assert.equal(summary.finalAssistantText, 'world');
  assert.deepEqual(summary.toolNames, ['bash', 'read']);
  assert.deepEqual(summary.toolSpans.map(span => [span.callId, span.durationMs, span.ok]), [
    ['call-1', 300, true],
    ['constructor', null, null],
  ]);
  assert.equal(summary.toolSpans[0].resultText, '/tmp');
  assert.deepEqual(summary.toolResults.map(item => [item.callId, item.isError]), [
    ['call-1', false],
    ['unknown', true],
  ]);
  assert.deepEqual(summarize_events([]), {
    turnMs: 0, llmMs: 0, toolMs: 0, toolSpans: [], toolNames: [], toolResults: [], assistantText: '',
    assistantMessages: [], finalAssistantText: '',
  });
});

function createMockCtx(behavior = {}) {
  const rootListeners = new Map();
  const effects = [];
  const mountedPresets = [];
  const created = [];
  const questionCalls = [];

  function on(event, listener) {
    if (!rootListeners.has(event)) rootListeners.set(event, new Set());
    const set = rootListeners.get(event);
    set.add(listener);
    let active = true;
    return () => {
      if (!active) return;
      active = false;
      set.delete(listener);
    };
  }

  function emitSessionEvent(session, event) {
    for (const listener of [...(rootListeners.get('session/event') ?? [])]) {
      listener(session, event);
    }
  }

  const services = {
    loader: { await: async () => {} },
    profileContext: { name: 'web' },
    webApp: {},
    webServer: {},
    agentPresets: {
      mount: async (agentCtx, preset) => {
        agentCtx.preset = preset;
        mountedPresets.push(preset);
      },
      composedPreset: agentCtx => agentCtx.preset,
    },
    tools: { getAll: () => [{ name: 'read' }, { name: 'bash' }] },
    agents: {
      create: async options => {
        const agentListeners = new Map();
        let pendingText = null;
        let clock = 10_000;
        let disposed = false;
        const entry = {
          sessionId: options.sessionId,
          meta: options.meta,
          agentOptions: options.agentOptions,
          disposeCalls: 0,
        };
        created.push(entry);

        const agentCtx = {
          on(event, listener) {
            if (!agentListeners.has(event)) agentListeners.set(event, []);
            const list = agentListeners.get(event);
            list.push(listener);
            return () => {
              const index = list.indexOf(listener);
              if (index !== -1) list.splice(index, 1);
            };
          },
        };

        const pushEvent = (type, data, offset = 10) => {
          clock += offset;
          emitSessionEvent({ id: options.sessionId }, { type, time: clock, seq: clock, data });
          emitSessionEvent({ id: 'unrelated-session' }, { type: 'turn/start', time: clock, data: { turn: 999 } });
        };

        const agent = {
          id: options.sessionId,
          session: { id: options.sessionId },
          ctx: agentCtx,
          options: { ...options.agentOptions },
          followup(message) {
            pendingText = message.content[0].text;
          },
          async whenIdle() {
            assert.equal(disposed, false, 'cannot run on a disposed agent');
            const text = pendingText;
            const turn = text.startsWith('SECOND') ? 2 : 1;
            pushEvent('turn/start', { turn });
            pushEvent('step/start', { turn, step: 1 }, 5);
            if (text === 'FAIL_ERROR') {
              for (const listener of [...(rootListeners.get('agent/error') ?? [])]) {
                listener({ agent, error: Object.assign(new Error('simulated turn failure'), { code: 'MOCK_FAIL' }) });
              }
              pushEvent('turn/end', { turn, reason: { kind: 'error' } }, 20);
              return;
            }
            pushEvent('assistant/message', {
              turn,
              step: 1,
              message: { content: [{ type: 'text', text: `reply:${text}` }] },
            }, 40);
            if (text.includes('QUESTION')) {
              const questions = [
                { id: 'q1', question: 'Pick', options: [{ label: 'A' }, { label: 'B' }] },
                { id: 'q2', question: 'Free text' },
              ];
              const listeners = agentListeners.get('user-questions/request') ?? [];
              assert.equal(listeners.length, 1, 'expected one scoped question listener');
              const response = await listeners[0]({ agent, questions }, async () => {
                throw new Error('next() must not be called for answer mode');
              });
              questionCalls.push({ text, answers: response.answers });
            }
            pushEvent('turn/end', { turn, reason: { kind: 'complete' } }, 20);
          },
        };

        await options.setup(agentCtx, agent);
        return {
          agent,
          dispose: async () => {
            entry.disposeCalls += 1;
            disposed = true;
            agentListeners.clear();
          },
        };
      },
    },
  };

  return {
    ctx: {
      agents: services.agents,
      on,
      effect(fn) {
        const disposer = fn();
        effects.push(disposer);
      },
      get(key) {
        return services[key];
      },
      logger: { error() {} },
    },
    effects,
    created,
    mountedPresets,
    questionCalls,
    rootListeners,
    behavior,
  };
}

function makeJob(id, texts) {
  return {
    id,
    turns: texts.map(text => ({
      text,
      provider: 'mock-provider',
      model: text.includes('SECOND') ? 'model-b' : 'model-a',
      ...(text.includes('AUTO') ? { questionAnswerer: { mode: 'answer' } } : {}),
      ...(text.includes('EXPLICIT') ? {
        questionAnswerer: { mode: 'answer', answers: [{ id: 'q1', selected: ['B'], custom: 'explicit' }] },
      } : {}),
    })),
  };
}

test('web benchmark driver runs scenario via control files, isolates turns, disposes and continues on failure', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'web-bench-driver-'));
  try {
    const scenarioFile = join(dir, 'scenario.json');
    const controlDir = join(dir, 'control');
    const scenario = {
      cwd: '/tmp/work',
      preset: 'standard',
      warmup: [makeJob('warm-1', ['FIRST_PROMPT', 'SECOND_QUESTION_AUTO'])],
      iterations: [
        makeJob('iter-fail', ['FAIL_ERROR']),
        makeJob('iter-ok', ['THIRD_QUESTION_EXPLICIT']),
      ],
    };
    await writeFile(scenarioFile, JSON.stringify(scenario));

    const mock = createMockCtx();
    apply(mock.ctx, { scenarioFile, controlDir, dshRoot: defaultDshRoot });
    assert.equal(mock.rootListeners.get('session/event').size, 1);
    assert.equal(mock.rootListeners.get('agent/error').size, 1);

    const readyPath = join(controlDir, 'ready.json');
    await waitForFile(readyPath);
    const ready = JSON.parse(await readFile(readyPath, 'utf8'));
    assert.equal(ready.pid, process.pid);
    assert.equal(ready.profile, 'web');
    assert.equal(ready.webApp, true);
    assert.equal(ready.webServer, true);
    assert.equal(mock.created.length, 0, 'no agents created before start file');

    await new Promise(resolvePromise => setTimeout(resolvePromise, 50));
    assert.equal(await exists(join(controlDir, 'results.jsonl')), false);

    await writeFile(join(controlDir, 'start'), 'go\n');
    await waitForFile(join(controlDir, 'measured.json'));
    assert.equal(mock.created.length, 1, 'only warmup runs before the sampler acknowledges');
    assert.equal(await exists(join(controlDir, 'result.json')), false);
    await writeFile(join(controlDir, 'measure'), 'go\n');
    await waitForFile(join(controlDir, 'result.json'));

    const finalResult = JSON.parse(await readFile(join(controlDir, 'result.json'), 'utf8'));
    assert.equal(finalResult.done, true);
    assert.equal(finalResult.ok, false, 'one failed measured job makes overall ok false');
    assert.deepEqual(finalResult.counts, {
      total: 3,
      warmup: 1,
      measured: 2,
      ok: 2,
      failed: 1,
      expectedTotal: 3,
      expectedWarmup: 1,
      expectedMeasured: 2,
    });

    const lines = (await readFile(join(controlDir, 'results.jsonl'), 'utf8')).trim().split('\n');
    assert.equal(lines.length, 3, 'results.jsonl contains all warmup and measured jobs');
    const records = lines.map(line => JSON.parse(line));

    assert.deepEqual(records.map(item => [item.id, item.phase, item.ok]), [
      ['warm-1', 'warmup', true],
      ['iter-fail', 'measured', false],
      ['iter-ok', 'measured', true],
    ]);
    const warm = records[0];
    assert.equal(warm.turns.length, 2);
    assert.ok(warm.createMs >= 0 && warm.disposeMs >= 0);
    assert.ok(Number.isInteger(warm.startedAt) && Number.isInteger(warm.finishedAt));
    assert.equal(warm.turns[0].preset, 'standard');
    assert.deepEqual(warm.turns[0].visibleTools, ['bash', 'read']);
    assert.equal(warm.turns[0].messageId.length > 0, true);
    assert.ok(warm.turns[0].runMs >= 0);
    assert.equal(warm.turns[0].summary.assistantText, 'reply:FIRST_PROMPT');
    assert.equal(warm.turns[1].summary.assistantText, 'reply:SECOND_QUESTION_AUTO');
    assert.ok(warm.turns.every(turn =>
      turn.events.length > 0 && turn.events.every(event => event.data?.turn !== 999)));
    assert.ok(mock.created[0].meta.agentPreset === 'standard');
    assert.equal(mock.created[0].disposeCalls, 1, 'warmup agent disposed once');

    assert.equal(mock.created.length, 3, 'each job used a fresh Agent handle');
    assert.deepEqual(mock.created.map(item => item.sessionId), ['warm-1', 'iter-fail', 'iter-ok']);
    assert.equal(records[1].turns.length, 1);
    assert.equal(records[1].error.message, 'simulated turn failure');
    assert.equal(records[1].turns[0].summary.assistantText, '', 'failed turn has no assistant message');
    assert.equal(mock.created[1].disposeCalls, 1, 'failed job agent still disposed');

    assert.deepEqual(mock.questionCalls[0].answers, [
      { id: 'q1', selected: ['A'] },
      { id: 'q2', selected: [], custom: 'AIOS scripted custom answer' },
    ]);
    assert.deepEqual(mock.questionCalls[1].answers, [{ id: 'q1', selected: ['B'], custom: 'explicit' }]);
    assert.equal(mock.mountedPresets.length, 3);
    assert.equal(isAbsolute(scenarioFile), true);

    for (const disposer of mock.effects) await disposer();
    assert.equal(mock.rootListeners.get('session/event').size, 0, 'session listener removed on cleanup');
    assert.equal(mock.rootListeners.get('agent/error').size, 0, 'error listener removed on cleanup');
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('scenario validation rejects non-answer question modes and bad configs without hanging', async () => {
  assert.throws(() => validateScenario({
    cwd: '/tmp', preset: 'standard', warmup: [], iterations: [makeJob('bad', ['x'])].map(job => {
      job.turns[0].questionAnswerer = { mode: 'hold' };
      return job;
    }),
  }), /unsupported questionAnswerer mode/);
  assert.throws(() => apply(createMockCtx().ctx, { scenarioFile: 'relative.json', controlDir: '/tmp/control' }), /absolute/);

  const dir = await mkdtemp(join(tmpdir(), 'web-bench-invalid-'));
  try {
    const scenarioFile = join(dir, 'bad.json');
    const controlDir = join(dir, 'control');
    await writeFile(scenarioFile, JSON.stringify({
      cwd: '/tmp', preset: 'standard', warmup: [], iterations: [makeJob('bad', ['x'])].map(job => {
        job.turns[0].questionAnswerer = { mode: 'hold' };
        return job;
      }),
    }));
    const mock = createMockCtx();
    apply(mock.ctx, { scenarioFile, controlDir, dshRoot: defaultDshRoot });
    await waitForFile(join(controlDir, 'result.json'));
    const result = JSON.parse(await readFile(join(controlDir, 'result.json'), 'utf8'));
    assert.equal(result.done, true);
    assert.equal(result.ok, false);
    assert.equal(result.error.code, 'invalid_scenario');
    assert.equal(await exists(join(controlDir, 'ready.json')), false);
    for (const disposer of mock.effects) await disposer();
    assert.equal(mock.rootListeners.get('session/event').size, 0);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
