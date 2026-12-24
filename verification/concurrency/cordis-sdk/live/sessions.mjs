// A real DSH loop, agent and session for every input. The only substitute is
// the deterministic model. Both the consumer and provider are official plugins.
import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import { resolve } from 'node:path'
import { spawn } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { createInterface } from 'node:readline'
import { performance } from 'node:perf_hooks'
import {
  createHost,
  routeLocalServices,
  decodeEnvelope,
  encodeEnvelope,
} from '../../../../sdk/cordis/index.mjs'
const root = process.env.AIOS_DSH_ROOT
assert(root, 'use a full DSH 0.3.0-rc.4 fixture')
const require = createRequire(resolve(root, 'package.json'))
function load(name) {
  const id = '@deepseek-ai/dsh-' + name
  assert.equal(require(id + '/package.json').version, '0.3.0-rc.4')
  return require(id)
}
const { Context } = require('@deepseek-ai/cordis')
assert.equal(require('@deepseek-ai/cordis/package.json').version, '4.2.1')
const { LlmAdapter, createUserMessage } = load('llm')
const { mountAgentLoopTestDependencies, mountAgentLoopTestHarness } = load('agent-loop-testkit')
const { createScope } = load('scope')
const [{ default: Skills }, ToolSkill] = [load('skill'), load('tool-skill')]
const automatic = process.argv.includes('--auto')
if (automatic) process.argv.splice(process.argv.indexOf('--auto'), 1)
const serviceOnly = process.argv.at(-1) === '--service'
if (serviceOnly) process.argv.pop()
const count = Number(process.argv[2] ?? 1000)
assert(Number.isInteger(count) && count > 0 && count <= 1000)
const exe = process.argv[3]
const direct = exe === 'direct' || exe === 'direct-index'
assert(exe, 'pass the compiled Rust fixture or direct')
assert(!direct || !automatic, '--auto needs a managed endpoint')
assert(['kernel', 'local', 'indexed', 'wire-index'].includes(process.argv[4] ?? 'kernel'))
assert(!direct || process.argv[4] === undefined)
const indexed = exe === 'direct-index' || ['indexed', 'wire-index'].includes(process.argv[4])
const ctx = indexed
  ? createHost({ Context, scopedEvents: { scope: load('scope'), topics: ['session/event'] } }).ctx
  : new Context()
const agents = [],
  flows = new Map(),
  seen = new Set(),
  steps = new Uint8Array(count)
const body = (i) => 'scope-value-' + i.toString().padStart(6, '0') + '-end'
const text = (value) => ({ type: 'text', text: value })
const skill = 'same-key'
const delegated = !direct && ['local', 'indexed'].includes(process.argv[4])
const opener = delegated ? Promise.withResolvers() : null
const stopped = new AbortController()
let control = 0
const child = direct
  ? null
  : spawn(exe, [...(delegated ? ['--local'] : []), ...(automatic ? ['--auto'] : [])], {
      stdio: ['pipe', 'pipe', 'pipe'],
      timeout: 90000,
    })
let driver,
  metrics = '',
  route,
  requests = 0,
  callbacks = 0
const transportCalls = new Set()
function fail(error) {
  opener?.reject(error)
  stopped.abort()
  for (const { reject } of flows.values()) reject(error)
  flows.clear()
}
function write(frame) {
  child.stdin.write(encodeEnvelope(frame) + '\n')
}
async function send(frame) {
  if (frame.kind === 'cancel') {
    write(frame)
    return
  }
  assert.equal(frame.key, 'aios.admission')
  assert.equal(frame.method, 'run')
  assert.equal(typeof frame.payload, 'string')
  assert(!transportCalls.has(frame.requestId))
  transportCalls.add(frame.requestId)
  requests++
  const slot = Promise.withResolvers()
  flows.set(frame.requestId, slot)
  write(frame)
  return slot.promise
}
if (child) {
  child.stderr.setEncoding('utf8')
  child.stderr.on('data', (part) => {
    metrics += part
  })
  child.stdin.on('error', fail)
  driver = new Promise((resolve, reject) => {
    child.once('error', reject)
    child.once('close', (code) => {
      if (flows.size || delegated) fail(new Error('disconnected: ' + metrics.slice(-512)))
      resolve(code)
    })
  })
  createInterface({ input: child.stdout }).on('line', (line) => {
    if (delegated) {
      const frame = JSON.parse(line)
      if (++control === 1) {
        assert.equal(frame.kind, 'local-grant')
        opener.resolve(frame)
      } else {
        assert.equal(frame.kind, 'local-revoke')
        stopped.abort()
      }
      return
    }
    const frame = decodeEnvelope(line)
    if (frame.kind === 'response') {
      const request = flows.get(frame.requestId)
      assert(request)
      flows.delete(frame.requestId)
      request.resolve(frame)
    } else if (frame.kind === 'cancel') {
      route.receive(frame).catch(fail)
    } else {
      assert.equal(frame.kind, 'request')
      assert(flows.has(frame.parentRequestId))
      assert(!seen.has(frame.parentRequestId))
      seen.add(frame.parentRequestId)
      callbacks++
      route.receive(frame).then(write).catch(fail)
    }
  })
}

async function registerSkill(agent, i) {
  const scope = createScope(ctx, agent)
  const registration = await scope.ctx.plugin({
    inject: ['skills'],
    apply(c) {
      c.skills.register({ name: skill, description: 'scope test', content: body(i), source: 'runtime' })
    },
  })
  assert.equal(registration.state, 2)
}

// Isolate the actual DSH Skills provider and both real channel endpoints.
// No Agent Loop or model in this diagnostic. Four sequential reads per
// caller, all callers released together, same key with distinct scope data.
async function services() {
  const inputs = []
  for (let i = 0; i < count; i++) {
    const scope = {}
    await registerSkill(scope, i)
    inputs.push({ scope, signal: new AbortController().signal })
  }
  let call
  const consumer = await (route?.ctx ?? ctx).plugin({
    inject: ['skills'],
    apply(c) {
      call = async (o) => [
        await c.skills.snapshot(o),
        await c.skills.list(o),
        await c.skills.get(skill, o),
        await c.skills.snapshot(o),
      ]
    },
  })
  assert.equal(consumer.state, 2)
  const cpu = process.cpuUsage()
  const before = performance.now()
  const answers = await Promise.all(inputs.map(async (o) => [await call(o), performance.now() - before]))
  const elapsed = process.cpuUsage(cpu)
  const memory = peaks()
  for (const [i, [[a, b, c, d]]] of answers.entries()) {
    assert.equal(a.skills.length, 1)
    assert.equal(a.skills[0].name, skill)
    assert.deepEqual(a.skills, b)
    assert.equal(c.content, body(i))
    assert.deepEqual(a, d)
  }
  return { latency: answers.map((r) => r[1]), elapsed, memory }
}
function peaks() {
  // On Linux getrusage can retain the launching process's high-water mark.
  // VmHWM is specific to this exec and uses the same units as the bridge.
  const nodePeakKiB =
    process.platform === 'linux'
      ? Number(readFileSync('/proc/self/status', 'utf8').match(/^VmHWM:\s+(\d+)\s+kB/m)[1])
      : process.resourceUsage().maxRSS
  let bridgePeakKiB = null
  if (child && process.platform === 'linux') {
    const status = readFileSync('/proc/' + child.pid + '/status', 'utf8')
    bridgePeakKiB = Number(status.match(/^VmHWM:\s+(\d+)\s+kB/m)?.[1]) || null
  }
  return { nodePeakKiB, bridgePeakKiB }
}
async function sessions() {
  const consumer = await (route?.ctx ?? ctx).plugin(ToolSkill, {})
  assert.equal(consumer.state, 2)
  assert.deepEqual(
    ctx.tools.getAll().map((t) => t.name),
    ['skill']
  )
  ctx.llm.registerAdapter(
    ['fixture'],
    new (class extends LlmAdapter {
      async *stream({ messages, tools }) {
        const user = messages.find((m) => m.role === 'user' && m.source?.kind === 'user')
        const id = Number(user?.content?.[0]?.text)
        assert(Number.isSafeInteger(id) && id >= 0 && id < count)
        const reply = messages.filter((m) => m.role === 'tool')
        const step = ++steps[id]
        if (step === 1) {
          assert.equal(reply.length, 0)
          assert(tools?.some((t) => t.name === 'skill'))
          const block = {
            type: 'tool-call',
            id: 'call-' + id,
            name: 'skill',
            arguments: JSON.stringify({ name: skill }),
          }
          yield { type: 'block-start', index: 0, blockType: block.type }
          yield {
            type: 'tool-call-delta',
            index: 0,
            id: block.id,
            name: block.name,
            argumentsDelta: block.arguments,
          }
          yield { type: 'block-end', index: 0, block }
          yield { type: 'finish', reason: { kind: 'tool-calls' } }
          return
        }
        assert.equal(step, 2)
        assert.equal(reply.length, 1)
        assert.equal(reply[0].toolCallId, 'call-' + id)
        const payload = reply[0].content.map((item) => item.text).join('')
        const match = payload.match(/scope-value-[0-9]+-end/g)
        assert.deepEqual(match, [body(id)], payload.slice(0, 200))
        const answer = match[0]
        yield { type: 'block-start', index: 0, blockType: 'text' }
        yield { type: 'text-delta', index: 0, text: answer }
        yield { type: 'block-end', index: 0, block: text(answer) }
        yield { type: 'finish', reason: { kind: 'stop' } }
      }
    })()
  )
  const harness = await mountAgentLoopTestHarness(ctx)
  for (let i = 0; i < count; i++) {
    const agent = await harness.create('dsh-' + i, { provider: 'fixture', model: 'fixed' })
    await registerSkill(agent, i)
    agents.push(agent)
  }
  const cpu = process.cpuUsage()
  const before = performance.now()
  const latency = await Promise.all(
    agents.map(async (agent, i) => {
      agent.followup(createUserMessage({ content: [text(String(i))], source: { kind: 'user' } }))
      await agent.whenIdle()
      return performance.now() - before
    })
  )
  // Keep verification work out of the later sessions' latency.
  const elapsed = process.cpuUsage(cpu)
  const memory = peaks()
  for (const [i, agent] of agents.entries()) {
    const events = agent.session.snapshotEvents()
    const last = events.at(-1)
    assert.equal(
      last?.data?.reason?.kind,
      'completed',
      'session ' + i + ': ' + JSON.stringify(last).slice(0, 420)
    )
    assert.equal(agent.session.id, 'dsh-' + i)
    assert.equal(steps[i], 2)
    assert.equal(agent.session.deriveMessages().at(-1)?.content?.[0]?.text, body(i))
    for (const [type, n] of [
      ['step/end', 2],
      ['tool/call', 1],
      ['tool/result', 1],
      ['turn/end', 1],
    ])
      assert.equal(events.filter((e) => e.type === type).length, n)
  }
  return { latency, elapsed, memory }
}
try {
  await mountAgentLoopTestDependencies(ctx, { workingDirectory: true })
  assert.equal((await ctx.plugin(Skills, {})).state, 2)
  if (!direct) {
    route = await routeLocalServices(ctx, {
      local: { source: 'dsh', scopeId: 'app', revision: 1 },
      peer: { source: 'kernel', scopeId: 'app', revision: 1 },
      ...(delegated
        ? {
            grant: await opener.promise,
            signal: stopped.signal,
            release(report) {
              control++
              child.stdin.write(JSON.stringify(report) + '\n')
            },
          }
        : {
            inject: [{ key: 'skills', version: '1.0', methods: ['list', 'snapshot', 'get'] }],
            send,
          }),
    })
  }
  const { latency, elapsed, memory } = await (serviceOnly ? services() : sessions())
  latency.sort((a, b) => a - b)
  let counters = null
  if (child) {
    assert.equal(flows.size, 0)
    assert.equal(requests, delegated ? 0 : 4 * count)
    assert.equal(requests, callbacks)
    if (delegated) {
      assert.equal(route.load().settled, 4 * count)
      await route.close()
      assert.equal(control, 2)
    }
    child.stdin.end()
    assert.equal(await driver, 0, metrics.slice(-512))
    counters = JSON.parse(metrics)
    assert.equal(counters.admitted, 4 * count)
    assert.equal(counters.rejected + counters.cancelled + counters.expired, 0)
    assert.equal(counters.running + counters.queued + counters.queuedBytes, 0)
    if (automatic) {
      assert(counters.base > 0 && counters.peak > 0)
      assert.equal(counters.peakQueued, 0)
      assert(Number.isSafeInteger(counters.peakBackpressured))
      if (delegated) assert(counters.peak <= counters.base)
    } else {
      assert(counters.peak <= 8)
    }
  }
  console.log(
    JSON.stringify({
      mode: direct ? exe : (process.argv[4] ?? 'kernel'),
      ...(automatic ? { auto: true } : {}),
      controlFrames: control + 4 * requests,
      nodeCPUms: (elapsed.user + elapsed.system) / 1000,
      completed: latency.length,
      ...(serviceOnly
        ? { callers: count, reads: 4 * count }
        : {
            sessions: count,
            toolCalls: count,
            steps: steps.reduce((a, b) => a + b, 0),
          }),
      requests,
      callbacks,
      counters,
      ...memory,
      p50: latency[Math.ceil(count * 0.5) - 1],
      p95: latency[Math.ceil(count * 0.95) - 1],
      p99: latency[Math.ceil(count * 0.99) - 1],
      last: latency.at(-1),
    })
  )
} finally {
  if (child && child.exitCode === null && !child.killed) child.kill()
  await route?.close()
  await ctx.fiber.dispose()
}
