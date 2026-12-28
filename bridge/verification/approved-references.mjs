import assert from 'node:assert/strict'
import { Duplex } from 'node:stream'
import { serveCordisPeer } from '../cordis/index.mjs'
import { referenceGrant, references } from '../cordis/references.mjs'

// Private pipes inherited from the parent Kernel test. Neither process listens
// on a public address. The only grant is for this peer and this connection.
const stream = Duplex.from({ readable: process.stdin, writable: process.stdout })
let completed = 0
await serveCordisPeer(stream, {
  id: 'reader', scope: 'consumer', peer: 'origin', peerScope: 'source',
  plugins: {
    probe: {
      inject: [
        referenceGrant,
        { key: 'test.handles', local: 'handles', version: '1.0',
          methods: ['object', 'callback', 'deferred'], arity: { object: 0, deferred: 0 } },
      ],
      configure(value) { assert.equal(value, null) },
      async activate(host) {
        await host.activate({
          inject: ['operations', 'handles'],
          async apply(ctx) {
            const handles = ctx.get('handles')
            const refs = references(ctx.get('operations'))
            const callback = refs.callback(await handles.callback('blue'))
            assert.deepEqual(await callback(4, 'text'), ['blue', [4, 'text']])
            const retained = await callback.retain()
            await callback.release()
            await assert.rejects(callback(1))
            assert.deepEqual(await retained(2), ['blue', [2]])
            await retained.release()

            const counter = refs.object(await handles.object())
            assert.equal(await counter.get('n'), 0)
            assert.equal(await counter.method('add', 7), 7)
            assert.equal(await counter.get('n'), 7)
            await assert.rejects(counter.method('not-granted'))
            await counter.release()
            await assert.rejects(counter.get('n'))

            const future = refs.future(await handles.deferred())
            const other = await future.retain()
            assert.deepEqual(await Promise.all([future.wait(), other.wait()]), [42, 42])
            await future.release()
            assert.equal(await other.wait(), 42)
            await other.release()
            completed++
          },
        })
      },
    },
  },
})
assert.equal(completed, 2)
