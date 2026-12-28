import test from 'node:test'
import assert from 'node:assert/strict'
import { ReferenceCleanupError, references } from '../cordis/references.mjs'

const token = byte => Array(16).fill(byte)
const handle = grant => ({ identity: token(1), grant: token(grant) })

test('an invalid reservation is never claimed or released', async () => {
  const parent = handle(2)
  const calls = []
  for (const reply of [
    parent, handle(2), { ...handle(3), identity: token(4) },
    null, { grant: token(3) }, { ...handle(3), extra: true },
    { ...handle(3), identity: [1] }, { ...handle(3), grant: Array(16) },
    ...[-1, 256, 0.5, '3'].map(value => ({ ...handle(3), grant: token(value) })),
  ]) {
    const item = references({
      async reserve() { return reply },
      async claim(h) { calls.push(['claim', h]) },
      async release(h) { calls.push(['release', h]) },
    }).object(parent)
    await assert.rejects(item.retain(), /invalid reference/)
    assert.deepEqual(calls, [])
  }
})

test('lost claim and failed cleanup keep a way to release just that child', async () => {
  const parent = handle(2)
  const child = handle(3)
  const released = []
  const failure = new Error('lost claim response')
  const operations = {
    async reserve(handle) { assert.deepEqual(handle, parent); return child },
    async claim(receipt) {
      assert.deepEqual(receipt, child)
      child.grant.fill(2)
      throw failure
    },
    async release(handle) {
      released.push(handle)
      if (released.length === 1) throw new Error('link delayed')
    },
  }
  const item = references(operations).object(parent)
  const error = await item.retain().catch(e => e)
  assert.ok(error instanceof ReferenceCleanupError)
  assert.equal(error.errors[0], failure)
  assert.equal(JSON.stringify(error).includes(JSON.stringify(token(3))), false)
  await error.release()
  assert.deepEqual(released, [handle(3), handle(3)])
  await item.release()
  assert.deepEqual(released[2], parent)
})

test('missing reservation reply never attempts to claim or release the parent', async () => {
  const failure = new Error('lost first reply')
  const operations = {
    async reserve() { throw failure },
    async claim() { assert.fail('no child') },
    async release() { assert.fail('no child') },
  }
  await assert.rejects(references(operations).callback(handle(2)).retain(), failure)
})
