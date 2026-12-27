import { AsyncLocalStorage } from 'node:async_hooks'
import assert from 'node:assert/strict'
import test from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { publishReferences, referenceOffer } from '../cordis/publisher.mjs'
import { references } from '../cordis/references.mjs'

function setup(t, options) {
  let operations
  const ctx = { provide(name, value) { assert.equal(name, referenceOffer.local); operations = value } }
  const owner = new AbortController()
  t.after(() => owner.abort())
  const publisher = publishReferences(ctx, owner.signal, options)
  return { ctx, owner, publisher, operations, remote: references(operations) }
}

test('only one approved publisher per activation, with explicit function and object grants', async t => {
  const { ctx, owner, publisher, operations, remote } = setup(t)
  assert.equal(referenceOffer.key, 'bridge.references')
  assert.equal(referenceOffer.version, '1.0')
  assert.deepEqual(Object.keys(operations), referenceOffer.methods)
  assert.throws(() => publishReferences(ctx, owner.signal), /one live reference publisher/)

  const marker = { type: 'reference', value: { id: 7 } }
  const callback = remote.callback(publisher.function(args => [marker, args]))
  const replica = structuredClone(callback.handle)
  const retained = await callback.retain()
  assert.deepEqual(callback.handle.identity, retained.handle.identity)
  assert.notDeepEqual(callback.handle.grant, retained.handle.grant)
  assert.deepEqual(await operations.invoke(replica, { Call: 'ordinary JSON' }), [marker, 'ordinary JSON'])
  assert.deepEqual(await callback(4, false), [marker, [4, false]])
  await callback.release()
  await assert.rejects(operations.invoke(replica, { Call: [] }), /unknown or revoked/)
  assert.deepEqual(await retained('still live'), [marker, ['still live']])

  let n = 0
  const object = remote.object(publisher.object(op => {
    if (op.Get === 'n') return n
    if (op.Method?.[0] === 'add') return n += op.Method[1][0]
    throw new Error('not granted')
  }))
  const sibling = await operations.retain(object.handle)
  assert.equal(await object.method('add', 4), 4)
  assert.equal(await operations.invoke(sibling, { Get: 'n' }), 4)
  await assert.rejects(object.get('constructor'), /not granted/)
  await assert.rejects(operations.invoke(sibling, { Call: [] }), /invalid reference operation/)
  await assert.rejects(operations.invoke(sibling, { Get: 'n', Call: [] }), /invalid reference operation/)
  await assert.rejects(operations.release({ identity: retained.handle.identity, grant: sibling.grant }), /unknown or revoked/)
  publisher.revoke(object.handle)
  await assert.rejects(object.get('n'), /unknown or revoked/)
  await assert.rejects(operations.invoke(sibling, { Get: 'n' }), /unknown or revoked/)

  const next = setup(t)
  const fresh = next.publisher.function(() => null)
  await assert.rejects(next.operations.invoke(retained.handle, { Call: [] }), /unknown or revoked/)
  await assert.rejects(operations.release(fresh), /unknown or revoked/)
  owner.abort()
  await assert.rejects(retained(), /publisher closed/)
  assert.throws(() => publisher.function(() => null), /publisher closed/)
})

test('reservations expire, claim once, and belong to their exact source grant', async t => {
  const { operations: ops, publisher } = setup(t, { capacity: 3, timeout: 25 })
  const parent = publisher.function(args => args)
  const pending = await ops.reserve(parent)
  const lost = await ops.reserve(parent)
  await assert.rejects(ops.invoke(pending, { Call: 1 }), /unknown or revoked/)
  await assert.rejects(ops.retain(parent), /reference capacity exhausted/)
  await assert.rejects(ops.claim({ ...pending, identity: pending.grant }), /unknown or expired/)
  assert.equal(await ops.claim(pending), null)
  assert.equal(await ops.claim(pending), null)
  await delay(35)
  const reclaimed = await ops.retain(parent)
  await assert.rejects(ops.claim(lost), /unknown or expired/)
  await ops.release(parent)
  assert.equal(await ops.invoke(pending, { Call: 'independent' }), 'independent')
  assert.equal(await ops.invoke(reclaimed, { Call: null }), null)

  const cancelled = await ops.reserve(pending)
  assert.equal(await ops.release(cancelled), null)
  await assert.rejects(ops.claim(cancelled), /unknown or expired/)
  const abandoned = await ops.reserve(pending)
  await ops.release(pending)
  await assert.rejects(ops.claim(abandoned), /unknown or expired/)
  assert.equal(await ops.invoke(reclaimed, { Call: 8 }), 8)
})

test('a relay can reclaim only a reservation that the publisher confirms is gone', async t => {
  let now = 1
  t.mock.method(performance, 'now', () => now)
  const { operations: ops, publisher } = setup(t, { capacity: 3, timeout: 25 })
  const parent = publisher.function(args => args)
  const expired = await ops.reserve(parent)
  const claimed = await ops.reserve(parent)
  assert.equal(await ops.reap_reservation(expired), false)
  await ops.claim(claimed)
  now += 25
  assert.equal(await ops.reap_reservation({ ...expired, identity: expired.grant }), false)
  assert.equal(await ops.reap_reservation(expired), true)
  assert.equal(await ops.reap_reservation(expired), true)
  assert.equal(await ops.reap_reservation(claimed), false)
  assert.equal(await ops.invoke(claimed, { Call: 7 }), 7)
  const replacement = await ops.reserve(parent)
  await ops.claim(replacement)
  assert.equal(await ops.invoke(replacement, { Call: 8 }), 8)
})

test('deferred work settles once and cancelling one waiter does not cancel the others', async t => {
  const calls = new AsyncLocalStorage()
  const { remote, publisher } = setup(t, { capacity: 2, currentCall: () => calls.getStore() })
  const result = Promise.withResolvers()
  let starts = 0
  let signal
  const producer = publisher.future(1000, s => {
    starts++
    signal = s
    return result.promise
  })
  const one = remote.future(producer)
  const two = await one.retain()
  const caller = new AbortController()
  const firstWait = calls.run({ signal: caller.signal }, () => one.wait())
  const otherWait = two.wait()
  await assert.rejects(two.wait(), /deferred wait capacity exhausted/)
  caller.abort()
  await assert.rejects(firstWait, /cancelled reference operation/)
  const subsequentWait = two.wait()
  assert.equal(signal.aborted, false)
  await one.release()
  const json = { text: '你好', results: [false, 0, null] }
  result.resolve(json)
  const received = await otherWait
  assert.deepEqual(received, json)
  assert.deepEqual(await subsequentWait, json)
  received.results.push('changed')
  assert.deepEqual(await two.wait(), json)
  assert.equal(starts, 1)
  await two.release()
  assert.equal(signal.aborted, true)
})

test('future results and outstanding producers stay bounded after expiry or revocation', async t => {
  const { owner, publisher, remote } = setup(t, { capacity: 2, timeout: 1000, bufferedBytes: 8 })
  const first = remote.future(publisher.future(500, () => '123456'))
  assert.equal(await first.wait(), '123456')
  const tooLarge = remote.future(publisher.future(500, () => 'x'))
  await assert.rejects(tooLarge.wait(), /result capacity exhausted/)
  await tooLarge.release()
  await first.release()

  const refused = remote.future(publisher.future(500, () => ({ f: () => true })))
  await assert.rejects(refused.wait(), /invalid deferred JSON/)
  await refused.release()
  const reject = remote.future(publisher.future(500, () => Promise.reject('private reason')))
  await assert.rejects(reject.wait(), /deferred reference failed/)
  await reject.release()

  const work = Promise.withResolvers()
  let clock
  const expired = remote.future(publisher.future(20, signal => { clock = signal; return work.promise }))
  await assert.rejects(expired.wait(), /timed out/)
  assert.equal(clock.aborted, true)
  await expired.release()

  let active
  const live = remote.future(publisher.future(1000, signal => { active = signal; return work.promise }))
  const awaiting = live.wait()
  await Promise.resolve()
  owner.abort()
  await assert.rejects(awaiting, /deferred reference revoked/)
  assert.equal(active.aborted, true)
  work.reject(new Error('late producer response'))
  await delay(0)
  await assert.rejects(live.wait(), /publisher closed/)
})

test('ignoring cancellation cannot repeatedly free still-running producer slots', async t => {
  const { publisher, operations } = setup(t, { capacity: 1 })
  const work = Promise.withResolvers()
  const pending = publisher.future(500, () => work.promise)
  await Promise.resolve()
  await operations.release(pending)
  assert.throws(() => publisher.future(500, () => null), /deferred work capacity exhausted/)
  work.resolve(5)
  await delay(0)
  const next = publisher.future(500, () => 7)
  assert.equal(await operations.invoke(next, 'Await'), 7)
  await operations.release(next)
})
