import assert from 'node:assert/strict'
import { Duplex } from 'node:stream'
import { serveCordisPeer } from '../cordis/index.mjs'
import { values, readValue } from '../cordis/values.mjs'

const stream = Duplex.from({ readable: process.stdin, writable: process.stdout })
let completed = 0
await serveCordisPeer(stream, {
  id: 'client', scope: 'client-app', peer: 'server', peerScope: 'server-app',
  plugins: {
    probe: {
      inject: [{ key: 'typed-values', local: 'echo', version: '1.0', methods: ['typed', 'json'] }],
      configure(value) { assert.equal(value, null) },
      async activate(host) {
        await host.activate({
          inject: ['echo'],
          async apply(ctx) {
            const echo = ctx.get('echo')
            const amount = -900719925474099312345678901234567890n
            const bytes = Uint8Array.from({ length: 65536 }, (_, i) => i % 251)
            const record = values.record({
              time: values.time('23:59:59.000000001'),
              date: values.date('2000-02-29'),
              instant: values.instant('2024-02-29T00:00:00.123456789Z'),
              local: values.datetime('2024-02-29T23:59:59.987654321'),
              amount: values.bigint(amount),
              price: values.decimal('10000000000000000000.01000'),
              identifier: values.uuid('a9a6bdf2-e8f5-490a-8f13-6bc9cf189492'),
              tags: values.set(new Set([1, '1', true])),
              entries: values.map(new Map([['z', false], ['a', 'text']])),
              bytes: values.bytes(bytes),
            })
            const returned = await echo.typed(record)
            assert.deepEqual(returned, record)
            const result = readValue(returned)
            assert.equal(result.amount, amount)
            assert.equal(result.price.value, '10000000000000000000.01000')
            assert.deepEqual([...result.entries], [['z', false], ['a', 'text']])
            assert.deepEqual([...result.tags], [1, '1', true])
            assert.deepEqual(result.bytes, bytes)
            const ordinary = { type: 'bytes', value: 'not base64' }
            assert.deepEqual(await echo.json(ordinary), ordinary)
            completed++
          },
        })
      },
    },
  },
})
assert.equal(completed, 2)
