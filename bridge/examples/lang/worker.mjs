// One implementation, usable as a Node.js or Bun process.
import { Duplex } from 'node:stream'
import { serveCordisPeer } from '../../cordis/index.mjs'

const format = {
  inject: [{ key: 'lookup', version: '1.0', methods: ['label'] }],
  provide: [{ key: 'render', version: '1.0', methods: ['format', 'pid'], arity: { pid: 0 } }],
  configure(color) {
    if (!['blue', 'green'].includes(color)) throw new Error('unknown color')
    return color
  },
  async activate(host, color) {
    await host.activate({
      inject: ['lookup'],
      apply(ctx) {
        ctx.provide('render', {
          async format(id) { return color + '/' + await ctx.lookup.label(id) },
          pid() { return process.pid },
        })
      },
    })
  },
}
const { AIOS_BRIDGE_ID: id, AIOS_BRIDGE_SCOPE: scope, AIOS_BRIDGE_PEER: peer } = process.env
await serveCordisPeer(Duplex.from({ readable: process.stdin, writable: process.stdout }),
  { id, scope, peer, plugins: { format } })
