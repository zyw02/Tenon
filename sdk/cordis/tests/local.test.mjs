import assert from 'node:assert/strict'
import test from 'node:test'
import { createHost, routeLocalServices, currentCall, Service, ChannelError, symbols } from '../index.mjs'

const local = { source: 'js', scopeId: 'app', revision: 1 }
const peer = { source: 'kernel', scopeId: 'app', revision: 1 }
const inject = [{ key: 'reader', version: '1.0', methods: ['read'] }]
const reply = (frame, payload = null) => ({
  ...peer,
  kind: 'response',
  requestId: frame.requestId,
  protocolVersion: '0.1',
  version: '1.0',
  status: 'ok',
  payload,
})
function callback(frame) {
  return { ...frame, ...peer, parentRequestId: frame.requestId, requestId: 'return-' + frame.requestId }
}

test('nested calls keep the declaring fiber and per-call intercepts across admission', async (t) => {
  class Reader extends Service {
    constructor(c) {
      super(c, 'reader')
    }
    [Service.mergeIntercept](...values) {
      return values
    }
    async read() {
      await Promise.resolve()
      return this[Service.resolveIntercept]()
    }
  }
  class Facade extends Service {
    static inject = { reader: 'facade' }
    constructor(c) {
      super(c, 'facade')
    }
    read() {
      return this.ctx.intercept('reader', 'method').reader.read()
    }
  }
  const other = createHost()
  t.after(() => other.close())
  async function trace(mode) {
    const h = createHost()
    t.after(() => h.close())
    await h.activate(Reader)
    let route
    if (mode === 'ticket') {
      route = await routeLocalServices(h.ctx, {
        local,
        peer,
        inject,
        async send(frame) {
          assert.equal((await route.receive(callback(frame))).status, 'ok')
          return reply(frame)
        },
      })
    } else if (mode === 'delegated') {
      route = await routeLocalServices(h.ctx, {
        local,
        peer,
        signal: new AbortController().signal,
        release() {},
        grant: {
          kind: 'local-grant',
          leaseId: '77-1',
          issuer: peer,
          holder: local,
          component: 'reader',
          scopeId: 'app',
          revision: 1,
          service: inject[0],
          maxInFlight: 1,
          queueCapacity: 2,
          queueBytes: 200,
          entryBytes: 100,
          timeoutMs: null,
        },
      })
    }
    await (route?.ctx ?? h.ctx).plugin(Facade)
    const result = []
    await h.activate({
      inject: { reader: 'unrelated', facade: null },
      async apply(c) {
        const calls = ['a', 'b'].map((id) => c.intercept('reader', id).facade.read())
        result.push(...(await Promise.all(calls)))
      },
    })
    result.push(await h.ctx.get('facade').read())
    if (route) {
      const foreign = { ctx: route.ctx, [symbols.caller]: other.ctx }
      await assert.rejects(route.ctx.get('reader').read.call(foreign), /receiver/)
      if (mode === 'delegated') {
        assert.equal(route.load().peakQueued, 1)
        assert.equal(route.load().admitted, 3)
      }
      await route.close()
    }
    return result
  }
  const reference = await trace('native')
  assert.deepEqual(reference, [
    ['facade', 'a', 'method'],
    ['facade', 'b', 'method'],
    ['facade', 'method'],
  ])
  for (const mode of ['ticket', 'delegated']) assert.deepEqual(await trace(mode), reference, mode)
})

test('native admission retains references, optional arguments, exceptions, missing values and Cordis caller metadata', async (t) => {
  const host = createHost()
  let times = 0
  const failure = new TypeError('original')
  const secret = Symbol('none')
  const holder = { secret }
  holder.self = holder
  class Reader extends Service {
    constructor(ctx) {
      super(ctx, 'reader')
    }
    async read(name, options) {
      ++times
      if (name === 'error') throw failure
      if (name === 'miss') return
      assert.equal(name, 'book')
      assert.equal(options.scope, holder)
      assert.equal(options.callback(), secret)
      return { identity: options.scope, meta: this[Service.resolveIntercept]() }
    }
  }
  await host.activate(Reader)
  const route = await routeLocalServices(host.ctx, {
    local,
    peer,
    inject,
    async send(frame) {
      assert.equal(frame.key, 'aios.admission')
      assert.equal(frame.method, 'run')
      assert.equal(typeof frame.payload, 'string')
      assert(!JSON.stringify(frame).includes('book'))
      const req = callback(frame)
      assert.equal((await route.receive({ ...req, payload: 'forged' })).error.code, 'invalid_ticket')
      const answer = await route.receive(req)
      assert.equal(answer.payload, null)
      assert.equal((await route.receive(req)).error.code, 'invalid_ticket')
      return reply(frame)
    },
  })
  t.after(async () => {
    await route.close()
    await host.close()
  })
  await route.ctx.plugin({
    inject: { reader: { key: 9 } },
    apply(c) {
      const q = c.intercept('reader', { value: 7 })
      c.provide('readerApp', { run: (k, options) => q.reader.read(k, options) })
    },
  })
  const result = await host.ctx.readerApp.run('book', { scope: holder, callback: () => secret })
  assert.equal(result.identity, holder)
  assert.deepEqual(result.meta, { key: 9, value: 7 })
  assert.equal(await route.ctx.get('reader').read('miss'), undefined)
  await assert.rejects(host.ctx.readerApp.run('error'), (e) => e === failure)
  assert.equal(times, 3)
  const stale = route.ctx.get('reader')
  await route.close()
  await assert.rejects(stale.read('miss'), /closed/)
  assert.equal(times, 3)
})
test('a callback needs an active grant and each admission executes exactly once', async (t) => {
  const host = createHost()
  let count = 0
  host.ctx.provide('reader', {
    async read() {
      ++count
    },
  })
  const queue = []
  const route = await routeLocalServices(host.ctx, {
    local,
    peer,
    inject,
    send(req) {
      const p = Promise.withResolvers()
      queue.push({ req, ...p })
      return p.promise
    },
  })
  t.after(async () => {
    await route.close()
    await host.close()
  })
  const a = route.ctx.reader.read(1)
  const b = route.ctx.reader.read(2)
  const [first, second] = queue
  const wrong = await route.receive({ ...callback(first.req), payload: second.req.payload })
  assert.equal(wrong.error.code, 'invalid_ticket')
  assert.equal(count, 0)
  second.resolve(reply(second.req))
  await assert.rejects(b, /missing local completion/)
  const cb = callback(first.req)
  assert.equal((await route.receive(cb)).status, 'ok')
  first.resolve(reply(first.req))
  await a
  assert.equal((await route.receive(cb)).error.code, 'unknown_parent')
  assert.equal(count, 1)
})
test('local overload, cancellation and draining do not let rejected work reach the provider', async (t) => {
  const host = createHost()
  const gate = Promise.withResolvers(),
    entered = Promise.withResolvers()
  let providerRuns = 0
  let cancelled = 0
  host.ctx.provide('reader', {
    async read(q, opts) {
      providerRuns++
      assert.equal(q, 'active')
      const call = currentCall()
      entered.resolve({ call, opts })
      await gate.promise
    },
  })
  const route = await routeLocalServices(host.ctx, {
    local,
    peer,
    inject,
    async send(frame) {
      if (frame.kind === 'cancel') {
        ++cancelled
        return true
      }
      if (providerRuns) {
        const r = reply(frame)
        delete r.payload
        return {
          ...r,
          status: 'error',
          error: { code: 'queue_full', message: 'full', stage: 'queue', started: false },
        }
      }
      const ack = await route.receive(callback(frame))
      assert.equal(ack.status, 'error')
      return reply(frame)
    },
  })
  t.after(async () => {
    gate.resolve()
    await route.close()
    await host.close()
  })
  const token = new AbortController()
  const pending = route.ctx.reader.read('active', { signal: token.signal })
  const { call, opts } = await entered.promise
  assert.equal(opts.signal, token.signal)
  await assert.rejects(
    route.ctx.reader.read('overload'),
    (e) => e instanceof ChannelError && !e.failure.started
  )
  token.abort()
  assert(call.signal.aborted)
  let closed = false
  const closing = route.close().then(() => (closed = true))
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(closed, false)
  gate.resolve()
  await assert.rejects(pending, /abort/i)
  await closing
  assert.equal(cancelled, 1)
  assert.equal(providerRuns, 1)
})

test('a managed path follows the original provider lifetime and does not revive a cached proxy', async (t) => {
  const host = createHost()
  const install = (v) =>
    host.activate((c) => {
      c.provide('reader', {
        async read() {
          return v
        },
      })
    })
  const original = await install('v1')
  let calls = 0
  const route = await routeLocalServices(host.ctx, {
    local,
    peer,
    inject,
    async send(frame) {
      if (frame.kind === 'cancel') return true
      calls++
      const ok = await route.receive(callback(frame))
      assert.equal(ok.status, 'ok')
      return reply(frame)
    },
  })
  t.after(async () => {
    await route.close()
    await host.close()
  })
  const stale = route.ctx.get('reader')
  assert.equal(await stale.read(), 'v1')
  await original.dispose()
  await assert.rejects(stale.read(), /closed/)
  assert.equal(route.ctx.get('reader'), undefined)
  await install('v2')
  assert.equal(await route.ctx.get('reader').read(), 'v2')
  await assert.rejects(stale.read(), /closed/)
  await assert.rejects(route.ctx.get('reader').read.call({ ctx: {} }), /receiver/)
  assert.equal(calls, 2)
})

test('transport failure cannot release an active provider and its late signal sees cancellation', async (t) => {
  const host = createHost()
  const entered = Promise.withResolvers(),
    release = Promise.withResolvers()
  const broken = new Error('connection lost')
  const token = new AbortController()
  let outcome,
    finished = false,
    callbacks = 0
  host.ctx.provide('reader', {
    async read() {
      callbacks++
      entered.resolve()
      await release.promise
      assert.equal(currentCall().signal.aborted, true)
      assert.equal(currentCall().signal, currentCall().signal)
    },
  })
  const route = await routeLocalServices(host.ctx, {
    local,
    peer,
    inject,
    send(req) {
      assert.equal(req.kind, 'request')
      outcome = route.receive(callback(req))
      throw broken
    },
  })
  t.after(async () => {
    release.resolve()
    await route.close()
    await host.close()
  })
  const call = route.ctx.reader.read('one', { signal: token.signal }).finally(() => {
    finished = true
  })
  const rejected = assert.rejects(call, (e) => e === broken)
  await entered.promise
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(finished, false)
  token.abort()
  let closed = false
  const drain = route.close().then(() => {
    closed = true
  })
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(closed, false)
  release.resolve()
  assert.equal((await outcome).error.code, 'cancelled')
  await Promise.all([rejected, drain])
  assert.equal(callbacks, 1)
})

test('late access inherits an abort even when a plugin stops normal abort propagation', async (t) => {
  const host = createHost()
  const token = new AbortController()
  const cancelled = new Error('parent cancelled')
  token.signal.addEventListener('abort', (e) => e.stopImmediatePropagation())
  const entered = Promise.withResolvers(),
    next = Promise.withResolvers()
  let cancels = 0,
    reason
  host.ctx.provide('reader', {
    async read() {
      entered.resolve()
      await next.promise
      reason = currentCall().signal.reason
    },
  })
  const route = await routeLocalServices(host.ctx, {
    local,
    peer,
    inject,
    async send(frame) {
      if (frame.kind === 'cancel') {
        cancels++
        return
      }
      const outcome = await route.receive(callback(frame))
      assert.equal(outcome.error.code, 'cancelled')
      return reply(frame)
    },
  })
  t.after(async () => {
    next.resolve()
    await route.close()
    await host.close()
  })
  const call = route.ctx.reader.read('two', { signal: token.signal })
  await entered.promise
  token.abort(cancelled)
  next.resolve()
  await assert.rejects(call, (e) => e === cancelled)
  assert.equal(reason, cancelled)
  assert.equal(cancels, 1)
  await assert.rejects(route.ctx.reader.read('three', { signal: token.signal }), (e) => e === cancelled)
  assert.equal(cancels, 1)
})
