import assert from 'node:assert/strict'
import test from 'node:test'
import * as native from '@deepseek-ai/cordis'
import { TimerService } from '@deepseek-ai/cordis-plugin-timer'
import { createHost, Service, Context } from '../index.mjs'
import { disposeAll } from '../host.mjs'

test('native identity and full entrypoints survive dependency withdrawal and asynchronous cleanup', async () => {
  const host = createHost()
  const { ctx } = host
  assert.strictEqual(Context, native.Context)
  assert.strictEqual(Service, native.Service)
  assert(Context.is(ctx))
  const log = []
  const waiting = host.plugin({
    inject: ['memory'],
    apply(c) {
      log.push(c.memory.read())
      c.effect(async () => {
        await Promise.resolve()
        return async () => {
          await Promise.resolve()
          log.push('left')
        }
      }, 'async install')
    },
  })
  assert.equal((await waiting).state, 0)
  class Memory extends Service {
    constructor(c) {
      super(c, 'memory')
    }
    read() {
      return 'class'
    }
  }
  const store = await host.activate(Memory)
  await waiting
  assert.equal(waiting.state, 2)
  await store.dispose()
  await waiting
  assert.equal(waiting.state, 0)
  const next = await host.activate((c) => {
    c.provide('memory', { read: () => 'function' })
  })
  await waiting
  assert.equal(next.state, 2)
  assert.deepEqual(log, ['class', 'left', 'function'])
  const close = host.close()
  assert.equal(host.close(), close)
  await close
  assert.equal(ctx.get('memory'), undefined)
  assert.equal(waiting.state, 4)
  assert.deepEqual(log, ['class', 'left', 'function', 'left'])
  assert.throws(() => host.plugin(() => {}), /closed/)
})

test('failed or pending activation leaves no orphaned registration', async () => {
  const host = createHost()
  const faulty = async (c) => {
    c.provide('staged', {})
    await Promise.resolve()
    throw new Error('activation failed')
  }
  await assert.rejects(host.activate(faulty), /activation failed/)
  assert.equal(host.ctx.registry.has(faulty), false)
  assert.equal(host.ctx.get('staged', false), undefined)
  const requires = {
    inject: ['missing'],
    apply() {
      assert.fail('unexpected activation')
    },
  }
  await assert.rejects(host.activate(requires), /inactive/)
  assert.equal(host.ctx.registry.has(requires.apply), false)
  await host.close()
})

test('class, native mixin, accessor, symbol, filter, receiver and timer remain native', async () => {
  const host = createHost()
  const ctx = host.ctx
  const log = []
  await host.activate(TimerService)
  const ev = Symbol('event')
  const receiver = { [Context.filter]: () => false }
  const f = await host.activate({
    inject: ['timer'],
    apply(c) {
      c.provide('arithmetic', { double: (n) => n * 2 })
      c.mixin('arithmetic', { double: 'twice' })
      c.accessor('answer', { get: () => 42 })
      c.on(ev, () => assert.fail('filtered'))
      c.on(
        ev,
        function () {
          log.push(this === receiver)
        },
        { global: true }
      )
      c.setTimeout(() => log.push('timer'), 30)
    },
  })
  assert.equal(ctx.twice(3), 6)
  assert.equal(ctx.answer, 42)
  ctx.emit(receiver, ev)
  await f.dispose()
  assert.equal(ctx.twice, undefined)
  assert.equal(ctx.answer, undefined)
  await new Promise((resolve) => setTimeout(resolve, 45))
  assert.deepEqual(log, [true])
  await host.close()
})
test('cleanup continues after an error and runs in reverse registration order', async () => {
  const order = []
  const fibers = [1, 2, 3].map((n) => ({
    async dispose() {
      order.push(n)
      if (n === 2) throw Error('two')
    },
  }))
  await assert.rejects(disposeAll(fibers), AggregateError)
  assert.deepEqual(order, [3, 2, 1])
  await disposeAll(fibers)
  assert.deepEqual(order, [3, 2, 1])
})
