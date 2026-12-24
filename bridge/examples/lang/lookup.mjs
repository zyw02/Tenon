// A Cordis service visible only through an authorized AIOS connection.
import { Duplex } from 'node:stream'
import { serveCordisPeer } from '../../cordis/index.mjs'

const store = {
  provide: [{ key: 'lookup', version: '1.0', methods: ['label'] }],
  configure(prefix) {
    if (typeof prefix !== 'string' || !prefix.length) throw new Error('expected a label prefix')
    return prefix
  },
  async activate(host, prefix) {
    await host.activate({
      apply(ctx) {
        ctx.provide('lookup', { async label(n) { return prefix + '-' + n } })
      },
    })
  },
}
const { AIOS_BRIDGE_ID: id, AIOS_BRIDGE_SCOPE: scope, AIOS_BRIDGE_PEER: peer } = process.env
await serveCordisPeer(Duplex.from({ readable: process.stdin, writable: process.stdout }),
  { id, scope, peer, plugins: { store } })
