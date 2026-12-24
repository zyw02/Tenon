// Compare the same contract, dependency transitions and call results with
// the pinned, unmodified Cordis runtime. JS is only the reference test driver.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '../../..')
const built = existsSync(resolve(root, 'runtime')) ? 'runtime' : 'target/dylib-lab'
const library = resolve(process.env.PLUGIN_SDK_HOME || process.env.AIOS_LAB_HOME || (process.argv[2] ?? resolve(root, built)))
const images = resolve(library, 'plugins')
const require = createRequire(resolve(root, 'sdk/cordis/package.json'))
const { Context } = await import(require.resolve('@deepseek-ai/cordis'))
assert.equal(require('@deepseek-ai/cordis/package.json').version, '4.2.1')
const metadata = name => JSON.parse(readFileSync(resolve(images, name + '.plugin.json'), 'utf8'))
const a = metadata('unit-a'), b = metadata('unit-b')
assert.deepEqual(a.inject, ['catalog'])
assert.equal(a.provide, 'report')
assert.equal(b.provide, 'catalog')
assert.equal(b.inject, undefined)
assert.deepEqual(a.contracts.inject[0].methods, ['getLabel', 'getSource'])
assert.deepEqual(a.contracts.inject[0].methods, b.contracts.provide[0].methods)
assert.deepEqual(b.contracts.inject[0].methods, a.contracts.provide[0].methods)

const ctx = new Context()
let activations = 0
const report = ctx.plugin({
  name: a.id, inject: a.inject,
  apply(c) {
    activations++
    c.provide(a.provide, {
      async render(n) { return 'Report/' + await c.catalog.getLabel(n) },
      async title() { return 'AIOS' },
    })
  },
})
const directory = (next) => ({
  async getLabel(n) { return next ? 'asset-' + String(n).padStart(4, '0') : 'item-' + n },
  async getSource() { return await ctx.get('report')?.title() ?? 'standalone' },
})
await report
const expected = [!!ctx.get('report')]
let withdraw = ctx.provide(b.provide, directory(false))
await report
expected.push(await ctx.report.render(42), await ctx.catalog.getSource())
ctx.set('catalog', directory(true))
await report
assert.equal(activations, 1)
expected.push(await ctx.report.render(42), await ctx.catalog.getSource())
await withdraw()
await report
expected.push(!!ctx.get('report'))
withdraw = ctx.provide('catalog', directory(false))
await report
assert.equal(activations, 2)
expected.push(await ctx.report.render(42))
await report.dispose()
expected.push(await ctx.catalog.getSource())
await withdraw()

const input = ['load unit-a','load unit-b','render 42','source','load unit-b2','render 42','source',
  'remove directory','load unit-b','render 42','remove reports','source','stop',''].join('\n')
const rows = execFileSync(resolve(library,'plugin-host'), [images], {
  env: { LD_LIBRARY_PATH: library }, input, encoding: 'utf8', timeout: 15000,
}).trim().split('\n').map(line => JSON.parse(line))
for (const row of rows) assert.ok(!row.error, JSON.stringify(row))
const actual = [rows[1].state.report, rows[3].result, rows[4].result, rows[6].result,
  rows[7].result, rows[8].state.report, rows[10].result, rows[12].result]
assert.deepEqual(actual,expected)
const instance = row => row.state.mapped.find(item => item.id === 'reports').serial
assert.equal(instance(rows[2]), instance(rows[5]))
assert.notEqual(instance(rows[5]), instance(rows[9]))
console.log('Cordis 4.2.1 and Rust dylib service lifecycle match:', JSON.stringify(actual))

// Run the same decision sequence in real Cordis and the Rust host. The
// application decides what to do with a bail value or an absent approval.
const flow = metadata('unit-flow')
const guard = metadata('unit-guard')
assert.deepEqual(flow.inject, ['report'])
assert.equal(guard.provide, undefined)
assert.deepEqual(guard.observes.map(e => e.topic).sort(), ['flow/requested', 'flow/review'])
assert.equal(guard.hooks.find(e => e.hook === 'flow/deny').phase, 'before')
assert.deepEqual(flow.emits.map(e => e.topic).sort(),
  [...guard.observes.map(e => e.topic), ...guard.hooks.map(e => e.hook)].sort())

const app = new Context()
app.provide('report', { async title() { return 'AIOS' } })
const sequence = ['load unit-a', 'load unit-b', 'load unit-flow']
const reference = []
let executed = 0
function guardPlugin(version) {
  return app.plugin({
    name: 'guard',
    apply(c) {
      let requested = 0, first = 0, reviewed = 0
      c.on('flow/requested', function (id) {
        assert.equal(this.id, id)
        requested++
      })
      c.once('flow/requested', () => first++)
      c.on('flow/review', async request => {
        assert.equal(request.action, 'render')
        assert.notEqual(request.id, 13)
        reviewed++
      })
      c.on('flow/deny', id => id === 13 ? 'denied/' + version : undefined)
      c.on('flow/approve', async id => id !== 14 && await c.get('report')?.title() === 'AIOS')
      c.on('flow/label', (_id, next) => version + '/' + next())
      c.on('flow/execute', async (id, next) => id === 15 ? 'blocked' : version + '/' + await next())
      c.on('flow/counts', async () =>
        version + ';requested=' + requested + ';once=' + first + ';reviewed=' + reviewed)
    },
  })
}
async function action(id) {
  app.emit({id}, 'flow/requested', id)
  const reason = app.bail('flow/deny', id)
  if (reason !== undefined) return reason
  await app.parallel('flow/review', { id, action: 'render' })
  if (await app.serial('flow/approve', id) !== true) return 'not-approved'
  const label = app.waterfall('flow/label', id, () => 'ready')
  const output = await app.waterfall('flow/execute', id, async () => {
    executed++
    return 'Report/item-' + id
  })
  return label + '|' + output
}
async function run(...ids) {
  for (const id of ids) {
    sequence.push('action ' + id)
    reference.push(await action(id))
  }
  sequence.push('stats')
  reference.push('executed=' + executed + ';' + (await app.serial('flow/counts') ?? 'absent'))
}
await run(42)
const first = guardPlugin('v1')
await first
sequence.push('load unit-guard')
await run(13, 14, 15, 42)
await first.dispose()
const next = guardPlugin('v2')
await next
sequence.push('load guard2')
await run(13, 42)
await next.dispose()
sequence.push('remove guard')
await run(42)
const trace = execFileSync(resolve(library,'plugin-host'), [images], {
  env: { LD_LIBRARY_PATH: library }, input: [...sequence, 'stop', ''].join('\n'), encoding: 'utf8', timeout: 15000,
}).trim().split('\n').map(line => JSON.parse(line))
for (const row of trace) assert.ok(!row.error, JSON.stringify(row))
assert.deepEqual(trace.filter(r => 'result' in r).map(r => r.result), reference)
assert.deepEqual(trace.at(-1).proc_inodes, [])
console.log('Cordis 4.2.1 and Rust dylib event/Hook results match:', JSON.stringify(reference))
