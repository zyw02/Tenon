// Differential test. Cordis supplies the reference trace at runtime, with no
// pre-recorded "expected Rust" snapshots. The Rust side uses public SDK APIs.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createRequire } from 'node:module'
import { test } from 'node:test'
import { resolve } from 'node:path'
const require = process.env.AIOS_DSH_ROOT
  ? createRequire(resolve(process.env.AIOS_DSH_ROOT, 'package.json'))
  : createRequire(import.meta.url)
const { Context } = require('@deepseek-ai/cordis')
assert.equal(require('@deepseek-ai/cordis/package.json').version, '4.2.1')

async function cordisTrace() {
  const root = new Context()
  const log = [],
    samples = [],
    effects = [],
    reads = []
  // Exercise an injected service inside an active invocation, distinct from
  // the root's optional get() and the observer's activation-time lookup.
  const reader = root.inject(['memory'], (c) => {
    c.on('trace/note', (text) => {
      reads.push([
        c.memory.search(text),
        c.get('memory').search(text),
        !!c.isolate('memory').get('memory'),
      ])
    })
  })
  const observer = root.inject(['memory'], (c) => {
    log.push(c.memory.search('start'))
    c.on('trace/note', (text) => log.push('on:' + text))
    c.once('trace/note', (text) => {
      effects.push(c.fiber.getEffects().map((e) => e.label).filter((s) => s.startsWith('ctx.on(')))
      log.push('once:' + text)
    })
    c.on('trace/note', (text) => log.push('first:' + text), true)
    c.on('trace/check', () => undefined)
    c.on('trace/check', () => 0)
    c.on('trace/check', () => 7)
    c.on('trace/vote', async () => '')
    c.on('trace/vote', async () => 'later')
    c.on('trace/wrap', (text, next) => (text === 'stop' ? 12 : 10 + next()))
    c.on('trace/wrap', (_, next) => 20 + next())
    c.on('trace/async-wrap', async (text, next) => (text === 'stop' ? 12 : 10 + (await next())))
    c.effect(() => () => {
      log.push('cleanup')
    })
  })
  async function sample(input) {
    await observer
    await reader
    const memory = root.get('memory')?.search(input) ?? null
    const shadow = !!root.isolate('memory').get('memory')
    const count = () => root.events.dispatch('emit', ['trace/note']).length
    const before = count()
    root.emit('trace/note', input)
    const listeners = [before, count()]
    const check = root.bail('trace/check', input) ?? null
    const vote = (await root.serial('trace/vote', input)) ?? null
    const wrap = root.waterfall('trace/wrap', input, () => 2)
    const [outer] = root.events.dispatch('waterfall', ['trace/async-wrap'])
    let runs = 0
    const next = () => {
      ++runs
      return 2
    }
    const snapshot = (await outer?.(input, next)) ?? null
    samples.push({ input, memory, shadow, listeners, check, vote, wrap, snapshot, runs })
  }
  await sample('missing')
  const remove = root.provide('memory', { search: (q) => 'v1:' + q })
  await sample('ok')
  root.set('memory', { search: (q) => 'updated:' + q })
  await sample('stop')
  await remove()
  await sample('removed')
  const removeNext = root.provide('memory', { search: (q) => 'v2:' + q })
  await sample('back')
  await reader.dispose()
  await observer.dispose()
  await removeNext()
  return { samples, log, reads, effects }
}

test('Cordis and SDK preserve the same observable calls, decisions and cleanup across rebinding', async () => {
  const reference = await cordisTrace()
  assert.equal(reference.samples.length, 5)
  assert.deepEqual(
    reference.effects.map((labels) => labels.filter((s) => s === 'ctx.on("trace/note")').length),
    [2, 2]
  )
  assert.deepEqual(
    reference.samples.map((s) => s.listeners),
    [[0, 0], [4, 3], [3, 3], [0, 0], [4, 3]]
  )
  assert.deepEqual(
    reference.samples.map((s) => s.runs),
    [0, 1, 0, 0, 1]
  )
  assert.equal(reference.log.filter((x) => x === 'cleanup').length, 2)
  assert.deepEqual(reference.reads, [
    ['v1:ok', 'v1:ok', false],
    ['updated:stop', 'updated:stop', false],
    ['v2:back', 'v2:back', false],
  ])
  const output = execFileSync(
    'cargo',
    [
      '+1.98.1',
      'run',
      '--quiet',
      '--locked',
      '--manifest-path',
      'sdk/Cargo.toml',
      '--features',
      'wire',
      '--example',
      'contract_trace',
    ],
    { cwd: new URL('../../../', import.meta.url), encoding: 'utf8', timeout: 180000 }
  )
  const actual = JSON.parse(output)
  assert.deepEqual(actual, reference)
})

test('live config, vetoed restart, noSave, explicit restart and disposal agree with Cordis', async () => {
  const root = new Context()
  const ref = { starts: [], stops: [], observed: [], commits: [], states: [] }
  root.on('internal/commit', (_, config) => ref.commits.push(config.n))
  const fiber = root.plugin(
    (ctx, initial) => {
      ref.starts.push(initial.n)
      ctx.on('internal/update', (nextConfig, next) => (nextConfig.n === 2 ? undefined : next()))
      ctx.on('sample', () => ref.observed.push(ctx.fiber.effectiveConfig.n))
      return () => {
        ref.stops.push(initial.n)
      }
    },
    { n: 1 }
  )
  const sample = () => {
    ref.states.push(fiber.state)
    root.emit('sample')
  }
  await fiber
  sample()
  await fiber.update({ n: 2 })
  sample()
  await fiber.update({ n: 3 }, true)
  sample()
  await fiber.restart()
  sample()
  await fiber.dispose()
  sample()
  assert.deepEqual(ref.observed, [1, 2, 3, 3])
  assert.deepEqual(ref.commits, [2])
  const output = execFileSync(
    'cargo',
    [
      '+1.98.1',
      'run',
      '--quiet',
      '--locked',
      '--manifest-path',
      'sdk/Cargo.toml',
      '--features',
      'wire',
      '--example',
      'control_trace',
    ],
    { cwd: new URL('../../../', import.meta.url), encoding: 'utf8', timeout: 180000 }
  )
  assert.deepEqual(JSON.parse(output), ref)
})

test('the closest inject controls metadata without dropping outer intercepts or falsy values', async () => {
  const { Service } = require('@deepseek-ai/cordis')
  class Store extends Service {
    constructor(ctx) {
      super(ctx, 'memory')
    }
    [Service.mergeIntercept](...values) {
      return values
    }
    get() {
      return this[Service.resolveIntercept]()
    }
  }
  const root = new Context()
  await root.plugin(Store)
  const expected = []
  try {
    for (const metadata of [false, 0, '', null, { source: 'client' }]) {
      const inject = { memory: metadata }
      const mounted = await root.intercept('memory', 'outer').plugin({
        inject,
        async apply(ctx) {
          const branch = ctx.intercept('memory', 'branch')
          const nested = {}
          await branch.plugin((child) => {
            nested.plugin = child.memory.get()
          })
          await branch.inject([], (child) => {
            nested.empty = child.memory.get()
          })
          await branch.inject(['memory'], (child) => {
            nested.inject = child.memory.get()
          })
          expected.push({ declaration: inject, result: branch.memory.get(), nested })
        },
      })
      await mounted.dispose()
    }
  } finally {
    await root.fiber.dispose()
  }
  assert.equal(expected.length, 5)
  for (const { result, nested } of expected) {
    assert.deepEqual(nested.plugin, result)
    assert.deepEqual(nested.empty, result)
    assert.deepEqual(nested.inject, ['outer', 'branch'])
  }
  const output = execFileSync(
    'cargo',
    [
      '+1.98.1',
      'run',
      '--quiet',
      '--locked',
      '--manifest-path',
      'sdk/Cargo.toml',
      '--features',
      'wire',
      '--example',
      'injection_trace',
    ],
    { cwd: new URL('../../../', import.meta.url), encoding: 'utf8', timeout: 180000 }
  )
  assert.deepEqual(JSON.parse(output), expected)
})
