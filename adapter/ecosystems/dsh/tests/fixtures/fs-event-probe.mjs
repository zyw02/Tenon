import { appendFileSync, readFileSync } from 'node:fs';

export const name = 'unified-adapter-dsh-fs-event-probe';
export const inject = [];

function intentSummary(value) {
  if (value === undefined) return { kind: 'undefined' };
  if (value === null) return { kind: 'null' };
  return {
    kind: value.kind ?? 'version-guard',
    hasVersion: value.version !== undefined,
  };
}

export function apply(ctx, config) {
  const write = entry => {
    appendFileSync(config.logFile, `${JSON.stringify(entry)}\n`);
  };
  const actorFields = actor => ({
    actorCallId: actor?.callId ?? null,
    sessionId: actor?.agent?.session?.id ?? null,
  });

  for (const [event, label] of [
    ['fs/write-intent', 'write-intent'],
    ['fs/edit-intent', 'edit-intent'],
    ['fs/delete-intent', 'delete-intent'],
  ]) {
    ctx.on(event, async (target, actor, next) => {
      const base = { event: label, path: target.displayPath, ...actorFields(actor) };
      write({ type: 'intent-start', ...base });
      try {
        const outcome = await next();
        write({ type: 'intent-return', ...base, outcome: intentSummary(outcome) });
        return outcome;
      } catch (error) {
        write({ type: 'intent-throw', ...base, code: error?.code ?? null });
        throw error;
      }
    }, { prepend: true });
  }

  ctx.on('fs/observed', (target, observation, actor) => {
    let shouldThrow = false;
    if (config.throwFlagFile) {
      try {
        const selected = readFileSync(config.throwFlagFile, 'utf8').trim();
        shouldThrow = selected.length > 0 && target.displayPath.includes(selected);
      } catch {}
    }
    write({
      type: 'observed',
      path: target.displayPath,
      kind: observation?.kind ?? null,
      hasVersion: observation?.version !== undefined,
      ...actorFields(actor),
      throws: shouldThrow,
    });
    if (shouldThrow) throw new Error('injected synchronous fs/observed failure');
  }, { prepend: true });
}
