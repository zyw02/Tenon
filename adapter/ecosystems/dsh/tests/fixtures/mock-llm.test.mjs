import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { apply, inject, name } from './mock-llm.mjs';

const defaultDshRoot = fileURLToPath(new URL(
  '../../../../../../dsh-releases/0.3.0-rc.4',
  import.meta.url,
));
const dshRoot = process.env.AIOS_DSH_ROOT ?? defaultDshRoot;

async function collect(iterable) {
  const chunks = [];
  for await (const chunk of iterable) chunks.push(chunk);
  return chunks;
}

test('mock provider emits one read call and then the configured final text', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'unified-adapter-dsh-mock-'));
  try {
    const requestsFile = join(directory, 'requests.jsonl');
    let registration;
    const ctx = {
      llm: {
        registerAdapter(providers, adapter) {
          registration = { providers, adapter };
        },
      },
    };
    await apply(ctx, {
      dshRoot,
      requestsFile,
      script: {
        filePath: '/workspace/example.txt',
        offset: 3,
        limit: 7,
        finalText: 'The file was read.',
      },
    });
    assert.equal(name, 'unified-adapter-dsh-mock-llm');
    assert.deepEqual(inject, ['llm']);
    assert.deepEqual(registration.providers, ['mock']);

    const first = await collect(registration.adapter.stream({
      messages: [{ role: 'user', content: [] }],
      signal: new AbortController().signal,
    }));
    const call = first.find(chunk => chunk.type === 'block-end').block;
    assert.equal(call.name, 'read');
    assert.deepEqual(JSON.parse(call.arguments), {
      file_path: '/workspace/example.txt',
      offset: 3,
      limit: 7,
    });
    assert.deepEqual(first.at(-1), { type: 'finish', reason: { kind: 'tool-calls' } });

    const second = await collect(registration.adapter.stream({
      messages: [
        { role: 'user', content: [] },
        { role: 'tool', content: [{ type: 'text', text: 'contents' }] },
      ],
      signal: new AbortController().signal,
    }));
    assert.equal(second.find(chunk => chunk.type === 'text-delta').text, 'The file was read.');
    assert.deepEqual(second.at(-1), { type: 'finish', reason: { kind: 'stop' } });

    const requests = readFileSync(requestsFile, 'utf8').trim().split('\n').map(JSON.parse);
    assert.equal(requests.length, 2);
    assert.equal(requests[0].messages[0].role, 'user');
    assert.equal(requests[1].messages[1].role, 'tool');
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test('mock provider emits an ordered Bash script before the final text', async () => {
  let registration;
  const ctx = {
    llm: {
      registerAdapter(providers, adapter) {
        registration = { providers, adapter };
      },
    },
  };
  await apply(ctx, {
    dshRoot,
    script: { commands: ['first', 'second'], finalText: 'Bash finished.' },
  });
  const messages = [{ role: 'user', content: [] }];
  for (const [index, command] of ['first', 'second'].entries()) {
    const chunks = await collect(registration.adapter.stream({
      messages,
      signal: new AbortController().signal,
    }));
    const call = chunks.find(chunk => chunk.type === 'block-end').block;
    assert.equal(call.name, 'bash');
    assert.deepEqual(JSON.parse(call.arguments), { command });
    messages.push({ role: 'tool', content: [{ type: 'text', text: `result ${index}` }] });
  }
  const final = await collect(registration.adapter.stream({
    messages,
    signal: new AbortController().signal,
  }));
  assert.equal(final.find(chunk => chunk.type === 'text-delta').text, 'Bash finished.');
});

test('mock provider resolves prior tool result templates in scripted arguments', async () => {
  let registration;
  const ctx = {
    llm: {
      registerAdapter(providers, adapter) {
        registration = { providers, adapter };
      },
    },
  };
  await apply(ctx, {
    dshRoot,
    script: {
      calls: [
        { name: 'schedule_create', arguments: { title: 'first', target: 'this_session' } },
        {
          name: 'schedule_edit',
          arguments: {
            id: '$step0.id',
            expectedUpdatedAt: '$prev.updatedAt',
            prompt: 'updated',
          },
        },
      ],
      finalText: 'done',
    },
  });
  const first = await collect(registration.adapter.stream({
    messages: [{ role: 'user', content: [] }],
    signal: new AbortController().signal,
  }));
  const firstCall = first.find(chunk => chunk.type === 'block-end').block;
  assert.equal(JSON.parse(firstCall.arguments).title, 'first');

  const messages = [
    { role: 'user', content: [] },
    { role: 'tool', content: [{ type: 'text', text: JSON.stringify({ id: 'schedule-1', updatedAt: 'rev-1' }) }] },
  ];
  const second = await collect(registration.adapter.stream({
    messages,
    signal: new AbortController().signal,
  }));
  const secondCall = second.find(chunk => chunk.type === 'block-end').block;
  assert.deepEqual(JSON.parse(secondCall.arguments), {
    id: 'schedule-1',
    expectedUpdatedAt: 'rev-1',
    prompt: 'updated',
  });

  await assert.rejects(async () => {
    for await (const _ of registration.adapter.stream({
      messages: [
        { role: 'user', content: [] },
        { role: 'tool', content: [{ type: 'text', text: 'non-json result' }] },
      ],
      signal: new AbortController().signal,
    })) void _;
  }, /has no prior tool result value/);
});

test('mock provider validates its script without registering a route', async () => {
  let registered = false;
  const ctx = { llm: { registerAdapter() { registered = true; } } };
  await assert.rejects(
    apply(ctx, { dshRoot: resolve(dshRoot), script: { filePath: '' } }),
    /filePath/,
  );
  assert.equal(registered, false);
});

test('mock provider resolves configured inputModalities and records model lookups', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'unified-adapter-dsh-mock-models-'));
  try {
    const modelInfoFile = join(directory, 'model-info.jsonl');
    let registration;
    await apply({ llm: { registerAdapter(_p, adapter) { registration = { adapter }; } } }, {
      dshRoot,
      modelInfoFile,
      models: {
        'vision-model': { inputModalities: ['text', 'image'] },
        'text-model': { inputModalities: ['text'] },
      },
      script: { calls: [{ name: 'read_image', arguments: { file_path: 'a.png' } }], finalText: 'done' },
    });
    const vision = await registration.adapter.resolveModel('mock', 'vision-model', undefined);
    assert.deepEqual(vision, { provider: 'mock', id: 'vision-model', name: 'vision-model', inputModalities: ['text', 'image'] });
    const text = await registration.adapter.resolveModel('mock', 'text-model', undefined);
    assert.deepEqual(text.inputModalities, ['text']);
    const records = readFileSync(modelInfoFile, 'utf8').trim().split('\n').map(JSON.parse);
    assert.deepEqual(records, [{ provider: 'mock', model: 'vision-model' }, { provider: 'mock', model: 'text-model' }]);

    await assert.rejects(
      apply({ llm: { registerAdapter() {} } }, { dshRoot, models: { bad: { inputModalities: ['audio'] } }, script: { filePath: 'x' } }),
      /invalid models/,
    );
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test('mock provider prompt rules select per-turn calls and final text', async () => {
  let registration;
  const ctx = {
    llm: {
      registerAdapter(providers, adapter) {
        registration = { providers, adapter };
      },
    },
  };
  await apply(ctx, {
    dshRoot,
    script: {
      rules: [
        { when: 'load alpha', calls: [{ name: 'skill', arguments: { name: 'alpha-skill' } }], finalText: 'alpha done' },
        { when: 'plain catalog', calls: [], finalText: 'catalog done' },
      ],
      finalText: 'fallback done',
    },
  });
  const user = text => ({ role: 'user', content: [{ type: 'text', text }], source: { kind: 'user' } });
  const messages = [user('load alpha now')];
  const first = await collect(registration.adapter.stream({ messages, signal: new AbortController().signal }));
  assert.equal(first.find(chunk => chunk.type === 'block-end').block.name, 'skill');
  messages.push(
    { role: 'tool', content: [{ type: 'text', text: 'body' }] },
    { role: 'user', content: [{ type: 'text', text: '<available_skills>' }], source: { kind: 'skill-catalog' } },
  );
  const afterTool = await collect(registration.adapter.stream({ messages, signal: new AbortController().signal }));
  assert.equal(afterTool.find(chunk => chunk.type === 'text-delta').text, 'alpha done');
  messages.push(user('plain catalog please'));
  const second = await collect(registration.adapter.stream({ messages, signal: new AbortController().signal }));
  assert.equal(second.find(chunk => chunk.type === 'text-delta').text, 'catalog done');
  await assert.rejects(apply({ llm: { registerAdapter() {} } }, {
    dshRoot,
    script: { rules: [{ when: '', calls: [] }] },
  }), /rules/);
});
