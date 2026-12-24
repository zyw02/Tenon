import test from 'node:test'
import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import { resolve } from 'node:path'
import { createHost } from '../../../sdk/cordis/index.mjs'

const source = process.env.AIOS_DSH_ROOT
const load = createRequire(source ? resolve(source, 'package.json') : import.meta.url)
const { Context, EventsService } = load('@deepseek-ai/cordis')
const scope = load('@deepseek-ai/dsh-scope')
const topic = 'topic'
function host() {
  return createHost({ Context, scopedEvents: { scope, topics: [topic] } })
}
function collect(ctx, receiver, name = topic) {
  const args = [receiver, name, 1]
  const result = ctx.events.dispatch('emit', args)
  assert.deepEqual(args, [1])
  return result
}
function fire(ctx, receiver, name = topic) {
  return collect(ctx, receiver, name).map((fn) => fn())
}

test('a host narrows only selected DSH snapshots and still applies the native filter', async (t) => {
  const h = host(),
    { ctx } = h
  t.after(() => h.close())
  const keys = Array.from({ length: 1000 }, () => ({}))
  const contexts = keys.map((k) => scope.createScope(ctx, k).ctx)
  let checks = 0
  for (const [i, c] of contexts.entries()) {
    c.on(topic, () => i)
    c.on('other', () => i)
  }
  const deny = 284,
    selected = 27
  const carrier = scope.scopeTarget(
    {
      [Context.filter](listener) {
        ++checks
        return scope.scopeOf(listener) !== keys[deny]
      },
    },
    keys[selected]
  )
  const link = scope.bindScopeParent(keys[selected], keys[deny])
  ctx.on(topic, () => -1)
  contexts[231].on(topic, () => -2, { global: true, prepend: true })
  assert(ctx.events instanceof EventsService)
  assert.deepEqual(fire(ctx, carrier), [-2, selected, -1])
  assert.equal(checks, 3)
  link.rebind(keys[5])
  assert.deepEqual(fire(ctx, carrier), [-2, 5, selected, -1])
  assert.equal(checks, 6)
  checks = 0
  assert.deepEqual(fire(ctx, carrier, 'other'), [5, selected])
  assert.equal(checks, 1000)
  assert.equal(fire(ctx, {}).length, 1002)
  assert.deepEqual(fire(ctx, scope.scopeTarget({}, undefined)), [-2, -1])
  const none = {
    [Context.filter]() {
      return false
    },
  }
  assert.deepEqual(fire(ctx, none), [-2])
})

test('original snapshot, disposal, once, errors and internal dispatch observers keep native behavior', async (t) => {
  const h = host(),
    { ctx } = h
  t.after(() => h.close())
  const k = {},
    c = scope.createScope(ctx, k),
    target = scope.scopeTarget({}, k)
  for (let i = 0; i < 16; ++i) scope.createScope(ctx, {}).ctx.on(topic, () => assert.fail('other scope'))
  const record = []
  const a = c.ctx.on(topic, function () {
    assert.equal(this, target)
    record.push('a')
  })
  c.ctx.once(topic, () => record.push('once'))
  const before = collect(ctx, target)
  a()
  c.ctx.on(topic, () => record.push('prepend'), true)
  for (const cb of before) cb()
  assert.deepEqual(record, ['once'])
  const err = new Error('contained by consumer')
  c.ctx.on(topic, () => {
    throw err
  })
  const list = collect(ctx, target)
  assert.equal(list.length, 2)
  list[0]()
  assert.throws(list[1], (e) => e === err)
  const observe = ctx.on('internal/dispatch', function (type, name) {
    if (name === topic) c.ctx.on(topic, () => record.push('late'), true)
  })
  const observed = collect(ctx, target)
  assert.equal(observed.length, 3)
  observed[0]()
  observe()
  assert.deepEqual(record, ['once', 'prepend', 'late'])
  const stale = collect(ctx, target)
  await c.dispose()
  for (const cb of stale) assert.equal(cb(), undefined)
  assert.deepEqual(fire(ctx, target), [])
})

test('same callbacks as Cordis through mixed insertions, removals, parent changes and wholesale recreation', async (t) => {
  const h = host(),
    native = new Context()
  t.after(async () => {
    await native.fiber.dispose()
    await h.close()
  })
  const keys = Array.from({ length: 32 }, () => ({}))
  const contexts = [native, h.ctx].map((root) => [root, ...keys.map((k) => scope.createScope(root, k).ctx)])
  const binding = scope.bindScopeParent(keys[31], keys[0])
  scope.bindScopeParent(keys[0], keys[1])
  const registrations = []
  let seed = 915509
  function draw(n) {
    seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0
    return seed % n
  }
  for (let i = 0; i < 3000; ++i) {
    if (i % 431 === 430) {
      while (registrations.length) for (const remove of registrations.pop()) remove()
      assert.deepEqual(fire(h.ctx, {}), [])
    }
    if (i % 29 === 0) binding.rebind(keys[draw(30)])
    if (registrations.length && draw(5) < 2) {
      for (const remove of registrations.splice(draw(registrations.length), 1)[0]) remove()
    } else {
      const target = draw(contexts[0].length)
      const options = { global: draw(23) === 0, prepend: draw(3) === 0 }
      registrations.push(contexts.map((cs) => cs[target].on(topic, () => i, options)))
    }
    if (i % 5 !== 0) continue
    const carrier = scope.scopeTarget({}, keys[i % 10 === 0 ? 31 : draw(keys.length)])
    assert.deepEqual(fire(h.ctx, carrier), fire(native, carrier), 'step ' + i)
  }
})

test('an independent host has its own dispatch table and opt-in never changes upstream prototypes', async (t) => {
  const native = new Context()
  const dispatch = EventsService.prototype.dispatch
  const indexed = host(),
    other = host()
  t.after(async () => {
    await native.fiber.dispose()
    await indexed.close()
    await other.close()
  })
  assert.equal(native.events.dispatch, dispatch)
  assert.equal(EventsService.prototype.dispatch, dispatch)
  assert.notEqual(indexed.ctx.events.dispatch, dispatch)
  assert.notEqual(indexed.ctx.events.dispatch, other.ctx.events.dispatch)
  assert.throws(() => createHost({ scopedEvents: { topics: ['internal/listener'], scope } }), TypeError)
  assert.throws(() => createHost({ scopedEvents: { topics: [topic], scope: {} } }), TypeError)
})
