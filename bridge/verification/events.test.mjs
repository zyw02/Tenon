import { strict as assert } from 'node:assert'
import test from 'node:test'
import { createHost, encodeEnvelope, protocolVersion } from '../../sdk/cordis/index.mjs'
import { Events } from '../cordis/events.mjs'
import { tag } from '../cordis/stream.mjs'

const local = { source: 'local', scopeId: 'app', revision: 1 }
const peer = { source: 'remote', scopeId: 'device', revision: 3 }
const incoming = { ...peer, protocolVersion, version: '1.0' }
const emit = { name: 'updates', version: '1.0', mode: 'emit' }

test('the host grants only unambiguous public topics and refuses to block the JS sender', () => {
  const policy = (...rows) => new Map(rows.map((receiveEvents, i) => [i, { receiveEvents }]))
  assert.throws(() => new Events({}, policy([emit], [emit])), /duplicate/)
  assert.throws(() => new Events({}, new Map([['app', { sendEvents: [{ ...emit, mode: 'bail' }] }]])),
    /cannot initiate synchronous/)
  for (const changes of [{ mode: 'raw' }, { name: 'internal/service' }, { version: '1.a' }]) {
    assert.throws(() => new Events({}, policy([{ ...emit, ...changes }])), /invalid public/)
  }
  assert.throws(() => new Events({}, new Map([['app', { inject: [{ key: 'aios.bridge.inbox' }] }]])),
    /reserved/)
})

test('ordered deliveries do not reflect, survive a late frame and reject identity or mode confusion', async () => {
  const writes = [], seen = []
  const row = { receiveEvents: [emit], sendEvents: [emit] }
  const bus = new Events({ local, peer, remote: peer.source, write: (...args) => writes.push(args) },
    new Map([['app', row]]))
  const plugin = { host: createHost() }
  const note = (sequence, fields = {}) => ({ ...incoming, kind: 'event', topic: emit.name,
    sequence, payload: 'value', ...fields })
  const deliver = (n, fields) => bus.notify(n, encodeEnvelope(note(n, fields)))
  try {
    plugin.host.ctx.on(emit.name, value => seen.push(value))
    bus.bind(plugin, row).install()
    bus.publish(new Map([['app', plugin]]))
    bus.catalog([{ name: emit.name, major: 1, minor: 0, mode: 'emit' }])
    for (const fields of [{ source: 'other' }, { scopeId: 'other' }, { revision: 4 }, { version: '2.0' },
      { version: '1.1' }, { topic: 'internal/service' }]) {
      assert.throws(() => deliver(1, fields), /identity mismatch|ungranted/)
    }
    assert.throws(() => deliver(2), /out of order/)
    assert.equal(bus.resolve({ key: 'aios.bridge.inbox', method: 'deliver',
      name: peer.source, payload: note(1) }), undefined)
    deliver(1)
    assert.throws(() => deliver(1), /out of order/)
    assert.deepEqual(seen, ['value'])
    assert.equal(writes.length, 0)
    plugin.host.ctx.emit(emit.name, 'here')
    assert.deepEqual(writes[0].slice(0, 3), [tag.notify, 1, 0])
    bus.publish(new Map())
    plugin.retired = true
    deliver(2)
    assert.deepEqual(seen, ['value', 'here'])
    assert.equal(writes.length, 1)
  } finally {
    await plugin.host.close()
  }
})

test('waterfall control cannot resume using a made-up ticket or another pending parent', async () => {
  const item = { name: 'around', mode: 'waterfall', version: '1.0' }
  const row = { sendEvents: [item] }
  const bus = new Events({ local, peer, remote: peer.source }, new Map([['app', row]]))
  const plugin = { host: createHost() }
  try {
    const binding = bus.bind(plugin, row)
    let payload
    const done = Promise.withResolvers()
    binding.ctx.provide('aios.bridge.inbox', {
      deliver(packet) {
        payload = packet
        bus.lease(plugin, { key: 'aios.bridge.inbox', method: 'deliver', requestId: 'outer', payload })
        return done.promise
      },
    })
    binding.install()
    bus.publish(new Map([['app', plugin]]))
    bus.catalog([{ name: item.name, major: 1, minor: 0, mode: item.mode }])
    let terminals = 0
    const work = plugin.host.ctx.waterfall(item.name, 'value', () => ++terminals)
    const call = { method: 'proceed', name: peer.source, key: 'aios.bridge.inbox',
      payload: payload.requestId, parentRequestId: 'outer' }
    assert.equal(bus.resolve({ ...call, payload: 'forged' }), undefined)
    assert.equal(bus.resolve({ ...call, parentRequestId: 'other' }), undefined)
    assert.equal(bus.resolve(call), plugin)
    const handler = binding.ctx.get('aios.bridge.inbox')
    assert.equal(handler.proceed(payload.requestId), 1)
    assert.throws(() => handler.proceed(payload.requestId), /already used/)
    assert.equal(bus.resolve(call), undefined)
    done.resolve('done')
    assert.equal(await work, 'done')
    assert.equal(terminals, 1)
  } finally {
    await plugin.host.close()
  }
})

test('Cordis selects one shortest path per origin, switches on withdrawal and rejects invalid paths', async () => {
  const writes = []
  const row = { sendEvents: [emit] }
  const bus = new Events({ local, peer, remote: peer.source, write: (...args) => writes.push(args) },
    new Map([['app', row]]))
  const plugin = { host: createHost() }
  const topic = { name: 'updates', mode: 'emit', major: 1, minor: 0 }
  const marker = { ...topic, name: 'aios.bridge.paths' }
  const via = (...nodes) => ({ topic, path: [...nodes, peer.source] })
  try {
    bus.bind(plugin, row).install()
    assert.deepEqual(bus.publish(new Map([['app', plugin]])).topics, [marker])
    assert.throws(() => bus.catalog([], [via('d')]), /unnegotiated/)
    for (const bad of [via('local'), via('d', 'd'), via('remote'), via(), via('')]) {
      assert.throws(() => bus.catalog([marker], [bad]), /invalid listener path/)
    }
    bus.catalog([marker], [via('d', 'c'), via('d', 'b'), via('e')])
    plugin.host.ctx.emit('updates', 'one')
    assert.deepEqual(writes.map(r => r[3].route), [['e'], ['d', 'b']])
    bus.catalog([marker], [via('d', 'c')])
    plugin.host.ctx.emit('updates', 'two')
    assert.deepEqual(writes[2][3].route, ['d', 'c'])
    assert.deepEqual(writes.map(r => r[1]), [1, 2, 3])
    bus.catalog([])
    plugin.host.ctx.emit('updates', 'silent')
    assert.equal(writes.length, 3)
  } finally { await plugin.host.close() }
})
