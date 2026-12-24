// A runtime, not a stub, is the reference for the observable lifecycle.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createRequire } from 'node:module'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const require = createRequire(resolve(here, '../../cordis/package.json'))
const { Context } = await import(require.resolve('@deepseek-ai/cordis'))
assert.equal(require('@deepseek-ai/cordis/package.json').version, '4.2.1')
const ctx = new Context()
let branch, sibling, started = 0, stopped = 0, parents = 0
const owner = ctx.plugin({
  name: 'reader',
  apply(c) {
    parents++
    sibling = c.plugin({
      name: 'basic',
      apply(local) {
        local.provide('reader', {
          async run(query) {
            return await local.serial('reader/recall', query) ?? 'basic'
          },
        })
      },
    })
    branch = c.inject(['memory'], child => {
      child.effect(() => {
        started++
        return () => { stopped++ }
      })
      child.on('reader/recall', query => child.memory.search(query))
    })
  },
})
await owner
await sibling
const trace = []
async function read() {
  await branch
  trace.push(await ctx.get('reader').run('project'))
}
await read()
const memory = { search: async q => q === 'project' ? 'AIOS' : '' }
let withdraw = ctx.provide('memory', memory)
await read()
await withdraw()
await read()
withdraw = ctx.provide('memory', memory)
await read()
assert.deepEqual([parents, started, stopped], [1, 2, 1])
await owner.dispose()
assert.deepEqual([parents, started, stopped], [1, 2, 2])
assert.equal(ctx.get('reader'), undefined)
assert.equal(await ctx.get('memory').search('project'), 'AIOS')
await withdraw()
const log = execFileSync('python3', ['-B', resolve(here, '../scoped_memory.py')], {
  encoding: 'utf8', timeout: 120000,
})
const rows = [...log.matchAll(/^reader (\d+) \| (.+)$/gm)]
assert.deepEqual(rows.map(x => x[2]), trace)
assert.equal(new Set(rows.map(x => x[1])).size, 1)
console.log('Cordis 4.2.1 and the minimal Rust host agree on the optional reader:', trace.join(' -> '))

// The same two lookups share the label, but the outer binding remains
// private to the original provider. Replacing a service affects future reads.
const app = new Context()
const label = Symbol('memory')
const caller = app.plugin(c => {
  const scoped = c.isolate('memory', label)
  scoped.provide('memory', { search: () => 'first' })
  scoped.set('memory', { search: () => 'private' })
  const feature = version => ({
    async run(command) {
      const local = c.isolate('memory', label)
      if (command === 'read') {
        assert.equal(local.isolate('memory').get('memory'), undefined)
        const outer = await c.get('memory')?.search('project') ?? 'absent'
        const inner = await local.get('memory').search('project')
        return [outer, inner, version].join('/')
      }
      if (command === 'forbidden') {
        assert.throws(() => c.set('memory', { search: () => 'invalid' }))
        return 'denied'
      }
      assert.equal(command, 'swap')
      local.set('memory', { search: () => 'second' })
      c.set('feature', feature(version + 1))
      return 'old-' + version
    },
  })
  c.provide('feature', feature(0))
  c.set('feature', feature(1))
})
await caller
const call = command => app.get('feature').run(command)
const expected = [await call('read'), await call('forbidden')]
const unplug = app.provide('memory', memory)
expected.push(await call('read'), await call('forbidden'), await call('swap'), await call('read'))
assert.equal(await app.get('memory').search('project'), 'AIOS')
await unplug()
expected.push(await call('read'))
await caller.dispose()
const snapshot = execFileSync('python3', ['-B', resolve(here, 'scopes.py'), '--reference'], {
  encoding: 'utf8', timeout: 120000,
})
const actual = JSON.parse(snapshot.match(/^observations (.+)$/m)[1])
assert.deepEqual(actual, expected)
console.log('Cordis 4.2.1 and the minimal Rust host agree on private bindings and value edits:', actual)
