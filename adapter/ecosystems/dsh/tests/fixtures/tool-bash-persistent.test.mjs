import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { pathToFileURL } from 'node:url';
import { dirname, join, resolve } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const dshRoot = process.env.AIOS_DSH_ROOT
  ?? resolve(here, '../../../../../../dsh-releases/0.3.0-rc.4');
const requireFromDsh = createRequire(join(dshRoot, 'package.json'));

const loadDshModule = name => import(pathToFileURL(requireFromDsh.resolve(name)).href);
const bashModule = await loadDshModule('@deepseek-ai/dsh-tool-bash-persistent');
const { ToolArgsError, ToolContextUnavailableError } = await loadDshModule('@deepseek-ai/dsh-tools');

const DEFAULT_DESCRIPTION = 'Run commands in a persistent bash shell. State, including the current directory and exported environment variables, persists across calls for this agent.';

function captureTool(config = {}, terminals = {}) {
  let registered;
  const effects = [];
  const ctx = {
    terminals,
    workingDirectory: {
      ensure: async () => '/tmp',
    },
    tools: {
      register(tool) {
        registered = tool;
        return () => {};
      },
    },
    effect(fn) {
      effects.push(fn);
      return () => {};
    },
  };
  bashModule.apply(ctx, config);
  assert.ok(registered, 'apply must register one tool');
  return { tool: registered, ctx, effects };
}

test('persistent bash native Config and tool defaults use the upstream description', () => {
  const resolved = bashModule.Config({});
  assert.equal(resolved.backendType, 'shell');
  assert.equal(resolved.timeoutMs, 300_000);
  assert.equal(resolved.maxOutputChars, 16_000);
  assert.equal(resolved.description, DEFAULT_DESCRIPTION);

  const { tool } = captureTool(bashModule.Config({}));
  assert.equal(tool.name, 'bash');
  assert.equal(tool.description, DEFAULT_DESCRIPTION);
  assert.deepEqual(
    tool.presentCall({ command: 'printf HELLO\\n' }),
    { card: 'terminal', title: 'printf HELLO\\n' },
  );
  assert.equal(tool.presentCall({ command: 123 }), undefined);

  const custom = captureTool(bashModule.Config({ description: 'Custom shell description' })).tool;
  assert.equal(custom.description, 'Custom shell description');
});

test('persistent bash native execute rejects blank command and missing owner before terminal use', async () => {
  const calls = { ensure: 0, spawn: 0 };
  const { tool } = captureTool(bashModule.Config({}), {
    spawn: async () => {
      calls.spawn += 1;
      return { sessionId: 'never' };
    },
  });

  await assert.rejects(
    tool.execute({ command: ' \t\n ' }, { signal: new AbortController().signal, agent: {} }),
    error => {
      assert.ok(error instanceof ToolArgsError);
      assert.equal(error.code, 'INVALID_ARGS');
      assert.match(error.message, /command must be a non-empty string/);
      return true;
    },
  );
  await assert.rejects(
    tool.execute({}, { signal: new AbortController().signal, agent: {} }),
    error => error instanceof ToolArgsError && error.code === 'INVALID_ARGS',
  );
  await assert.rejects(
    tool.execute({ command: 'printf NEVER' }, { signal: new AbortController().signal }),
    error => {
      assert.ok(error instanceof ToolContextUnavailableError);
      assert.equal(error.code, 'TOOL_CONTEXT_UNAVAILABLE');
      assert.equal(error.message, 'bash requires an owning agent session');
      return true;
    },
  );
  assert.equal(calls.spawn, 0);

  // An already-aborted caller signal returns without touching terminals or cwd.
  const owner = { ctx: { effect() {} } };
  const aborted = new AbortController();
  aborted.abort({ kind: 'user' });
  const value = await tool.execute({ command: 'printf NEVER' }, { signal: aborted.signal, agent: owner });
  assert.equal(value, '');
  assert.equal(calls.spawn, 0);
});

test('persistent bash native per-owner queue serializes one owner and isolates distinct owners', async () => {
  const sessions = new Map();
  let nextId = 0;
  let activeCommands = 0;
  let peakActive = 0;
  const startedOwners = [];

  const terminals = {
    list(owner) {
      return [...sessions.values()]
        .filter(session => session.owner === owner)
        .map(session => ({ sessionId: session.id, status: { kind: 'running' } }));
    },
    async spawn(owner) {
      const id = `pty-${++nextId}`;
      sessions.set(id, { id, owner, text: '' });
      return { sessionId: id };
    },
    startSend(_owner, id, request) {
      const session = sessions.get(id);
      if (request.text === 'stty -echo; set +H') {
        return {
          done: Promise.resolve({ sessionStatus: { kind: 'running' }, waitReason: 'stdin_read' }),
          readOutput: () => ({ delta: '', truncated: false }),
        };
      }
      const start = request.text.match(/__DSH_PERSISTENT_BASH_START_[0-9a-f-]+__/)?.[0];
      const endPrefix = request.text.match(/__DSH_PERSISTENT_BASH_END_[0-9a-f-]+:/)?.[0];
      assert.ok(start && endPrefix, `wrapped command must carry markers: ${request.text}`);
      const tag = request.text.includes('SLOW_A') ? 'A' : 'B';
      startedOwners.push(`${tag}:${id}`);
      activeCommands += 1;
      peakActive = Math.max(peakActive, activeCommands);
      const done = new Promise(resolvePromise => {
        setTimeout(() => {
          session.text = `${start}\r\nRESULT_${tag}_${id}\r\n${endPrefix}0\r\n`;
          activeCommands -= 1;
          resolvePromise({ sessionStatus: { kind: 'running' }, waitReason: 'stdin_read' });
        }, 60);
      });
      return {
        done,
        readOutput: () => ({ delta: '', truncated: false }),
      };
    },
    read(_owner, id) {
      const text = sessions.get(id).text;
      return { text, totalLines: 4, lineBegin: 0, lineEnd: 4, truncated: false };
    },
    async kill(owner, id) {
      sessions.delete(id);
      return true;
    },
  };

  const { tool } = captureTool(bashModule.Config({}), terminals);
  const ctxA = { ctx: { effect() {} } };
  const ctxB = { ctx: { effect() {} } };

  // Two concurrent calls on the same owner share one shell and one serial queue.
  const [a1, a2] = await Promise.all([
    tool.execute({ command: 'SLOW_A one' }, { signal: new AbortController().signal, agent: ctxA }),
    tool.execute({ command: 'SLOW_A two' }, { signal: new AbortController().signal, agent: ctxA }),
  ]);
  assert.match(a1, /RESULT_A_pty-1/);
  assert.match(a2, /RESULT_A_pty-1/);
  assert.equal(peakActive, 1);
  assert.equal(startedOwners.length, 2);
  assert.equal(new Set(startedOwners).size, 1);

  // Distinct owners run on independent shells without cross-owner queue blocking.
  const [b1, c1] = await Promise.all([
    tool.execute({ command: 'SLOW_A b' }, { signal: new AbortController().signal, agent: ctxA }),
    tool.execute({ command: 'SLOW_B c' }, { signal: new AbortController().signal, agent: ctxB }),
  ]);
  assert.match(b1, /RESULT_A_pty-1/);
  assert.match(c1, /RESULT_B_pty-2/);
  assert.equal(peakActive, 2);
});

test('persistent bash native session signal death and exit N render status and fresh reset message', async () => {
  for (const scenario of [
    { exitCode: null, signal: 'SIGTERM', expectedStatus: '[shell killed by signal: SIGTERM]' },
    { exitCode: 4, signal: null, expectedStatus: '[shell exited: code 4]' },
  ]) {
    const sessions = new Map();
    let nextId = 0;
    const terminals = {
      list() {
        return [...sessions.values()].map(s => ({ sessionId: s.id, status: s.status }));
      },
      async spawn() {
        const id = `pty-${++nextId}`;
        sessions.set(id, { id, status: { kind: 'running' } });
        return { sessionId: id };
      },
      startSend(_owner, id, request) {
        const session = sessions.get(id);
        if (request.text === 'stty -echo; set +H') {
          return {
            done: Promise.resolve({ sessionStatus: session.status, waitReason: 'stdin_read' }),
            readOutput: () => ({ delta: '', truncated: false }),
          };
        }
        const start = request.text.match(/__DSH_PERSISTENT_BASH_START_[0-9a-f-]+__/)[0];
        session.status = { kind: 'exited', exitCode: scenario.exitCode, signal: scenario.signal };
        session.text = `${start}\r\nPARTIAL_DIE\r\n`;
        return {
          done: Promise.resolve({ sessionStatus: session.status, waitReason: 'session_exit' }),
          readOutput: () => ({ delta: 'PARTIAL_DIE\r\n', truncated: false }),
        };
      },
      read(_owner, id) {
        const text = sessions.get(id)?.text ?? '';
        return { text, totalLines: 2, lineBegin: 0, lineEnd: 2, truncated: false };
      },
      async kill(_owner, id) {
        sessions.delete(id);
        return true;
      },
    };
    const { tool } = captureTool(bashModule.Config({}), terminals);
    const result = await tool.execute(
      { command: 'printf PARTIAL_DIE; kill -TERM $$' },
      { signal: new AbortController().signal, agent: { ctx: { effect() {} } } },
    );
    assert.ok(result.includes('PARTIAL_DIE'), result);
    assert.ok(result.includes(scenario.expectedStatus), result);
    assert.ok(result.includes('The persistent bash shell was reset'), result);
  }
});
