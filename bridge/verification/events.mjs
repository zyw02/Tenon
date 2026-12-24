import { strict as assert } from 'node:assert'

const topic = (name, mode) => ({ name: 'probe/' + name, mode, version: '1.0' })
const share = [topic('notice', 'emit'), topic('fan', 'parallel')]
export const grants = {
  sendEvents: [...share, topic('answer', 'serial'), topic('nested', 'serial'), topic('rust', 'waterfall')],
  receiveEvents: [...share, topic('color', 'serial'), topic('gate', 'bail'), topic('js', 'waterfall')],
}

export function probe(ctx, color) {
  let fan = 0
  const messages = []
  ctx.on('probe/notice', data => messages.push(data))
  ctx.on('probe/fan', async () => {
    await new Promise(resolve => setImmediate(resolve))
    fan++
  })
  // Cordis keeps iterating after false. "none" must produce no decision.
  ctx.on('probe/color', () => false)
  ctx.on('probe/color', input => input === 'none' ? undefined : color)
  ctx.on('probe/gate', input => input === 'stop' ? color : undefined)
  ctx.on('probe/js', async (input, next) => {
    if (input === 'deny') return 'blocked'
    const result = await next()
    assert.throws(next, /called multiple times/)
    return color + '(' + result + ')'
  })
  ctx.provide('round', {
    async start() {
      assert.equal(fan, 1)
      assert.deepEqual(messages, ['rust-0', 'rust-1', 'rust-2'])
      for (let i = 0; i < 3; i++) ctx.emit('probe/notice', 'js-' + i)
      await ctx.parallel('probe/fan', 'from-js')
      assert.equal(fan, 2)
      assert.deepEqual(messages, ['rust-0', 'rust-1', 'rust-2', 'js-0', 'js-1', 'js-2'])
      assert.equal(await ctx.serial('probe/answer', 'allow'), true)
      assert.equal(await ctx.serial('probe/answer', 'pass'), undefined)
      for (const item of ['null', 'false']) {
        await assert.rejects(ctx.serial('probe/nested', item), /cannot represent this stop value/)
      }
      let ran = 0
      const run = () => { ran++; return 'js' }
      assert.equal(await ctx.waterfall('probe/rust', 'deny', run), 'veto')
      assert.equal(ran, 0)
      assert.equal(await ctx.waterfall('probe/rust', 'go', run), 'rust(js)')
      assert.equal(ran, 1)
      return 'remote checked'
    },
  })
}
