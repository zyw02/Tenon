import { createServiceMirror } from './service-mirror.mjs';

export const name = 'unified-adapter-dsh-service-mirror';
// The mirror observes real services. It never declares that a dependency is
// available merely because the bridge itself has started.
export const inject = [];

/** Install the native Cordis observer and remote-service proxy registry. */
export async function apply(ctx, config = {}) {
  const mirror = await createServiceMirror({
    ctx,
    connection: config,
    dshRoot: config.dshRoot ?? process.env.AIOS_DSH_ROOT,
    testNativeProvider: config.testNativeProvider,
  });
  ctx.effect(() => () => mirror.close(), 'unified-adapter-dsh.service-mirror.close');
}
