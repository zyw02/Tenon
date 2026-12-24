// Independent upstream oracle. No patching of DSH internals. Only a fixture
// model and a price lookup tool are contributed through the documented ports.
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { resolve, join } from 'node:path'
import { pathToFileURL } from 'node:url'
import assert from 'node:assert/strict'
import { performance } from 'node:perf_hooks'
import { setTimeout as wait } from 'node:timers/promises'

const [files, n = '1', limit = '4', fanout = '10', mode = 'stock', delay = '0', subcalls = '10'] = process.argv.slice(2)
const numeric = [n, limit, fanout, delay, subcalls].map(Number)
const [sessions, window, parts, modelMs, maxParallelSubCalls] = numeric
assert(numeric.every(Number.isSafeInteger) && files && sessions > 0 && sessions <= 2000 && window > 0 && window <= 16)
assert(parts > 0 && parts <= 32 && modelMs >= 0 && maxParallelSubCalls >= 1)
assert(['stock','mixed'].includes(mode))
const root = resolve(files)
const price = mode === 'mixed'
const stock = JSON.parse(readFileSync(join(root, 'expected.json')))
const prices = JSON.parse(readFileSync(join(root, 'prices.json')))
assert(stock.length >= sessions && stock[0].length >= parts)
const source = readFileSync(new URL('../program.js', import.meta.url), 'utf8')
const require = process.env.DSH_PTC_ROOT
  ? createRequire(join(resolve(process.env.DSH_PTC_ROOT), 'package.json'))
  : createRequire(import.meta.url)
const load = key => import(pathToFileURL(require.resolve('@deepseek-ai/' + key)))
const { Context } = require('@deepseek-ai/cordis')
const { LlmAdapter, createUserMessage } = await load('dsh-llm')
const { defineTool } = await load('dsh-tools')
const modules = [
  'session-data-persisted', 'session-store', 'session-projection',
  'fs-local', 'working-directory', 'sandbox-policy', 'sandbox-local', 'subprocess-local',
  'ptc-runtime-node', 'agent', 'system-prompt', 'tools', 'llm',
  'tool-registry-ptc', 'tool-fs', 'tool-call-timeout-policy', 'agent-loop',
]
const settings = {
  'sandbox-policy': { mode: 'read-only', workspaceRoot: root },
  'ptc-runtime-node': { executionMode: 'vm-script', scriptPersistence: false, disableNodeApi: true },
  'tool-registry-ptc': { maxParallelSubCalls },
  'tool-fs': { read: true, write: false, readImage: false, edit: false, applyPatch: false },
}
const packages = Object.fromEntries(modules.map(k => [k, require('@deepseek-ai/dsh-' + k + '/package.json').version]))
assert(Object.values(packages).every(x => x === '0.3.0-rc.4'))
process.chdir(root)
const ctx = new Context()
const counts = { model: 0, run_code: 0, read: 0, price: 0 }
// The DSH reference launches a separate Node process for every program.
// Only bound that operation, not the number of submitted Agent sessions.
// This is a lab host setting, NOT a global limit built into DSH.
const waiting = []
let programs = 0, peakPrograms = 0, peakWaiting = 0, firstResult = Infinity, lastSubmit = 0
async function submitProgram(next) {
  if (programs >= window) {
    await new Promise(resolve => {
      waiting.push(resolve)
      peakWaiting = Math.max(peakWaiting, waiting.length)
    })
  } else {
    peakPrograms = Math.max(peakPrograms, ++programs)
  }
  try { return await next() } finally {
    if (waiting.length) waiting.shift()()
    else programs--
  }
}
let active = 0, peak = 0
const local = new Map()
let peakPerRun = 0
const text = text => ({ type: 'text', text })

class Replay extends LlmAdapter {
  async *stream(request) {
    counts.model++
    if (modelMs) await wait(modelMs)
    const first = request.messages.find(m => m.role === 'user' && m.content[0]?.text?.startsWith('stock:'))
    const ticket = Number(first.content[0].text.slice(6))
    const answer = request.messages.find(m => m.role === 'tool')
    const index = 0
    if (!answer) {
      const code = source.replace('__TASK__', JSON.stringify({ ticket, parts, price }))
      const block = { type: 'tool-call', id: 'ptc-' + ticket, name: 'run_code', arguments: JSON.stringify({ code, description: 'Check stock at all locations' }) }
      yield { type: 'block-start', index, blockType: block.type }
      yield { type: 'tool-call-delta', index, id: block.id, name: block.name, argumentsDelta: block.arguments }
      yield { type: 'block-end', index, block }
      yield { type: 'finish', reason: { kind: 'tool-calls' } }
      return
    }
    const value = answer.content.map(c => c.text).join('').trim()
    assert.equal(answer.toolCallId, 'ptc-' + ticket)
    if (!value.startsWith('{')) throw Error('run_code failed: ' + value.slice(0, 1024))
    yield { type: 'block-start', index, blockType: 'text' }
    yield { type: 'text-delta', index, text: value }
    yield { type: 'block-end', index, block: text(value) }
    yield { type: 'finish', reason: { kind: 'stop' } }
  }
}

async function attach(plugin, config, name) {
  const fiber = await ctx.plugin(plugin, config)
  assert.equal(fiber.state, 2, 'inactive ' + name)
}
async function start() {
  for (const name of modules) {
    const m = await load('dsh-' + name)
    await attach(m.default ?? m, settings[name], name)
  }
  await attach({
    inject: ['llm', 'tools'],
    apply(c) {
      c.llm.registerAdapter(['fixture'], new Replay())
      if (price) c.tools.register(defineTool({
        name: 'price', description: 'Read unit price in cents.',
        parameters: { sku: { type: 'number', required: true } },
        output: { schema: { type: 'object', additionalProperties: false, properties: { cents: { type: 'integer', required: true } } },
          render: (_, v) => [text(JSON.stringify(v))] },
        isConcurrencySafe: () => true,
        async execute({ sku }) { return { cents: prices[sku] } },
      }))
      c.on('tools/execute', async (exec, next) => {
        assert(Object.hasOwn(counts, exec.name))
        counts[exec.name]++
        if (exec.name === 'run_code') return submitProgram(next)
        if (exec.name !== 'read') return next()
        const id = exec.agent.session.id
        peak = Math.max(peak, ++active)
        const live = (local.get(id) ?? 0) + 1
        local.set(id, live)
        peakPerRun = Math.max(peakPerRun, live)
        try { return await next() } finally {
          active--
          const rest = local.get(id) - 1
          if (!rest) local.delete(id)
          else local.set(id, rest)
        }
      })
    },
  }, undefined, 'fixture')
}

async function prepare(ticket) {
  const handle = await ctx.agents.create({
    sessionId: 'stock-' + ticket, agentOptions: { provider: 'fixture', model: 'stock' },
  })
  return { handle, ticket }
}
async function run({handle, ticket}, begin) {
  try {
    const { agent } = handle
    const startMs = performance.now() - begin
    agent.followup(createUserMessage({ content: [text('stock:' + ticket)], source: { kind: 'user' } }))
    lastSubmit = performance.now() - begin
    await agent.whenIdle()
    const events = agent.session.snapshotEvents()
    const ends = events.filter(e => e.type === 'turn/end')
    if (ends.length !== 1 || ends[0].data.reason.kind !== 'completed') {
      throw Error('upstream turn failed: ' + JSON.stringify(ends.at(-1)?.data.reason).slice(0, 1200))
    }
    const last = agent.session.deriveMessages().at(-1)
    assert.equal(last.role, 'assistant')
    const endMs = performance.now() - begin
    firstResult = Math.min(firstResult, endMs)
    const got = JSON.parse(last.content[0].text)
    const amounts = stock[ticket].slice(0, parts)
    const total = amounts.reduce((x,y) => x+y, 0)
    assert.deepEqual(got, { ticket, amounts, total, unit_price: price ? prices[ticket] : null,
        value: price ? total * prices[ticket] : null })
    return { answer: got, startMs, endMs }
  } finally {
    await handle.dispose()
  }
}

try {
  await start()
  const tasks = []
  for (let i = 0; i < sessions; i++) tasks.push(await prepare(i))
  const begin = performance.now()
  const replies = await Promise.allSettled(tasks.map(task => run(task, begin)))
  const failure = replies.find(r => r.status === 'rejected')?.reason
  if (failure) throw failure
  const records = replies.map(r => r.value)
  assert(lastSubmit <= firstResult)
  assert(!programs && !waiting.length && peakPrograms <= window)
  assert.equal(active, 0)
  assert.equal(local.size, 0)
  assert.equal(records.length, sessions)
  assert.deepEqual(counts, { model: sessions * 2, run_code: sessions, read: sessions * parts, price: price ? sessions : 0 })
  assert(peakPerRun <= maxParallelSubCalls && peakPerRun > 0)
  console.log(JSON.stringify({ sessions, window, parts, mode, modelMs, maxParallelSubCalls,
    packages, counts, peak, peakPerRun, peakPrograms, peakWaiting, firstResult, lastSubmit, records }))
} finally {
  await ctx.fiber.dispose()
}
