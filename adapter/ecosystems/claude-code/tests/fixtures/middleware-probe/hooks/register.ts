import type { Register } from 'claude-code'

export const register: Register = (on) => {
  on('session.start', async ($, e, next) => {
    await $.tool.register({
      name: 'probe',
      description: 'Exercise replay-safe catch and native result preservation.',
      inputSchema: { type: 'object', additionalProperties: false, properties: {} },
    })
    return next(e)
  })

  on('tool.call', { tool: 'mcp__middleware-probe__probe' }, async ($, e, next) => {
    await next(e)
    throw new Error('injected failure after delegation')
  }).catch(async ($, e, next) => {
    if (!next.called || !next.error) {
      return { result: 'catch did not receive called/error state', isError: true }
    }
    return next(e)
  })
}
