// Run with a path to the compiled cordis_bridge example.
import { spawn } from 'node:child_process'
import { createInterface } from 'node:readline'
import assert from 'node:assert/strict'
import { createHost, bindChannel, encodeEnvelope, decodeEnvelope, currentCall } from '../index.mjs'

const exe = process.argv[2]
if (!exe) throw new Error('pass the path to the cordis_bridge binary')
const child = spawn(exe, [], { stdio: ['pipe', 'pipe', 'inherit'], timeout: 15000 })
const exited = new Promise((resolve, reject) => {
  child.once('error', reject)
  child.once('close', (code, signal) => resolve({ code, signal }))
})
const incoming = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
const host = createHost()
const trace = []
let channel
try {
  await host.activate((ctx) => {
    ctx.provide('memory', {
      search(query) {
        assert(currentCall()?.requestId)
        trace.push('TS memory.search')
        return 'memory:' + query
      },
    })
  })
  const grant = JSON.parse((await incoming.next()).value)
  assert.deepEqual(grant, { key: 'lookup', version: '1.0', methods: ['run'], arity: { run: 1 } })
  channel = bindChannel(host.ctx, {
    local: { source: 'cordis', scopeId: 'app', revision: 2 },
    peer: { source: 'rust', scopeId: 'app', revision: 1 },
    inject: [grant],
    provide: [{ key: 'memory', version: '1.0', methods: ['search'] }],
    async send(request) {
      child.stdin.write(encodeEnvelope(request) + '\n')
      for (;;) {
        const { value, done } = await incoming.next()
        assert(!done, 'Rust bridge closed before completing the request')
        const frame = decodeEnvelope(value)
        if (frame.kind === 'response') return frame
        assert.equal(frame.kind, 'request')
        assert.equal(frame.parentRequestId, request.requestId)
        assert.notEqual(frame.requestId, request.requestId)
        trace.push('Rust lookup.run')
        child.stdin.write(encodeEnvelope(await channel.receive(frame)) + '\n')
      }
    },
  })
  await host.activate({
    inject: ['lookup'],
    apply(ctx) {
      ctx.provide('entry', {
        run(text) {
          trace.push('TS entry')
          return ctx.lookup.run(text)
        },
      })
    },
  })
  const result = await host.ctx.entry.run('AIOS')
  assert.equal(result, 'lookup(memory:AIOS)')
  assert.deepEqual(trace, ['TS entry', 'Rust lookup.run', 'TS memory.search'])
  child.stdin.end()
  assert.deepEqual(await exited, { code: 0, signal: null })
  console.log(JSON.stringify({ trace, result }, null, 2))
} finally {
  if (child.exitCode === null && !child.killed) child.kill()
  await channel?.close()
  await host.close()
}
