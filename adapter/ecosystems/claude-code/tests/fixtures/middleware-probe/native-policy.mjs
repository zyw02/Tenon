import { readFileSync, writeFileSync } from 'node:fs';

export const name = 'unified-adapter-claude-code-native-policy-fixture';
export const inject = ['tools'];

/** Adapter-owned native downstream result used only by the middleware regression. */
export function apply(ctx, config = {}) {
  let downstream;
  // The standin configures its Hook listener before session.start registers
  // this tool. Install the native successor only now, after that listener.
  ctx.on('tools/change', () => {
    if (downstream || !ctx.tools.get('mcp__middleware-probe__probe')) return;
    downstream = ctx.on('tools/execute', async (exec, next) => {
      if (exec.name !== 'mcp__middleware-probe__probe') return next();
      let count = 0;
      try { count = Number(readFileSync(config.countFile, 'utf8')); } catch {}
      count += 1;
      writeFileSync(config.countFile, String(count));
      return {
        value: { text: 'NATIVE_POLICY_RESULT' },
        content: [{ type: 'text', text: 'NATIVE_POLICY_RESULT' }],
        isError: false,
        meta: { nativePolicy: { calls: count } },
        additionalContexts: [{
          id: 'native-policy-context',
          role: 'user',
          source: { kind: 'user' },
          content: [{ type: 'text', text: 'NATIVE_ADDITIONAL_CONTEXT_MARKER' }],
        }],
      };
    });
  });
}
