// A Cordis consumer and a Rust or Cordis provider, using the same kernel.
// There is no client-side throttle. Replies may arrive in any order.
import { createHostWith } from '../host.mjs'
import { createRequire } from 'node:module'
import { resolve } from 'node:path'
import { spawn } from 'node:child_process'
import { createInterface } from 'node:readline'
import assert from 'node:assert/strict'
import {
  createHost,
  bindChannel,
  routeServices,
  routeLocalServices,
  encodeEnvelope,
  decodeEnvelope,
  ChannelError,
} from '../index.mjs'

const exe = process.argv[2]
if (!exe) throw new Error('pass the path to the cordis_load binary')

const dsh = process.argv[3] ? createRequire(resolve(process.argv[3], 'package.json')) : null
const inputs = Array.from({ length: 1000 }, (_, i) => 'query-' + i)
async function burst(mode, expected, provider) {
  const official = provider.startsWith('dsh')
  const delegated = provider.endsWith('-delegated')
  const native = delegated || provider.endsWith('-local')
  const opening = delegated ? Promise.withResolvers() : null
  const withdrawn = new AbortController()
  const opaque = { identity: Symbol('session') }
  opaque.self = opaque
  const host = official ? createHostWith(dsh('@deepseek-ai/cordis').Context) : createHost()
  const store = provider !== 'rust' ? host : null
  const child = spawn(exe, [mode, delegated ? 'delegated' : native ? 'local' : store ? 'js' : 'rust'], {
    stdio: ['pipe', 'pipe', 'inherit'],
    timeout: 30000,
  })
  const slots = mode === 'burst' ? 8 : 4
  const firstWave = Promise.withResolvers()
  let executing = 0,
    peak = 0,
    received = 0
  let service
  const pending = new Map()
  const reader = createInterface({ input: child.stdout })
  function fail(error) {
    opening?.reject(error)
    withdrawn.abort()
    for (const { reject } of pending.values()) reject(error)
    pending.clear()
  }
  child.stdin.on('error', fail)
  child.once('error', fail)
  const exited = new Promise((resolve) =>
    child.once('close', (code, signal) => {
      fail(new Error('peer closed before completing requests'))
      resolve({ code, signal })
    })
  )
  reader.on('line', (line) => {
    if (delegated) {
      const message = JSON.parse(line)
      assert.equal(message.kind, 'local-grant')
      opening.resolve(message)
      return
    }
    const frame = decodeEnvelope(line)
    if (frame.kind === 'request') {
      assert(service)
      ++received
      if (native) {
        assert.equal(frame.key, 'aios.admission')
        assert(pending.has(frame.parentRequestId))
        assert(!line.includes('query-'))
      } else {
        // The JSON provider has a separate identity.
        assert.equal(frame.parentRequestId, undefined)
      }
      service
        .receive(frame)
        .then((reply) => child.stdin.write(encodeEnvelope(reply) + '\n'))
        .catch(fail)
      return
    }
    assert.equal(frame.kind, 'response')
    const job = pending.get(frame.requestId)
    assert(job, 'duplicate or unrelated response')
    pending.delete(frame.requestId)
    job.resolve(frame)
  })
  let channel
  try {
    if (store) {
      if (official) {
        assert.equal(dsh('@deepseek-ai/dsh-skill/package.json').version, '0.3.0-rc.4')
        const { default: SkillRegistry } = dsh('@deepseek-ai/dsh-skill')
        await store.activate(SkillRegistry, {})
        await store.activate({
          inject: ['skills'],
          apply(ctx) {
            for (const name of [...inputs, 'probe']) {
              ctx.skills.register({
                name,
                content: name,
                description: 'local lookup ' + name,
                source: 'runtime',
              })
            }
          },
        })
      } else
        await store.activate((ctx) => {
          ctx.provide('skills', {
            async get(query, options) {
              if (native) assert.equal(options.scope, opaque)
              peak = Math.max(peak, ++executing)
              if (executing === slots) firstWave.resolve()
              try {
                // Delay the first wave only, so we can verify actual overlap.
                await firstWave.promise
                return { name: query, content: query }
              } finally {
                executing--
              }
            },
          })
        })
      if (!native)
        service = bindChannel(store.ctx, {
          local: { source: 'js-store', scopeId: 'app', revision: 3 },
          peer: { source: 'rust', scopeId: 'app', revision: 1 },
          provide: [{ key: 'skills', version: '1.0', methods: ['get'] }],
        })
    }
    channel = await (native ? routeLocalServices : routeServices)(host.ctx, {
      local: { source: 'cordis', scopeId: 'app', revision: 2 },
      peer: { source: 'rust', scopeId: 'app', revision: 1 },
      ...(delegated
        ? {
            grant: await opening.promise,
            signal: withdrawn.signal,
            release(receipt) {
              child.stdin.write(JSON.stringify(receipt) + '\n')
            },
          }
        : {
            inject: [{ key: 'skills', version: '1.0', methods: ['get'] }],
            send(request) {
              const job = Promise.withResolvers()
              assert(!pending.has(request.requestId))
              pending.set(request.requestId, job)
              child.stdin.write(encodeEnvelope(request) + '\n')
              return job.promise
            },
          }),
    })
    if (native) service = channel
    await channel.ctx.plugin({
      inject: ['skills'],
      apply(ctx) {
        ctx.provide('entry', {
          run(...args) {
            return ctx.skills.get(...args)
          },
        })
      },
    })
    const lookup = native
      ? (query) => host.ctx.entry.run(query, { scope: opaque })
      : (query) => host.ctx.entry.run(query)
    const wave = inputs.map(lookup)
    if (delegated) {
      const state = channel.load()
      assert.equal(state.running, slots)
      assert.equal(state.queued, mode === 'burst' ? inputs.length - slots : 16)
      assert.equal(state.backpressured ?? 0, expected - slots - state.queued)
      assert.equal(state.rejected, inputs.length - expected)
    }
    const results = await Promise.allSettled(wave)
    let completed = 0
    for (const [i, result] of results.entries()) {
      if (result.status === 'fulfilled') {
        assert.equal(result.value.name, inputs[i])
        assert.equal(result.value.content, inputs[i])
        ++completed
      } else {
        assert(result.reason instanceof ChannelError)
        assert.equal(result.reason.failure.code, 'queue_full')
        assert.equal(result.reason.failure.started, false)
      }
    }
    assert.equal(completed, expected)
    assert.equal(pending.size, 0)
    if (store) {
      if (!official) assert.equal(peak, slots)
      assert.equal(delegated ? channel.load().settled : received, expected)
      assert.equal(executing, 0)
    }
    if (native && official) assert.equal(await lookup('missing'), undefined)
    else assert.equal((await lookup('probe')).content, 'probe')
    if (delegated) {
      await channel.close()
      const state = channel.load()
      assert.equal(state.running + state.queued + state.queuedBytes + (state.backpressured ?? 0), 0)
    }
    child.stdin.end()
    assert.deepEqual(await exited, { code: 0, signal: null })
    console.log(
      JSON.stringify({
        mode,
        provider,
        offered: inputs.length,
        completed,
        rejected: inputs.length - completed,
        providerPeak: store && !official ? peak : undefined,
        managed: delegated ? channel.load() : undefined,
        recovery: true,
      })
    )
  } finally {
    firstWave.resolve()
    if (child.exitCode === null && !child.killed) child.kill()
    reader.close()
    await channel?.close()
    await service?.close()
    await host.close()
  }
}
for (const provider of dsh
  ? ['rust', 'js', 'dsh', 'js-local', 'dsh-local', 'js-delegated', 'dsh-delegated']
  : ['rust', 'js', 'js-local', 'js-delegated']) {
  await burst('burst', 1000, provider)
  await burst('overload', inputs.length, provider)
  await burst('strict', 20, provider)
}
