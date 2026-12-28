import assert from 'node:assert/strict'
import { Duplex } from 'node:stream'
import { currentCall } from '../../sdk/cordis/index.mjs'
import { serveCordisPeer } from '../cordis/index.mjs'
import { publishReferences, referenceOffer } from '../cordis/publisher.mjs'

const handles = {
  key: 'test.handles', local: 'handles', version: '1.0',
  methods: ['callback', 'deferred', 'object', 'revoke'],
  arity: { object: 0, deferred: 0 },
}
const stream = Duplex.from({ readable: process.stdin, writable: process.stdout })
const activations = []
await serveCordisPeer(stream, {
  id: 'origin', scope: 'source', peer: 'reader', peerScope: 'consumer',
  plugins: {
    probe: {
      provide: [referenceOffer, handles],
      configure(value) { assert.equal(value, null) },
      async activate(host, config, signal) {
        await host.activate({
          apply(ctx) {
            const refs = publishReferences(ctx, signal, { capacity: 4, timeout: 5000, currentCall })
            activations.push(signal)
            ctx.provide('handles', {
              async callback(label) {
                return refs.function(args => [label, args])
              },
              async deferred() {
                return refs.future(5000, async () => 42)
              },
              async object() {
                let n = 0
                return refs.object(op => {
                  if (op.Get === 'n') return n
                  if (op.Method?.[0] === 'add') {
                    const [amount] = op.Method[1]
                    if (Number.isSafeInteger(amount)) return n += amount
                  }
                  throw new Error('unknown property or method')
                })
              },
              async revoke(handle) {
                refs.revoke(handle)
                return null
              },
            })
          },
        })
      },
    },
  },
})
assert.equal(activations.length, 2)
assert(activations.every(signal => signal.aborted))
