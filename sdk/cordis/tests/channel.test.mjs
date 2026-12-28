import assert from 'node:assert/strict'
import test from 'node:test'
import { readFile } from 'node:fs/promises'
import {
  bindChannel,
  ApplicationError,
  routeServices,
  createHost,
  currentCall,
  ChannelError,
  decodeEnvelope,
  encodeEnvelope,
  validateEnvelope,
} from '../index.mjs'

const a = { source: 'plugin.a', scopeId: 'demo', revision: 1 }
const b = { source: 'plugin.b', scopeId: 'demo', revision: 8 }
const memory = { key: 'memory', version: '1.1', methods: ['search'] }
const path = { key: 'path', version: '1.0', methods: ['resolve'] }
const base = {
  protocolVersion: '0.1',
  ...a,
  version: '1.0',
  kind: 'request',
  key: 'memory',
  method: 'search',
  requestId: 'request',
  payload: 'one',
}
const copy = (value) => decodeEnvelope(encodeEnvelope(value))

test('all SDK vectors roundtrip and malformed envelopes never enter services', async () => {
  const vectors = JSON.parse(
    await readFile(new URL('../../../docs/ctx-sdk/examples/envelopes.json', import.meta.url))
  )
  assert.equal(new Set(vectors.map((frame) => frame.kind)).size, 6)
  for (const frame of vectors) assert.deepEqual(copy(frame), frame)
  for (const patch of [
    { revision: 2 ** 53 },
    { version: '1.000' },
    { version: '65536.0' },
    { name: null },
    { deadline: -1 },
    { protocolVersion: '0.2' },
    { unexpected: true },
    { parentRequestId: 'request' },
    { payload: NaN },
    { scopeId: '  ' },
    { method: ' ' },
    { payload: undefined },
  ])
    assert.throws(() => validateEnvelope({ ...base, ...patch }))
  assert.throws(() => decodeEnvelope(new Uint8Array([255])))
  const failed = vectors.find((f) => f.status === 'error')
  const { started, ...error } = failed.error
  assert.throws(() => validateEnvelope({ ...failed, error }))
})
test('native plugin uses a scoped imported service, reverse calls preserve the parent', async (t) => {
  const left = createHost(),
    right = createHost()
  const frames = []
  const remote = bindChannel(right.ctx, {
    local: b,
    peer: a,
    provide: [memory],
    inject: [path],
    send: async (message) => {
      frames.push(message)
      return local.receive(copy(message))
    },
  })
  const local = bindChannel(left.ctx, {
    local: a,
    peer: b,
    provide: [path],
    inject: [memory],
    send: async (message) => {
      frames.push(message)
      return remote.receive(copy(message))
    },
  })
  t.after(async () => {
    await Promise.all([local.close(), remote.close()])
    await Promise.all([left.close(), right.close()])
  })
  await right.activate({
    inject: ['path'],
    apply(c) {
      c.provide('memory', {
        async search(q) {
          const parent = currentCall()
          assert.equal(parent.channel, undefined)
          const result = await c.path.resolve(q)
          assert.equal(currentCall().requestId, parent.requestId)
          return { result }
        },
      })
    },
  })
  await left.activate((c) => {
    c.provide('path', {
      resolve(q) {
        return '/' + q
      },
    })
  })
  await left.activate({
    inject: ['memory'],
    apply(c) {
      c.provide('lookup', { run: (q) => c.memory.search(q) })
    },
  })
  const deadline = Date.now() + 15000
  assert.deepEqual(await left.ctx.memory.search('sample', { deadline }), { result: '/sample' })
  assert.deepEqual(await left.ctx.lookup.run('query'), { result: '/query' })
  assert.equal(frames[1].parentRequestId, frames[0].requestId)
  assert.equal(frames[1].deadline, deadline)
  assert.equal(currentCall(), undefined)
  assert.equal(left.ctx.memory.reset, undefined)
  await local.close()
  assert.equal(left.ctx.get('memory'), undefined)
})
test('only negotiated service, method, name, version, peer and revision are accepted', async (t) => {
  const server = createHost()
  let calls = 0
  server.ctx.provide('memory', {
    search(q) {
      calls++
      return q
    },
  })
  const remote = bindChannel(server.ctx, { local: b, peer: a, provide: [memory] })
  t.after(async () => {
    await remote.close()
    await server.close()
  })
  for (const patch of [{ source: 'a' }, { revision: 2 }, { scopeId: 'other' }])
    await assert.rejects(remote.receive({ ...base, ...patch }), /peer/)
  for (const patch of [
    { name: 'other' },
    { method: 'constructor' },
    { method: 'reset' },
    { key: 'admin' },
    { version: '1.2' },
    { version: '2.0' },
    { parentRequestId: 'missing' },
    { deadline: 0 },
  ]) {
    const r = await remote.receive({ ...base, ...patch })
    assert.equal(r.status, 'error')
    assert.equal(r.error.started, false)
  }
  assert.equal(calls, 0)
  assert.equal((await remote.receive(base)).payload, 'one')
  assert.equal(calls, 1)
  assert.throws(() =>
    bindChannel(server.ctx, { local: b, peer: a, provide: [{ ...memory, methods: ['__proto__'] }] })
  )
})
test('cancellation does not complete a running call prematurely, close drains both ends', async () => {
  const left = createHost(),
    right = createHost()
  const entered = Promise.withResolvers(),
    abort = Promise.withResolvers(),
    gate = Promise.withResolvers()
  right.ctx.provide('memory', {
    async search() {
      const { signal, requestId } = currentCall()
      signal.addEventListener('abort', () => abort.resolve(), { once: true })
      entered.resolve(requestId)
      await gate.promise
      return 1
    },
  })
  const remote = bindChannel(right.ctx, { local: b, peer: a, provide: [memory] })
  const local = bindChannel(left.ctx, {
    local: a,
    peer: b,
    inject: [memory],
    send: (frame) => remote.receive(copy(frame)),
  })
  const controller = new AbortController()
  let finished = false
  const task = left.ctx.memory.search('one', { signal: controller.signal }).finally(() => {
    finished = true
  })
  const requestId = await entered.promise
  assert.equal((await remote.receive({ ...base, requestId })).error.code, 'duplicate')
  const cancel = { protocolVersion: '0.1', ...a, kind: 'cancel', version: '1.0', requestId }
  assert.equal(await remote.receive(cancel), false)
  controller.abort()
  await abort.promise
  const closed = Promise.all([local.close(), remote.close()])
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(finished, false)
  gate.resolve()
  await assert.rejects(
    task,
    (e) => e instanceof ChannelError && e.failure.code === 'cancelled' && e.failure.started
  )
  await closed
  await Promise.all([left.close(), right.close()])
})

test('zero, one array, multiple arguments and void map to the SDK wire contract', async (t) => {
  const left = createHost(),
    right = createHost()
  const binding = {
    key: 'formatter',
    version: '1.0',
    methods: ['ready', 'echo', 'join', 'clear'],
    arity: { ready: 0, join: 2, clear: 0 },
  }
  const seen = []
  right.ctx.provide('formatter', {
    ready(...args) {
      return args.length === 0
    },
    echo(value) {
      return value
    },
    join(x, y) {
      return x + y
    },
    clear() {
      seen.push('cleared')
    },
  })
  const server = bindChannel(right.ctx, { local: b, peer: a, provide: [binding] })
  const client = bindChannel(left.ctx, {
    local: a,
    peer: b,
    inject: [binding],
    send: (message) => {
      seen.push(message.payload)
      return server.receive(copy(message))
    },
  })
  t.after(async () => {
    await Promise.all([server.close(), client.close()])
    await Promise.all([left.close(), right.close()])
  })
  assert.equal(await left.ctx.formatter.ready(), true)
  assert.deepEqual(await left.ctx.formatter.echo(['q', 2]), ['q', 2])
  assert.equal(await left.ctx.formatter.join('test', 4, { deadline: Date.now() + 10000 }), 'test4')
  assert.equal(await left.ctx.formatter.clear(), null)
  await assert.rejects(left.ctx.formatter.join([1, 2]), /argument count/)
  await assert.rejects(left.ctx.formatter.ready(1), /expected object/)
  assert.deepEqual(seen, [null, ['q', 2], ['test', 4], null, 'cleared'])
  for (const [method, payload] of [
    ['join', 'x'],
    ['ready', {}],
    ['join', [1]],
  ]) {
    const response = await server.receive({ ...base, key: 'formatter', method, payload })
    assert.equal(response.error.code, 'invalid_payload')
    assert.equal(response.error.started, false)
  }
  assert.throws(
    () => bindChannel(left.ctx, { local: a, peer: b, provide: [{ ...binding, arity: { missing: 2 } }] }),
    /arity/
  )
})

test('host routes the original inject, property and get inside one Cordis root without shadowing siblings', async () => {
  const host = createHost()
  const { ctx } = host
  let forwarded = 0
  let cleaned = 0
  await host.activate((c) => {
    c.provide('memory', {
      search(q) {
        return 'native:' + q
      },
    })
    c.provide('untouched', { answer: 42 })
  })
  const route = await routeServices(ctx, {
    local: a,
    peer: b,
    provide: [memory],
    inject: [memory],
    async send(request) {
      ++forwarded
      return {
        ...b,
        kind: 'response',
        requestId: request.requestId,
        version: request.version,
        protocolVersion: '0.1',
        status: 'ok',
        payload: 'managed:' + request.payload,
      }
    },
  })
  const mounted = route.ctx.plugin({
    inject: ['memory', 'untouched'],
    apply(c) {
      c.provide('consumer', {
        run(q) {
          return c.memory.search(q)
        },
        read(q) {
          return c.get('memory').search(q)
        },
        value: c.untouched.answer,
      })
      c.effect(() => () => {
        cleaned++
      })
    },
  })
  await mounted
  assert.equal(mounted.state, 2)
  assert.equal(await route.ctx.get('consumer').run('a'), 'managed:a')
  assert.equal(await route.ctx.get('consumer').read('b'), 'managed:b')
  assert.equal(route.ctx.get('consumer').value, 42)
  assert.equal(await ctx.memory.search('c'), 'native:c')
  const reverse = await route.receive({ ...base, ...b })
  assert.equal(reverse.payload, 'native:one')
  const cached = route.ctx.get('memory')
  assert.equal(forwarded, 2)
  await Promise.all([route.close(), route.close()])
  assert.equal(mounted.state, 4)
  assert.equal(cleaned, 1)
  assert.equal(route.ctx.get('memory'), undefined)
  await assert.rejects(cached.search('late'), /closed/)
  assert.equal(await ctx.memory.search('c'), 'native:c')
  await host.close()
})

test('a rejected route installs nothing, and host shutdown revokes managed credentials', async () => {
  const host = createHost()
  const before = host.ctx.registry.size
  await assert.rejects(routeServices(host.ctx, { local: a, peer: b, inject: [] }), /routed/)
  await assert.rejects(routeServices(host.ctx, { local: a, peer: b, inject: [memory] }), /transport/)
  assert.equal(host.ctx.registry.size, before)
  const route = await routeServices(host.ctx, {
    local: a,
    peer: b,
    inject: [memory],
    send: async () => assert.fail('closed'),
  })
  const cached = route.ctx.get('memory')
  await host.close()
  await assert.rejects(cached.search('late'), /closed/)
  await route.close()
})
test('a callback cannot omit or extend its original deadline', async (t) => {
  const host = createHost()
  const deadline = Date.now() + 10000
  const observed = []
  host.ctx.provide('path', {
    async resolve() {
      observed.push(currentCall().deadline)
      return 'done'
    },
  })
  const route = bindChannel(host.ctx, {
    local: a,
    peer: b,
    provide: [path],
    inject: [memory],
    async send(req) {
      for (const [i, ms] of [undefined, deadline + 50000, deadline - 1000].entries()) {
        const frame = {
          ...base,
          ...b,
          key: 'path',
          method: 'resolve',
          parentRequestId: req.requestId,
          requestId: 'cb-' + i,
        }
        if (ms !== undefined) frame.deadline = ms
        assert.equal((await route.receive(frame)).status, 'ok')
      }
      return {
        ...b,
        kind: 'response',
        protocolVersion: '0.1',
        requestId: req.requestId,
        version: req.version,
        status: 'ok',
        payload: null,
      }
    },
  })
  t.after(async () => {
    await route.close()
    await host.close()
  })
  await host.ctx.memory.search('q', { deadline })
  assert.deepEqual(observed, [deadline, deadline, deadline - 1000])
})

test('each encoding checks the current frame and decoding recovers from invalid UTF-8', () => {
  const request = copy(base)
  request.payload = [1, Number.NaN]
  assert.throws(() => encodeEnvelope(request), /nonfinite/)
  request.payload = 1
  request.version = '+1.0'
  assert.throws(() => encodeEnvelope(request), /contract version/)
  request.version = '1.0'
  request.deadline = -1
  assert.throws(() => encodeEnvelope(request), /deadline/)
  assert.throws(() => decodeEnvelope(Uint8Array.of(195)))
  assert.deepEqual(decodeEnvelope(Buffer.from(encodeEnvelope(base))), base)
})

test('a pre-cancelled or expired request never emits an orphan cancellation', async (t) => {
  const host = createHost()
  const sent = []
  const route = bindChannel(host.ctx, {
    local: a,
    peer: b,
    inject: [memory],
    send(frame) {
      sent.push(frame)
      throw new Error('unexpected transport call')
    },
  })
  t.after(async () => {
    await route.close()
    await host.close()
  })
  await assert.rejects(host.ctx.memory.search('q', { deadline: 0 }), /deadline exceeded/)
  await assert.rejects(host.ctx.memory.search('q', { signal: AbortSignal.abort() }), /abort/i)
  await route.close()
  assert.deepEqual(sent, [])
})

test('a detached continuation cannot borrow a reused request ID', async (t) => {
  const host = createHost()
  const release = Promise.withResolvers()
  const second = Promise.withResolvers()
  let detached,
    finished = 0,
    sends = 0
  host.ctx.provide('path', {
    async resolve(q) {
      if (q === 'first') {
        detached = release.promise.then(() => host.ctx.memory.search('stale'))
      } else {
        second.resolve()
        await release.promise
        await new Promise((resolve) => setImmediate(resolve))
      }
      finished++
      return 1
    },
  })
  const route = bindChannel(host.ctx, {
    local: a,
    peer: b,
    provide: [path],
    inject: [memory],
    send() {
      sends++
      throw new Error('stale frame submitted')
    },
  })
  t.after(async () => {
    release.resolve()
    await route.close()
    await host.close()
  })
  const frame = { ...base, ...b, key: 'path', method: 'resolve', payload: 'first' }
  assert.equal((await route.receive(frame)).status, 'ok')
  const next = route.receive({ ...frame, payload: 'second' })
  await second.promise
  release.resolve()
  await assert.rejects(detached, /parent request ended/)
  assert.equal((await next).status, 'ok')
  assert.equal(finished, 2)
  assert.equal(sends, 0)
})

test('reusing a frame for overlapping reads cannot misroute replies or leak a live ID', async (t) => {
  const host = createHost()
  const release = Promise.withResolvers()
  host.ctx.provide('memory', {
    async search(q) {
      if (q === 'one') await release.promise
      return q
    },
  })
  const route = bindChannel(host.ctx, { local: b, peer: a, provide: [memory] })
  t.after(async () => {
    release.resolve()
    await route.close()
    await host.close()
  })
  const frame = { ...base }
  const first = route.receive(frame)
  frame.requestId = 'second'
  frame.payload = 'two'
  frame.version = '1.1'
  const second = await route.receive(frame)
  assert.equal(second.requestId, 'second')
  assert.equal(second.payload, 'two')
  release.resolve()
  const result = await first
  assert.equal(result.requestId, base.requestId)
  assert.equal(result.version, base.version)
  assert.equal(result.payload, 'one')
  assert.equal((await route.receive({ ...base })).status, 'ok')
})


test('only bounded public application errors carry service details on the channel', async (t) => {
  const left = createHost()
  const right = createHost()
  right.ctx.provide('memory', {
    search(q) {
      if (q === 'private') throw new Error('/internal/path')
      if (q === 'large') throw new ApplicationError('LookupError', 'NO_ITEM', 'x'.repeat(8193))
      if (q === 'invalid') throw new ApplicationError('LookupError', 'NO_ITEM', 'test', new Date())
      if (q === 'unknown') throw new ApplicationError('LookupError', 'NO_ITEM', '未找到标签', [0, false, null])
      return q
    },
  })
  const remote = bindChannel(right.ctx, {
    local: b, peer: a, provide: [memory], send: async () => assert.fail('unexpected reverse call'),
  })
  const local = bindChannel(left.ctx, {
    local: a, peer: b, inject: [memory],
    send: async (request) => copy(await remote.receive(copy(request))),
  })
  t.after(async () => {
    await Promise.all([local.close(), remote.close()])
    await Promise.all([left.close(), right.close()])
  })
  await assert.rejects(left.ctx.memory.search('unknown'), (error) => {
    assert(error instanceof ApplicationError)
    assert.deepEqual([error.name, error.code, error.message, error.data],
      ['LookupError', 'NO_ITEM', '未找到标签', [0, false, null]])
    return true
  })
  for (const key of ['large', 'invalid', 'private']) {
    await assert.rejects(left.ctx.memory.search(key), (error) => {
      assert(error instanceof ChannelError)
      assert.deepEqual(error.failure, {
        code: 'service_error', message: 'service_error', started: true, stage: 'execution',
      })
      return true
    })
  }
  assert.equal(await left.ctx.memory.search('ok'), 'ok')
})
