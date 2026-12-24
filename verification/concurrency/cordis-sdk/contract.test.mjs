import { strict as assert } from 'node:assert'
import { createRequire } from 'node:module'
import { test as suite } from 'node:test'
import { createHostWith } from '../../../sdk/cordis/host.mjs'
import { pathToFileURL } from 'node:url'
const fixture = process.env.AIOS_DSH_ROOT
const require = createRequire(fixture ? pathToFileURL(fixture + '/package.json') : import.meta.url)
const { Context, Service } = await import(pathToFileURL(require.resolve('@deepseek-ai/cordis')))
assert.equal(require('@deepseek-ai/cordis/package.json').version, '4.2.1')

for (const kind of ['Cordis 4.2.1', 'AIOS host']) {
  const test = (title, run) =>
    suite(kind + ' — ' + title, async (t) => {
      const hosts = []
      function context() {
        if (kind === 'Cordis 4.2.1') return new Context()
        const host = createHostWith(Context)
        hosts.push(host)
        return host.ctx
      }
      t.after(async () => {
        for (const host of hosts) await host.close()
      })
      await run(context)
    })

  test('Cordis get, property dispatch, isolation and disposal', (context) => {
    const ctx = context()
    const remove = ctx.provide('memory', { search: (q) => 'v1:' + q })
    assert.equal(ctx.get('memory').search('q'), 'v1:q')
    assert.equal(ctx.memory.search('q'), 'v1:q')
    const child = ctx.isolate('memory')
    assert.equal(child.get('memory'), undefined)
    assert.equal(ctx.memory.search('q'), 'v1:q')
    remove()
    assert.equal(ctx.get('memory'), undefined)
  })
  test('Cordis visits remaining listeners after exceptions and consumes once', (context) => {
    const ctx = context()
    const log = []
    ctx.on('text/indexed', (text) => {
      log.push(text)
      throw new Error('first')
    })
    ctx.once('text/indexed', () => log.push('once'))
    ctx.on('text/indexed', () => {
      throw new Error('last')
    })
    for (const text of ['a', 'b']) {
      assert.throws(
        () => ctx.emit('text/indexed', text),
        (error) => {
          assert.ok(error instanceof AggregateError)
          assert.deepEqual(
            error.errors.map((err) => err.message),
            ['first', 'last']
          )
          return true
        }
      )
    }
    assert.deepEqual(log, ['a', 'once', 'b'])
  })
  test('Cordis inject starts a child independently from its caller', async (context) => {
    const ctx = context()
    const remove = ctx.provide('memory', { search: (q) => 'v1:' + q })
    const calls = []
    const child = ctx.inject(['memory'], (c) => {
      calls.push(c.memory.search('q'))
      c.effect(() => () => calls.push('cleaned'))
    })
    await child
    assert.deepEqual(calls, ['v1:q'])
    await child.dispose()
    assert.deepEqual(calls, ['v1:q', 'cleaned'])
    assert.equal(ctx.get('memory').search('q'), 'v1:q')
    remove()
  })
  test('Cordis waits for all inputs, removes effects and mounts again', async (context) => {
    const ctx = context()
    const log = []
    const fiber = ctx.inject(['memory', 'ticker'], (c) => {
      log.push(c.memory.search())
      c.effect(() => () => {
        log.push('cleanup')
      })
    })
    const removeFirst = ctx.provide('memory', { search: () => 'A' })
    await fiber
    assert.deepEqual(log, [])
    const removeTicker = ctx.provide('ticker', {})
    await fiber
    assert.deepEqual(log, ['A'])
    await removeFirst()
    await fiber
    assert.deepEqual(log, ['A', 'cleanup'])
    const removeNext = ctx.provide('memory', { search: () => 'B' })
    await fiber
    await fiber.dispose()
    assert.deepEqual(log, ['A', 'cleanup', 'B', 'cleanup'])
    await removeTicker()
    await removeNext()
  })
  test('bail and serial retain zero and empty strings as decisions', async (context) => {
    for (const method of ['bail', 'serial']) {
      for (const first of [0, '']) {
        const ctx = context()
        const seen = []
        const handles = [false, null, undefined, first, 'unreachable'].map((value) =>
          ctx.on('flow/check', () => {
            seen.push(value)
            return value
          })
        )
        assert.equal(await ctx[method]('flow/check'), first)
        assert.deepEqual(seen, [false, null, undefined, first])
        handles.forEach((off) => off())
      }
    }
  })
  test('parallel runs all handlers and aggregates in dispatch order', async (context) => {
    const ctx = context()
    const gate = Promise.withResolvers()
    const handles = [
      ctx.on('flow/parallel', async () => {
        await gate.promise
        throw Error('first')
      }),
      ctx.on('flow/parallel', async () => {
        throw Error('second')
      }),
      ctx.on('flow/parallel', () => gate.resolve()),
    ]
    await assert.rejects(ctx.parallel('flow/parallel'), (err) => {
      assert.ok(err instanceof AggregateError)
      assert.deepEqual(
        err.errors.map((e) => e.message),
        ['first', 'second']
      )
      return true
    })
    handles.forEach((off) => off())
  })
  test('waterfall supports a veto, a transformed result and one next per layer', (context) => {
    const ctx = context()
    const seen = []
    const handles = [
      ['a', 10],
      ['b', 20],
    ].map(([name, add]) =>
      ctx.on('flow/wrap', (input, next) => {
        seen.push([name, 'enter'])
        if (input === 'stop') return 12
        const result = next()
        assert.throws(() => next(), /multiple times/)
        seen.push([name, 'exit'])
        return result + add
      })
    )
    assert.equal(
      ctx.waterfall('flow/wrap', 'ok', () => 2),
      32
    )
    assert.deepEqual(seen, [
      ['a', 'enter'],
      ['b', 'enter'],
      ['b', 'exit'],
      ['a', 'exit'],
    ])
    seen.length = 0
    assert.equal(
      ctx.waterfall('flow/wrap', 'stop', () => 2),
      12
    )
    assert.deepEqual(seen, [['a', 'enter']])
    handles.forEach((off) => off())
  })
  test('only the providing fiber can set a service and derived views do not mutate the parent', async (context) => {
    const root = context()
    const outer = root.extend({ versionTag: 1 })
    const inner = outer.extend({ versionTag: 2 })
    assert.equal(outer.versionTag, 1)
    assert.equal(inner.versionTag, 2)
    assert.equal(root.versionTag, undefined)
    assert.throws(() => root.set('reader', {}), /without provide/)
    let owner
    const f = await inner.plugin((c) => {
      owner = c
      c.provide('reader', { value: 'first' })
    })
    assert.equal(owner.versionTag, 2)
    assert.equal(root.get('reader').value, 'first')
    assert.throws(() => root.set('reader', {}), /multiple fibers/)
    owner.set('reader', { value: 'new' })
    assert.equal(root.get('reader').value, 'new')
    await f.dispose()
    assert.equal(root.get('reader'), undefined)
  })
  test('intercept applies to the caller and combines outer metadata before inner metadata', async (context) => {
    class Memory extends Service {
      constructor(ctx) {
        super(ctx, 'memory')
      }
      options() {
        return this[Service.resolveIntercept]()
      }
    }
    const root = context()
    new Memory(root)
    const outer = root.intercept('memory', { outer: 1, mode: 'outer' })
    const inner = outer.intercept('memory', { mode: 'inner' })
    assert.deepEqual(inner.memory.options(), { outer: 1, mode: 'inner' })
    assert.deepEqual(outer.memory.options(), { outer: 1, mode: 'outer' })
    assert.deepEqual(root.memory.options(), {})
  })
  test('a local plugin config update and restart run cleanup once per activation', async (context) => {
    const root = context()
    const log = []
    const child = await root.plugin(
      (c, config) => {
        const value = config.value
        log.push('start:' + value)
        c.effect(() => () => log.push('end:' + value))
      },
      { value: 1 }
    )
    await child.update({ value: 2 })
    await child.restart()
    await child.dispose()
    assert.deepEqual(log, ['start:1', 'end:1', 'start:2', 'end:2', 'start:2', 'end:2'])
  })
  test('asynchronous waterfall crosses multiple listeners owned by a single fiber', async (context) => {
    const root = context()
    const child = await root.plugin((c) => {
      for (const add of [1, 3, 5]) {
        c.on('flow/wait', async (text, next) => {
          return (await next()) + add
        })
      }
    })
    assert.equal(await root.waterfall('flow/wait', 'ok', async () => 2), 11)
    await child.dispose()
    assert.equal(await root.waterfall('flow/wait', 'ok', async () => 2), 2)
  })
  test('JavaScript runtime keeps accessor, mixin, bound receiver and disposal', async (context) => {
    const ctx = context()
    const handle = await ctx.plugin((c) => {
      c.provide('sample', {
        value: 3,
        twice() {
          return 2 * this.value
        },
      })
      c.accessor('greeting', {
        get() {
          return 'ready'
        },
      })
      c.mixin('sample', { twice: 'doubleSample' })
    })
    assert.equal(ctx.doubleSample(), 6)
    assert.equal(ctx.greeting, 'ready')
    await handle.dispose()
    assert.equal(ctx.get('sample'), undefined)
    assert.equal(ctx.greeting, undefined)
    assert.equal(ctx.doubleSample, undefined)
  })
  test('DSH receiver filtering, global listeners and symbols remain local to Cordis', (context) => {
    const ctx = context()
    const receiver = { [Context.filter]: () => false }
    const event = Symbol('custom')
    const seen = []
    const off = ctx.on(event, () => assert.fail('local handler must be filtered'))
    const global = ctx.on(
      event,
      function () {
        seen.push(this === receiver)
      },
      { global: true }
    )
    ctx.emit(receiver, event)
    assert.deepEqual(seen, [true])
    off()
    global()
  })
  test('a pending provider is visible only to a non-strict Cordis lookup', async (context) => {
    const ctx = context()
    const ready = Promise.withResolvers()
    const release = Promise.withResolvers()
    const handle = ctx.plugin(async (c) => {
      c.provide('temporary', { value: 7 })
      ready.resolve()
      await release.promise
    })
    await ready.promise
    assert.equal(ctx.get('temporary'), undefined)
    assert.equal(ctx.get('temporary', false).value, 7)
    release.resolve()
    await handle
    assert.equal(ctx.get('temporary').value, 7)
    await handle.dispose()
  })
}
