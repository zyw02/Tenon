// A pair of unmodified Cordis contexts communicating only via an AIOS relay.
// The third service asks the publisher for a single summary.
import { Duplex } from 'node:stream'
import { serveCordisPeer } from '../cordis/index.mjs'
const event = mode => ({ name: 'mesh/' + mode, mode, version: '1.0' })
const events = ['emit', 'parallel', 'serial', 'waterfall'].map(event)
const ready = { key: 'ready', methods: ['name'], version: '1.0', arity: { name: 0 } }
const source = {
  inject: [ready],
  provide: [{ key: 'check', methods: ['run'], version: '1.0' }],
  sendEvents: events,
  configure: v => v,
  async activate(host) {
    await host.activate({
      inject: ['ready'],
      apply(ctx) {
        ctx.provide('check', {
          async run(n) {
            const owner = await ctx.ready.name()
            ctx.emit('mesh/emit', n)
            await ctx.parallel('mesh/parallel', n + 1)
            const count = await ctx.serial('mesh/serial', owner)
            const result = await ctx.waterfall('mesh/waterfall', n, () => 'terminal')
            return [owner, count, result]
          },
        })
      },
    })
  },
}
const sink = {
  provide: [ready],
  receiveEvents: events,
  configure: v => v,
  async activate(host, name) {
    await host.activate({
      apply(ctx) {
        let count = 0
        ctx.provide('ready', { async name() { return name } })
        ctx.on('mesh/emit', n => { count += n })
        ctx.on('mesh/parallel', async n => { await Promise.resolve(); count += n })
        ctx.on('mesh/serial', () => count)
        ctx.on('mesh/waterfall', async (n, next) => n ? name + '(' + await next() + ')' : 'veto')
      },
    })
  },
}
const { AIOS_BRIDGE_ID: id, AIOS_BRIDGE_SCOPE: scope, AIOS_BRIDGE_PEER: peer } = process.env
const plugins = id === 'source' ? { source } : { sink }
await serveCordisPeer(Duplex.from({ readable: process.stdin, writable: process.stdout }),
  { id, scope, peer, plugins })
