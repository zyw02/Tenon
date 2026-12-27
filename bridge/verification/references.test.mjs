import test from 'node:test'
import assert from 'node:assert/strict'
import { ReferenceCleanupError, references } from '../cordis/references.mjs'

test('lost claim and failed cleanup keep a way to release just that child', async () => {
  const parent = { grant: 'original' }
  const child = { grant: 'reserved' }
  const released = []
  const failure = new Error('lost claim response')
  const operations = {
    async reserve(handle) { assert.equal(handle, parent); return child },
    async claim(handle) { assert.equal(handle, child); throw failure },
    async release(handle) {
      released.push(handle)
      if (released.length === 1) throw new Error('link delayed')
    },
  }
  const item = references(operations).object(parent)
  const error = await item.retain().catch(e => e)
  assert.ok(error instanceof ReferenceCleanupError)
  assert.equal(error.errors[0], failure)
  assert.equal(JSON.stringify(error).includes('reserved'), false)
  await error.release()
  assert.deepEqual(released, [child, child])
  await item.release()
  assert.equal(released[2], parent)
})

test('missing reservation reply never attempts to claim or release the parent', async () => {
  const failure = new Error('lost first reply')
  const operations = {
    async reserve() { throw failure },
    async claim() { assert.fail('no child') },
    async release() { assert.fail('no child') },
  }
  await assert.rejects(references(operations).callback({ grant: 'parent' }).retain(), failure)
})
