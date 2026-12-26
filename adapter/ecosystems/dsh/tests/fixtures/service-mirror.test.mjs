import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { setTimeout as delay } from 'node:timers/promises';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import { connectEndpoint } from '../../../../interop/node/endpoint.mjs';
import { createValueCodec } from '../../../../interop/node/proxy.mjs';
import { TestHost } from '../../../../interop/node/test/host.mjs';
import { createServiceMirror } from '../../node/service-mirror.mjs';

const DSH_ROOT = fileURLToPath(new URL('../../../../../../dsh-releases/0.3.0-rc.4', import.meta.url));
const require = createRequire(resolve(DSH_ROOT, 'package.json'));
const { Context } = require('@deepseek-ai/cordis');
const TEST_OPTIONS = { timeout: 10_000, concurrency: false };
const FS_DESCRIPTOR = {
  service: 'dsh.fs',
  version: 1,
  methods: [
    { name: 'resolve', sync: false },
    { name: 'stat', sync: false },
    { name: 'readText', sync: false },
    { name: 'processPath', sync: true },
  ],
};

async function withEpoch(epoch, operation) {
  const previous = process.env.AIOS_INTEROP_EPOCH;
  process.env.AIOS_INTEROP_EPOCH = String(epoch);
  try {
    return await operation();
  } finally {
    if (previous === undefined) delete process.env.AIOS_INTEROP_EPOCH;
    else process.env.AIOS_INTEROP_EPOCH = previous;
  }
}

async function fixture(t, { beforeReport } = {}) {
  const host = await TestHost.create();
  await host.addWorker('a', 11);
  await host.addWorker('b', 22);
  const reports = [];
  const handlersB = new Map([
    ['adapter.dsh.sync.report', payload => {
      beforeReport?.(payload);
      reports.push(structuredClone(payload));
      return { accepted: true };
    }],
  ]);
  const b = await withEpoch(22, () => connectEndpoint({
    ...host.options('b'),
    handlers: handlersB,
  }));
  host.provide('adapter.dsh.sync', 'b');
  const ctx = new Context();
  const handlers = new Map();
  const mirror = await withEpoch(11, () => createServiceMirror({
    ctx,
    handlers,
    connection: host.options('a'),
    dshRoot: DSH_ROOT,
    testNativeProvider: 'fs-local',
  }));
  t.after(async () => {
    await mirror.close();
    await b.close();
    await host.close();
  });
  const controller = action => handlers.get(`adapter.dsh.test.nativeProvider.${action}`);
  return { host, ctx, handlers, mirror, reports, controller, b, handlersB };
}

function lastServices(reports) {
  return reports.at(-1)?.services;
}

test('flush gates reports and real fs-local drives native snapshots', TEST_OPTIONS, async t => {
  const { mirror, reports, controller } = await fixture(t);
  await delay(10);
  assert.equal(reports.length, 0, 'must not report before the first flush');
  assert.deepEqual(mirror.nativeSnapshot(), []);

  await mirror.flush();
  assert.equal(reports.length, 1);
  assert.deepEqual(lastServices(reports), []);

  await controller('mount')({ cwd: process.cwd() });
  await mirror.flush();
  assert.deepEqual(lastServices(reports), [FS_DESCRIPTOR]);
  assert.equal(mirror.describe().controller.state, 'mounted');

  await controller('unmount')();
  await mirror.flush();
  assert.deepEqual(lastServices(reports), []);
  assert.equal(mirror.describe().controller.state, 'unmounted');
});

test('remote proxies never replace or impersonate native services', TEST_OPTIONS, async t => {
  const { ctx, mirror, reports, controller } = await fixture(t);
  await mirror.flush();
  await mirror.replace({ services: [FS_DESCRIPTOR] });
  assert.equal(mirror.describe().mirroredServices[0].service, 'dsh.fs');
  assert.equal(typeof ctx.reflect.get('fs').readText, 'function');
  assert.deepEqual(mirror.nativeSnapshot(), [], 'a remote proxy is not a native provider');
  await mirror.flush();
  assert.ok(reports.every(report => report.services.every(service => service.service !== 'dsh.fs')));

  await mirror.replace({ services: [] });
  await controller('mount')({ cwd: process.cwd() });
  await assert.rejects(
    () => mirror.replace({ services: [FS_DESCRIPTOR] }),
    /existing native service|failed to replace/,
  );
  assert.equal(mirror.describe().nativeServices[0].service, 'dsh.fs');

  const disposing = controller('unmount')();
  assert.deepEqual(
    mirror.nativeSnapshot(),
    [],
    'strict ACTIVE lookup must reject a provider that is unloading even if its old value remains stored',
  );
  await disposing;
});

test('native handlers call the real provider and reject unavailable services', TEST_OPTIONS, async t => {
  const { host, handlers, mirror, controller } = await fixture(t);
  const readText = handlers.get('dsh.fs.readText');
  await assert.rejects(
    () => Promise.resolve().then(() => readText({ args: [null, null] }, { version: '1', sync: false })),
    error => error.code === 'dependency_unavailable',
  );

  await controller('mount')({ cwd: process.cwd() });
  const marker = join(host.directory, 'marker.txt');
  await writeFile(marker, 'real fs-local marker\n');
  const resolveHandler = handlers.get('dsh.fs.resolve');
  const target = await resolveHandler({
    args: [marker, {}],
  }, { version: '1', sync: false });
  const processPath = handlers.get('dsh.fs.processPath')({
    args: [target],
  }, { version: '1', sync: true });
  assert.equal(processPath, marker);
  const text = await readText({
    args: [target],
  }, { version: '1', sync: false });
  assert.equal(text, 'real fs-local marker\n');
});

test('failed reports stay dirty and flush retries the full snapshot', TEST_OPTIONS, async t => {
  let failures = 1;
  const { mirror, reports } = await fixture(t, {
    beforeReport() {
      if (failures > 0) {
        failures -= 1;
        throw new Error('injected report failure');
      }
    },
  });
  await assert.rejects(() => mirror.flush(), /injected report failure/);
  assert.equal(mirror.describe().dirty, true);
  assert.equal(reports.length, 0);
  await mirror.flush();
  assert.equal(mirror.describe().dirty, false);
  assert.deepEqual(lastServices(reports), []);
});

test('native registration disposers remain synchronous', TEST_OPTIONS, async t => {
  const { ctx, handlers, mirror } = await fixture(t);
  const tools = new Set();
  const sections = new Set();
  ctx.provide('tools', {
    register(tool) {
      tools.add(tool.name);
      return () => tools.delete(tool.name);
    },
  });
  ctx.provide('systemPrompt', {
    section(section) {
      sections.add(section.name);
      return () => sections.delete(section.name);
    },
    getSectionOrder() {
      return 1;
    },
  });
  const codec = createValueCodec(mirror.endpoint);
  const toolResult = handlers.get('dsh.tools.register')({
    args: [{ name: 'read' }],
  }, { version: '1', sync: true });
  assert.equal(toolResult.$aiosRef.sync, true);
  const toolDisposer = codec.decode(toolResult);
  assert.equal(typeof toolDisposer, 'function');
  assert.equal(toolDisposer().then, undefined);
  assert.equal(tools.size, 0);

  const sectionResult = handlers.get('dsh.systemPrompt.section')({
    args: [{ name: 'deployment:test', text: 'test', order: 1 }],
  }, { version: '1', sync: true });
  assert.equal(sectionResult.$aiosRef.sync, true);
  const sectionDisposer = codec.decode(sectionResult);
  assert.equal(sectionDisposer().then, undefined);
  assert.equal(sections.size, 0);
});

test('close retains failed registrations for a real retry', TEST_OPTIONS, async t => {
  let failures = 1;
  const tools = new Set();
  const { ctx, handlers, mirror } = await fixture(t);
  ctx.provide('tools', {
    register(tool) {
      tools.add(tool.name);
      return () => {
        if (failures > 0) {
          failures -= 1;
          throw new Error('injected close failure');
        }
        return tools.delete(tool.name);
      };
    },
  });
  handlers.get('dsh.tools.register')({
    args: [{ name: 'read' }],
  }, { version: '1', sync: true });
  await assert.rejects(() => mirror.close(), /injected close failure/);
  assert.equal(mirror.describe().nativeRegistrations, 1);
  assert.equal(tools.size, 1);
  await mirror.close();
  assert.equal(mirror.describe().nativeRegistrations, 0);
  assert.equal(tools.size, 0);
});
