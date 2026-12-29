// Test-only Web Agent driver that also hosts the OpenClaw direct-tool
// standin on the same single interop endpoint. Production `web` profile code
// does not import this fixture or the OpenClaw standin.
import { createOpenClawDirectTool } from '../../node/standin-plugin.mjs';
import { createWebTestDriver } from '../../../dsh/tests/fixtures/web-driver-plugin.mjs';

export const name = 'unified-adapter-openclaw-web-direct-tool-driver';
export const inject = ['agents', 'tools'];

export async function apply(ctx, config = {}) {
  const handlers = new Map();
  const directTool = createOpenClawDirectTool(ctx);
  for (const [address, handler] of directTool.handlers) {
    if (handlers.has(address)) {
      throw new Error(`combined driver duplicate handler address: ${address}`);
    }
    handlers.set(address, handler);
  }

  const driver = await createWebTestDriver(ctx, config, { handlers });
  let mirror;
  let connected = false;
  let closePromise;

  async function close() {
    if (closePromise) return closePromise;
    closePromise = (async () => {
      const failures = [];
      try {
        await directTool.disposeAll();
      } catch (error) {
        failures.push(error);
      }
      try {
        await driver.close();
      } catch (error) {
        failures.push(error);
      }
      if (failures.length > 0) {
        throw new AggregateError(
          failures,
          `combined web direct-tool driver cleanup failed: ${failures.map(error => error?.stack ?? error).join('\n')}`,
        );
      }
    })();
    try {
      await closePromise;
    } catch (error) {
      closePromise = undefined;
      throw error;
    }
  }

  try {
    mirror = await driver.connect();
    connected = true;
    directTool.attachEndpoint(mirror.endpoint);
  } catch (error) {
    const failures = [error];
    try {
      await directTool.disposeAll();
    } catch (cleanupError) {
      failures.push(cleanupError);
    }
    if (connected) {
      try {
        await close();
      } catch (cleanupError) {
        failures.push(cleanupError);
      }
    }
    if (failures.length > 1) {
      throw new AggregateError(failures, 'combined web direct-tool driver startup rollback failed');
    }
    throw error;
  }

  ctx.effect(() => () => close(), 'unified-adapter-openclaw-web-direct-tool-driver');
}
