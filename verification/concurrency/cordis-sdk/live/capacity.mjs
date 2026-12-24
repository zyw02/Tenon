// Hold *delivery* of the first eight Rust callback frames in the test
// transport. The real DSH provider, permits, queue, byte cap and service
// bindings are unchanged. This is a capacity check, never a latency sample.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { createRequire } from 'node:module'
import { resolve } from 'node:path'
import { createInterface } from 'node:readline'
import {
  ChannelError,
  createHost,
  decodeEnvelope,
  encodeEnvelope,
  routeLocalServices,
} from '../../../../sdk/cordis/index.mjs'

const require = createRequire(resolve(process.env.AIOS_DSH_ROOT, 'package.json'))
const { Context } = require('@deepseek-ai/cordis')
const { default: Skills } = require('@deepseek-ai/dsh-skill')
const { createScope } = require('@deepseek-ai/dsh-scope')
assert.equal(require('@deepseek-ai/cordis/package.json').version, '4.2.1')
assert.equal(require('@deepseek-ai/dsh-skill/package.json').version, '0.3.0-rc.4')
assert.equal(require('@deepseek-ai/dsh-scope/package.json').version, '0.3.0-rc.4')

const total = 2000,
  slots = 8,
  queue = 1024,
  refusal = total - slots - queue,
  replace = 16
const host = createHost({ Context })
const pending = new Map(),
  held = new Set(),
  cancelled = new Set()
const issued = [],
  scopes = [],
  barrier = Promise.withResolvers()
let route,
  failures = 0,
  notices = 0,
  callbacks = 0,
  sequence = 0,
  stats = ''
const child = spawn(process.argv[2], ['--strict-capacity'], { stdio: ['pipe', 'pipe', 'pipe'], timeout: 90000 })
const exit = new Promise((resolve, reject) => {
  child.once('error', reject)
  child.once('close', (code) => {
    for (const job of pending.values()) job.reject(new Error('transport closed'))
    resolve(code)
  })
})
child.stderr.on('data', (part) => {
  stats += part
})
const write = (f) => child.stdin.write(encodeEnvelope(f) + '\n')
function send(frame) {
  if (frame.kind === 'cancel') {
    write(frame)
    return
  }
  assert.equal(frame.key, 'aios.admission')
  assert(!pending.has(frame.requestId))
  const job = { ...Promise.withResolvers(), index: sequence++ }
  pending.set(frame.requestId, job)
  write(frame)
  return job.promise
}
const lookup = (i) => route.ctx.skills.get('same-key', { scope: scopes[i], signal: issued[i].signal })
let replacement
createInterface({ input: child.stdout }).on('line', (line) => {
  const frame = decodeEnvelope(line)
  if (frame.kind === 'request') {
    const id = frame.parentRequestId
    assert(pending.has(id))
    assert(!held.has(id))
    ++callbacks
    if (callbacks <= slots) held.add(id)
    barrier.promise.then(() => route.receive(frame)).then(write)
  } else {
    assert.equal(frame.kind, 'response')
    const job = pending.get(frame.requestId)
    assert(job)
    pending.delete(frame.requestId)
    if (frame.status === 'error') {
      assert.equal(frame.error.started, false)
      assert.equal(frame.error.stage, 'queue')
      if (frame.error.code === 'queue_full') ++failures
      else {
        assert.equal(frame.error.code, 'cancelled')
        assert(cancelled.has(job.index))
        if (++notices === replace) {
          // Fill the released queue positions before releasing the first wave.
          replacement = Promise.all(Array.from({ length: replace }, (_, i) => lookup(total + i)))
          barrier.resolve()
        }
      }
    }
    job.resolve(frame)
  }
  if (held.size === slots && failures === refusal && !cancelled.size) {
    assert.equal(pending.size, slots + queue)
    for (const [id, job] of pending) {
      if (held.has(id)) continue
      cancelled.add(job.index)
      issued[job.index].abort()
      if (cancelled.size === replace) break
    }
  }
})

try {
  await host.activate(Skills, {})
  for (let i = 0; i < total + replace + 1; i++) {
    const key = {}
    scopes.push(key)
    issued.push(new AbortController())
    const mount = await createScope(host.ctx, key).ctx.plugin({
      inject: ['skills'],
      apply(c) {
        c.skills.register({
          name: 'same-key',
          content: 'value-' + i,
          description: 'scope test',
          source: 'runtime',
        })
      },
    })
    assert.equal(mount.state, 2)
  }
  route = await routeLocalServices(host.ctx, {
    local: { source: 'dsh', scopeId: 'app', revision: 1 },
    peer: { source: 'kernel', scopeId: 'app', revision: 1 },
    inject: [{ key: 'skills', version: '1.0', methods: ['list', 'snapshot', 'get'] }],
    send,
  })
  const batch = await Promise.allSettled(Array.from({ length: total }, (_, i) => lookup(i)))
  let completed = 0
  for (const [i, r] of batch.entries()) {
    if (r.status === 'fulfilled') {
      assert.equal(r.value.content, 'value-' + i)
      ++completed
    } else {
      assert(r.reason instanceof ChannelError)
      assert.equal(r.reason.failure.code, cancelled.has(i) ? 'cancelled' : 'queue_full')
    }
  }
  assert.equal(completed, slots + queue - replace)
  assert.equal(failures, refusal)
  assert.equal(notices, replace)
  const extra = await replacement
  assert.equal(extra.length, replace)
  for (const [i, answer] of extra.entries()) assert.equal(answer.content, 'value-' + (total + i))
  assert.equal((await lookup(total + replace)).content, 'value-' + (total + replace))
  assert.equal(callbacks, slots + queue + 1)
  assert.equal(pending.size, 0)
  await route.close()
  child.stdin.end()
  assert.equal(await exit, 0, stats)
  const load = JSON.parse(stats)
  assert.deepEqual(
    [load.peak, load.peakQueued, load.admitted, load.rejected, load.cancelled],
    [slots, queue, callbacks, refusal, replace]
  )
  assert.equal(load.expired + load.running + load.queued + load.queuedBytes, 0)
  console.log(
    JSON.stringify({
      offered: total,
      completed,
      rejected: failures,
      cancelled: notices,
      replacements: extra.length,
      recovery: true,
      load,
    })
  )
} finally {
  if (child.exitCode === null && !child.killed) child.kill()
  await route?.close()
  await host.close()
}
