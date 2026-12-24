// DSH Cordis observations paired with ../behavior_compare.rs and ../extension_contract.rs.
import assert from 'node:assert/strict'
import { isAbsolute } from 'node:path'
import { test } from 'node:test'
import { pathToFileURL } from 'node:url'

const entry = process.env.DSH_CORDIS_ENTRY
assert.ok(entry && isAbsolute(entry), 'Set DSH_CORDIS_ENTRY to the verified Cordis entry (see docs/cordis-parity.md)')
const { Context, Service } = await import(pathToFileURL(entry))

function signal() {
  let resolve
  const promise = new Promise((done) => { resolve = done })
  return { promise, resolve }
}

const timeout = { timeout: 3000 } // Watchdog only; ordering comes from explicit gates.

test('emit_return_boundary', timeout, async () => {
  const root = new Context()
  const release = signal()
  const finished = signal()
  const trace = []
  const off = root.on('parity/changed', async (payload) => {
    trace.push(['entered', payload])
    await release.promise
    trace.push('finished')
    finished.resolve()
  })
  try {
    root.emit('parity/changed', 42)
    trace.push('returned')
    assert.deepEqual(trace, [['entered', 42], 'returned'])
    release.resolve()
    await finished.promise
    assert.deepEqual(trace, [['entered', 42], 'returned', 'finished'])
  } finally {
    release.resolve()
    off()
  }
})

test('dependency_withdrawal', timeout, async () => {
  const root = new Context()
  const cleanupEntered = signal()
  const releaseCleanup = signal()
  const restarted = signal()
  const seen = []
  const cleaned = []
  const providerCleaned = signal()
  const primary = root.plugin((ctx) => {
    ctx.provide('parityA', 1)
    ctx.effect(() => () => { providerCleaned.resolve() })
  })
  await primary
  const consumer = root.inject(['parityA'], (ctx) => {
    const value = ctx.parityA
    ctx.on('parity/probe', () => seen.push(ctx.parityA))
    ctx.effect(() => async () => {
      cleaned.push(ctx.parityA)
      if (value === 1) {
        cleanupEntered.resolve()
        await releaseCleanup.promise
      }
    })
    if (value === 2) restarted.resolve()
  })
  await consumer
  let fallback
  let disposal
  try {
    root.emit('parity/probe')
    assert.deepEqual(seen, [1])
    let primaryDisposed = false
    disposal = Promise.resolve(primary.dispose()).then(() => { primaryDisposed = true })
    await cleanupEntered.promise
    assert.equal(root.get('parityA'), undefined)
    assert.equal(primaryDisposed, false)
    assert.deepEqual(cleaned, [1]) // Consumer cleanup can still read its original binding.
    releaseCleanup.resolve()
    await disposal
    await providerCleaned.promise
    root.emit('parity/probe')
    assert.deepEqual(seen, [1])

    fallback = root.plugin((ctx) => { ctx.provide('parityA', 2) })
    await fallback
    await restarted.promise
    root.emit('parity/probe')
    assert.deepEqual(seen, [1, 2])
    assert.deepEqual(cleaned, [1])
  } finally {
    releaseCleanup.resolve()
    await (disposal ?? primary.dispose())
    await consumer.dispose()
    await fallback?.dispose()
  }
})

test('single_key_isolation', timeout, async () => {
  const root = new Context()
  const base = root.plugin((ctx) => {
    ctx.provide('parityA', { value: 1 })
    ctx.provide('parityB', { value: 9 })
  })
  await base
  const isolated = root.isolate('parityA')
  const inheritedB = root.get('parityB')
  let override
  try {
    assert.equal(isolated.get('parityA'), undefined)
    assert.ok(inheritedB)
    assert.strictEqual(isolated.get('parityB'), inheritedB)
    override = isolated.plugin((ctx) => { ctx.provide('parityA', { value: 2 }) })
    await override
    assert.equal(isolated.get('parityA').value, 2)
    assert.equal(root.get('parityA').value, 1)
    assert.strictEqual(isolated.get('parityB'), inheritedB)
  } finally {
    await override?.dispose()
    await base.dispose()
  }
})

test("once_prepend_boundary", () => {
  const ctx = new Context();
  const trace = [];
  for (const n of [1, 2]) {
    ctx.on("probe-order", () => trace.push("ordinary-" + n));
    ctx.once("probe-order", () => trace.push("prepend-" + n), { prepend: true });
  }
  ctx.emit("probe-order");
  ctx.emit("probe-order");
  assert.deepEqual(trace, ["prepend-2", "prepend-1", "ordinary-1", "ordinary-2", "ordinary-1", "ordinary-2"]);
});

test('individual_effect_disposal', timeout, async () => {
  const root = new Context()
  const cleaned = []
  let early
  const owner = root.plugin((ctx) => {
    ctx.effect(() => () => { cleaned.push('first') })
    early = ctx.effect(() => () => { cleaned.push('early') })
    ctx.effect(() => () => { cleaned.push('last') })
  })
  await owner
  try {
    await early()
    await early()
    assert.deepEqual(cleaned, ['early'])
  } finally {
    await owner.dispose()
  }
  assert.deepEqual(cleaned, ['early', 'last', 'first'])
})

test('nested_conditional_feature', timeout, async () => {
  const root = new Context()
  const starts = []
  const stops = []
  const ready = [signal(), signal()]
  const parent = root.plugin((ctx) => {
    starts.push('parent')
    ctx.effect(() => () => { stops.push('parent') })
    ctx.plugin((branch) => {
      starts.push('branch')
      branch.effect(() => () => { stops.push('branch') })
      branch.inject(['supply'], (feature) => {
        const value = feature.supply
        starts.push(value)
        feature.effect(() => () => { stops.push(value) })
        ready[value - 1].resolve()
      })
    })
  })
  let supply
  try {
    await parent
    assert.deepEqual(starts, ['parent', 'branch'])
    supply = root.plugin((ctx) => { ctx.provide('supply', 1) })
    await ready[0].promise
    await supply.dispose()
    assert.deepEqual(stops, [1])
    supply = root.plugin((ctx) => { ctx.provide('supply', 2) })
    await ready[1].promise
    assert.deepEqual(starts, ['parent', 'branch', 1, 2])
    await parent.dispose()
    // This build starts separate fiber disposers in parallel. These markers
    // record synchronous entry for this registration order, not completion.
    assert.deepEqual(stops, [1, 'parent', 'branch', 2])
    assert.equal(root.get('supply'), 2)
  } finally {
    await parent.dispose()
    await supply?.dispose()
  }
})

test('declared_access_and_reflection', timeout, async () => {
  const root = new Context()
  const provider = root.plugin((ctx) => { ctx.provide('supply', 7) })
  await provider
  let caller
  const consumer = root.plugin((ctx) => { caller = ctx })
  try {
    await consumer
    assert.throws(() => caller.supply, /without inject/)
    assert.equal(caller.get('supply'), 7)
  } finally {
    await consumer.dispose()
    await provider.dispose()
  }
})

test('consumer_interception', timeout, async () => {
  class Probe extends Service {
    constructor(ctx) { super(ctx, 'probe') }
    read() { return this[Service.resolveConfig]() }
  }
  const root = new Context()
  const provider = root.plugin(Probe)
  await provider
  const inherited = root.intercept('probe', { common: 1, mode: 'base' })
  const read = []
  const a = inherited.inject({ probe: { mode: 'A' } }, (ctx) => { read[0] = () => ctx.probe.read() })
  const b = inherited.inject({ probe: { mode: 'B' } }, (ctx) => { read[1] = () => ctx.probe.read() })
  try {
    await Promise.all([a, b])
    assert.deepEqual(read[0](), { common: 1, mode: 'A' })
    assert.deepEqual(read[1](), { common: 1, mode: 'B' })
    assert.deepEqual(read[0](), { common: 1, mode: 'A' })
    assert.deepEqual(root.probe.read(), {})
  } finally {
    await a.dispose()
    await b.dispose()
    await provider.dispose()
  }
})

test('retirement_during_activation', timeout, async () => {
  const root = new Context()
  const entered = signal()
  const release = signal()
  const cleaned = []
  const owner = root.plugin(async (ctx) => {
    ctx.provide('candidate', 1)
    ctx.effect(() => () => { cleaned.push(1) })
    entered.resolve()
    await release.promise
  })
  try {
    await entered.promise
    assert.equal(root.get('candidate'), undefined)
    const disposed = owner.dispose()
    release.resolve()
    await disposed
    assert.equal(root.get('candidate'), undefined)
    assert.deepEqual(cleaned, [1])
  } finally {
    release.resolve()
    await owner.dispose()
  }
})
