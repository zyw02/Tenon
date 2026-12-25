import assert from 'node:assert/strict'
import { setTimeout as delay } from 'node:timers/promises'
import test from 'node:test'
import { createHost, routeLocalServices, ChannelError, currentCall, Service } from '../index.mjs'

const local = { source: 'host', scopeId: 'app', revision: 30 }
const peer = { source: 'kernel', scopeId: 'app', revision: 4 }
let seq = 0
function grant(overrides = {}) {
  return {
    kind: 'local-grant',
    leaseId: '45-' + ++seq,
    issuer: peer,
    holder: local,
    component: 'store',
    scopeId: 'app',
    revision: 8,
    service: { key: 'reader', version: '1.0', methods: ['get', 'list'] },
    maxInFlight: 2,
    queueCapacity: 3,
    queueBytes: 300,
    entryBytes: 100,
    timeoutMs: null,
    ...overrides,
  }
}
function challenge(code, started = false) {
  return (e) => e instanceof ChannelError && e.failure.code === code && e.failure.started === started
}
async function setup(t, store, overrides = {}) {
  const h = createHost()
  h.ctx.provide('reader', store)
  const log = [],
    stop = new AbortController()
  const spec = { local, peer, signal: stop.signal, grant: grant(overrides), release: (r) => log.push(r) }
  const r = await routeLocalServices(h.ctx, spec)
  t.after(async () => {
    await r.close()
    await h.close()
  })
  return { h, r, spec, stop, log, api: r.ctx.get('reader') }
}
test('one shared budget for all methods, constant-time cancellation, no lost slots or FIFO overtaking', async (t) => {
  const started = []
  const waits = Array.from({ length: 7 }, () => Promise.withResolvers())
  async function run(i) {
    started.push(i)
    await waits[i].promise
    return i
  }
  const { api, r, log } = await setup(t, { get: run, list: run })
  const signal = new AbortController()
  const a = api.get(0),
    b = api.list(1),
    c = api.get(2),
    d = api.get(3, { signal: signal.signal }),
    e = api.list(4)
  assert.deepEqual(started, [0, 1])
  assert.deepEqual([r.load().running, r.load().queued, r.load().queuedBytes], [2, 3, 300])
  await assert.rejects(api.list(5), challenge('queue_full'))
  signal.abort()
  await assert.rejects(d, challenge('cancelled'))
  assert.equal(r.load().queuedBytes, 200)
  const f = api.get(5)
  waits[1].resolve()
  await b
  assert.deepEqual(started, [0, 1, 2])
  const g = api.get(6)
  waits.forEach((w) => w.resolve())
  assert.deepEqual(await Promise.all([a, b, c, e, f, g]), [0, 1, 2, 4, 5, 6])
  assert.deepEqual(started, [0, 1, 2, 4, 5, 6])
  await Promise.all([r.close(), r.close()])
  assert.equal(log.length, 1)
  assert.deepEqual(log[0].load, {
    running: 0,
    queued: 0,
    queuedBytes: 0,
    peakRunning: 2,
    peakQueued: 3,
    peakQueuedBytes: 300,
    admitted: 6,
    settled: 6,
    rejected: 1,
    cancelled: 1,
    expired: 0,
  })
  assert(Object.isFrozen(r.load()))
  await assert.rejects(api.get(0), challenge('closed'))
})
test('bytes and zero queue enforce distinct admission errors and allow recovery', async (t) => {
  for (const [capacity, bytes, code] of [
    [0, 0, 'busy'],
    [10, 99, 'queue_full'],
  ]) {
    const hold = Promise.withResolvers()
    const { api } = await setup(
      t,
      { get: async () => hold.promise },
      { maxInFlight: 1, queueBytes: bytes, queueCapacity: capacity }
    )
    const active = api.get()
    await assert.rejects(api.get(), challenge(code))
    hold.resolve('ok')
    assert.equal(await active, 'ok')
    assert.equal(await api.get(), 'ok')
  }
})
test('abort while running never hands a slot to a second invocation prematurely', async (t) => {
  const hold = Promise.withResolvers(),
    stop = new AbortController()
  const seen = []
  const { api, r } = await setup(
    t,
    {
      async get(n) {
        seen.push([n, currentCall()])
        if (!n) await hold.promise
        return n
      },
    },
    { maxInFlight: 1 }
  )
  const first = api.get(0, stop.signal)
  const next = api.get(1)
  stop.abort()
  await Promise.resolve()
  assert.equal(seen.length, 1)
  assert(seen[0][1].signal.aborted)
  assert.equal(r.load().running, 1)
  hold.resolve()
  await assert.rejects(first, challenge('cancelled', true))
  assert.equal(await next, 1)
  assert.notEqual(seen[0][1].requestId, seen[1][1].requestId)
})
test('shutdown stops waiters and only sends the receipt once the running provider settles', async (t) => {
  let signal
  const hold = Promise.withResolvers()
  const { r, api, stop, log } = await setup(
    t,
    {
      async get() {
        signal = currentCall().signal
        await hold.promise
      },
    },
    { maxInFlight: 1 }
  )
  const running = api.get(),
    waiting = api.get()
  stop.abort()
  assert(signal.aborted)
  const done = r.close()
  assert.equal(done, r.close())
  await assert.rejects(waiting, challenge('cancelled'))
  assert.equal(log.length, 0)
  assert.equal(r.load().running, 1)
  assert.equal(r.load().queued, 0)
  hold.resolve()
  await assert.rejects(running, challenge('cancelled', true))
  await done
  assert.equal(log.length, 1)
  assert.equal(log[0].load.cancelled, 2)
  assert.equal(log[0].load.running, 0)
  assert.equal(log[0].load.settled, 1)
})
test('deadline covers queue time, expires work and charges ignored cancellation until return', async (t) => {
  const hold = Promise.withResolvers()
  let signal
  const { api, r } = await setup(
    t,
    {
      async get() {
        signal = currentCall().signal
        await hold.promise
      },
    },
    { maxInFlight: 1, timeoutMs: 15 }
  )
  const first = api.get(),
    second = assert.rejects(api.get(), challenge('deadline_exceeded'))
  await delay(45)
  await second
  assert(signal.aborted)
  assert.equal(r.load().running, 1)
  assert.equal(r.load().queuedBytes, 0)
  hold.resolve()
  await assert.rejects(first, challenge('deadline_exceeded', true))
  assert.equal(r.load().expired, 2)
  await api.get()
})
test('scoped metadata, opaque values, exceptions and caller identity stay local', async (t) => {
  const h = createHost(),
    stop = new AbortController(),
    receipts = []
  const opaque = { secret: Symbol('opaque') }
  opaque.self = opaque
  const failure = new TypeError('native')
  class Reader extends Service {
    constructor(c) {
      super(c, 'reader')
    }
    async get(name, ...args) {
      if (name === 'fail') throw failure
      if (name === 'missing') return
      return { caller: this[Service.resolveIntercept](), args }
    }
  }
  await h.activate(Reader)
  const r = await routeLocalServices(h.ctx, {
    local,
    peer,
    signal: stop.signal,
    grant: grant(),
    release: (v) => receipts.push(v),
  })
  t.after(async () => {
    await r.close()
    await h.close()
  })
  const consumer = r.ctx.intercept('reader', { tag: 'v' })
  const api = consumer.get('reader')
  const v = await api.get('a', undefined, opaque)
  assert.equal(v.args[1], opaque)
  assert.deepEqual(v.caller, { tag: 'v' })
  await assert.rejects(api.get('fail'), (e) => e === failure)
  assert.equal(await api.get('missing'), undefined)
  await assert.rejects(api.get.call({ ctx: {} }, 'a'), /receiver/)
  assert.equal(currentCall(), undefined)
  assert.equal(r.load().settled, 3)
})
test('duplicate authority, wrong scope, stale revision and mixed remote options never mount', async (t) => {
  const { h, r, spec } = await setup(t, {
    async get() {
      return 3
    },
  })
  const other = createHost()
  other.ctx.provide('reader', {
    async get() {
      return 4
    },
  })
  t.after(() => other.close())
  const mount = (g, opts = {}) => routeLocalServices(h.ctx, { ...spec, grant: g, ...opts })
  await assert.rejects(mount(spec.grant), /duplicate/)
  await assert.rejects(
    routeLocalServices(other.ctx, { ...spec, grant: structuredClone(spec.grant) }),
    /duplicate/
  )
  await assert.rejects(mount(grant(), { send() {} }), /unexpected/)
  await assert.rejects(mount(grant({ maxInFlight: 0 })), /limits/)
  await assert.rejects(mount(grant({ scopeId: 'other' })), /authority/)
  await assert.rejects(mount(grant({ holder: peer })), /authority/)
  await assert.rejects(mount(grant({ entryBytes: -1 })), /limits/)
  await assert.rejects(mount(grant({ timeoutMs: 0 })), /limits/)
  await assert.rejects(mount(grant(), { signal: AbortSignal.abort() }))
  await r.close()
  await assert.rejects(mount(structuredClone(spec.grant)), /stale/)
  await assert.rejects(mount(grant({ revision: 7 })), /stale/)
  const fresh = await mount(grant({ revision: 9 }))
  assert.equal(await fresh.ctx.get('reader').get(), 3)
  await fresh.close()
})
test('recursive entry with one permit returns promptly and leaves the queue untouched', async (t) => {
  const { api, r } = await setup(
    t,
    {
      async get() {
        return api.list()
      },
      async list() {
        return 42
      },
    },
    { maxInFlight: 1 }
  )
  await assert.rejects(api.get(), challenge('would_deadlock'))
  assert.equal(r.load().peakQueued, 0)
  assert.equal(await api.list(), 42)
})
test('a queued call resolves the current service when it gets a slot', async (t) => {
  const hold = Promise.withResolvers()
  const { h, r, api } = await setup(t, { get: () => hold.promise }, { maxInFlight: 1 })
  const first = api.get()
  const second = api.get()
  try {
    assert.equal(r.load().queued, 1)
    h.ctx.set('reader', { get: () => 'new' })
  } finally {
    hold.resolve('old')
  }
  assert.deepEqual(await Promise.all([first, second]), ['old', 'new'])
  assert.equal(r.load().settled, 2)
})
test('provider removal stops this grant and a replacement needs fresh authority', async (t) => {
  const h = createHost(),
    stop = new AbortController(),
    receipts = []
  const provide = async (n) =>
    h.activate((c) => {
      c.provide('reader', {
        async get() {
          return n
        },
      })
    })
  const owner = await provide(1)
  const opts = { local, peer, signal: stop.signal, grant: grant(), release: (v) => receipts.push(v) }
  const old = await routeLocalServices(h.ctx, opts)
  const stale = old.ctx.get('reader')
  assert.equal(await stale.get(), 1)
  await owner.dispose()
  await assert.rejects(stale.get(), challenge('closed'))
  assert.equal(receipts.length, 1)
  await provide(2)
  await assert.rejects(stale.get(), challenge('closed'))
  await old.close()
  const fresh = await routeLocalServices(h.ctx, { ...opts, grant: grant() })
  assert.equal(await fresh.ctx.get('reader').get(), 2)
  await h.close()
  assert.equal(receipts.length, 2)
  await fresh.close()
  assert.equal(receipts.length, 2)
})

test('managed delegation suspends senders without using a second queue budget', async (t) => {
  for (const budget of [0, 1]) {
    const release = Promise.withResolvers()
    const order = []
    const { api, r, log } = await setup(
      t,
      {
        async get(index) {
          order.push(index)
          if (index === 0) await release.promise
          return index
        },
      },
      { backpressure: true, maxInFlight: 1, queueCapacity: budget, queueBytes: budget * 100 }
    )
    const stop = new AbortController()
    const a = api.get(0)
    const b = api.get(1)
    const c = api.get(2, stop.signal)
    const d = api.get(3)
    const full = r.load()
    assert.deepEqual([full.running, full.queued, full.queuedBytes, full.backpressured], [
      1, budget, budget * 100, 3 - budget,
    ])
    stop.abort()
    await assert.rejects(c, challenge('cancelled'))
    assert.equal(r.load().backpressured, 2 - budget)
    release.resolve()
    assert.deepEqual(await Promise.all([a, b, d]), [0, 1, 3])
    assert.deepEqual(order, [0, 1, 3])
    await r.close()
    const { load } = log[0]
    assert.equal(load.running + load.queued + load.backpressured + load.rejected, 0)
    assert.deepEqual([load.admitted, load.settled, load.cancelled], [3, 3, 1])
    assert.equal(load.peakBackpressured, 3 - budget)
  }
})

test('closing a delegated service cancels an unbuffered sender without running it', async (t) => {
  const release = Promise.withResolvers()
  const { api, r, log } = await setup(t, {
    async get(n) {
      assert.equal(n, 0)
      await release.promise
    },
  }, { backpressure: true, maxInFlight: 1, queueCapacity: 0, queueBytes: 0 })
  const running = api.get(0)
  const sender = api.get(1)
  assert.equal(r.load().backpressured, 1)
  const closed = r.close()
  await assert.rejects(sender, challenge('cancelled'))
  assert.equal(log.length, 0)
  release.resolve()
  await assert.rejects(running, challenge('cancelled', true))
  await closed
  assert.equal(log[0].load.backpressured, 0)
})
