import { existsSync } from 'node:fs';

export const name = 'unified-adapter-pre-step-repeat-probe';

export function apply(ctx, config = {}) {
  ctx.on('agent/pre-step', async (_payload, next) => {
    if (config.flagFile && existsSync(config.flagFile)) {
      const decision = await next();
      if (decision.kind === 'reject') return decision;
      // Native Cordis next guards against a second call before re-entering dispatch.
      return next();
    }
    return next();
  });
}
