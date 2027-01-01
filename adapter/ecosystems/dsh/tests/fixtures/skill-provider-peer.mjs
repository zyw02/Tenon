// Test-only B peer for synchronous nested skill-provider registration tests.
// Runs in its own thread because synchronous requests pump the caller's event loop.
import { createRequire } from 'node:module';
import { parentPort, workerData } from 'node:worker_threads';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { createServiceMirror } from '../../node/service-mirror.mjs';

process.env.AIOS_INTEROP_EPOCH = String(workerData.epoch);
const require = createRequire(resolve(workerData.dshRoot, 'package.json'));
const { Context } = require('@deepseek-ai/cordis');
const { SkillRegistry } = await import(
  pathToFileURL(require.resolve('@deepseek-ai/dsh-skill')).href
);

class ScopeKeyFixture {
  constructor(id) {
    this.id = id;
  }
}
let scopeSequence = 0;
const lastControllers = [];

const ctx = new Context();
await ctx.plugin(SkillRegistry, {});
const mirror = await createServiceMirror({
  ctx,
  handlers: new Map(),
  connection: workerData.options,
  dshRoot: workerData.dshRoot,
});

const reply = (id, value) => parentPort.postMessage({ id, value });
parentPort.on('message', async message => {
  try {
    if (message.op === 'snapshot') {
      if (message.withRefs) {
        const controller = new AbortController();
        lastControllers.push(controller);
        const options = {
          cwd: message.cwd,
          scope: new ScopeKeyFixture(++scopeSequence),
          signal: controller.signal,
        };
        reply(message.id, await ctx.skills.snapshot(options));
      } else {
        reply(message.id, await ctx.skills.snapshot({ cwd: message.cwd }));
      }
    } else if (message.op === 'get') {
      if (message.withRefs) {
        const controller = new AbortController();
        lastControllers.push(controller);
        const options = {
          cwd: message.cwd,
          scope: new ScopeKeyFixture(++scopeSequence),
          signal: controller.signal,
        };
        reply(message.id, await ctx.skills.get(message.name, options));
      } else {
        reply(message.id, await ctx.skills.get(message.name, { cwd: message.cwd }));
      }
    } else if (message.op === 'describe') {
      reply(message.id, {
        mirror: mirror.describe(),
        nativeSnapshot: mirror.nativeSnapshot(),
        parentSignalsAborted: lastControllers.map(controller => controller.signal.aborted),
      });
    } else if (message.op === 'close') {
      await mirror.close();
      await ctx.fiber.dispose();
      reply(message.id, true);
    }
  } catch (error) {
    parentPort.postMessage({
      id: message.id,
      error: { message: String(error?.message ?? error), stack: error?.stack },
    });
  }
});
parentPort.postMessage({ type: 'ready' });
