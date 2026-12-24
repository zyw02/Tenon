// Give one official DSH tool a text-only AIOS port. The DSH code is imported unmodified.
import { Context } from '@deepseek-ai/cordis'
import { createInterface } from 'node:readline'
import { realpathSync } from 'node:fs'
import { resolve } from 'node:path'

const [, , name, rawConfig] = process.argv
const paths = JSON.parse(rawConfig)
process.chdir(paths.docs)
const ctx = new Context()
const mounted = []
async function mount(pkg, options = {}) {
  const entry = await import('@deepseek-ai/dsh-' + pkg)
  const fiber = ctx.plugin(entry.default ?? entry, options)
  await fiber
  mounted.push(fiber)
  return entry
}
for (const pkg of ['system-prompt', 'tools', 'fs-local', 'session-projection', 'working-directory']) {
  await mount(pkg)
}
if (name === 'read') {
  await mount('tool-fs', {readImage: false, write: false, edit: false, applyPatch: false})
} else if (name === 'grep') {
  await mount('subprocess-local')
  const search = await mount('tool-fs-search', {sampleOverCapGlobResults: false})
  if (realpathSync(await search.resolveRgPath()) !== realpathSync(paths.rg)) {
    throw new Error('unexpected ripgrep executable')
  }
} else if (name === 'skill') {
  await mount('agent')
  await mount('skill')
  await mount('skill-office', { assetRoot: paths.assets })
  await mount('tool-skill')
} else {
  throw new Error('unknown tool')
}
const tool = ctx.tools.get(name)
if (!tool || tool.name !== name || typeof tool.execute !== 'function') throw new Error('missing official tool')
const schema = { type: 'object', properties: {text: {type: 'string'}}, required: ['text'], additionalProperties: false }

function validate(args) {
  if (name === 'read') {
    if (!paths.files.includes(args.file_path)) throw new Error('outside fixture')
  } else if (name === 'grep') {
    if (args.path !== '.' || args.include !== '*.md') throw new Error('outside fixture')
  } else if (args.name !== 'office') {
    throw new Error('unknown skill')
  }
}

async function dispatch({method, args}) {
  if (method === 'describe') return ['tool']
  if (method === 'tool.list') return [{name, description: 'Process a text input', input_schema: schema}]
  if (method === 'shutdown') return null
  if (method !== 'tool.execute' || args.name !== name) throw new Error('unsupported')
  const input = JSON.parse(args.arguments.text)
  validate(input)
  const exec = {signal: new AbortController().signal, name, callId: args.id}
  const begin = process.hrtime.bigint()
  const value = await tool.execute(input, exec)
  const ns = Number(process.hrtime.bigint() - begin)
  if (name === 'skill' && value.resourceBase.path !== resolve(paths.assets, 'office')) throw new Error('wrong provider')
  return {failed: false, data: JSON.stringify([ns, value])}
}

const lines = createInterface({input: process.stdin, terminal: false})
for await (const line of lines) {
  const f = JSON.parse(line)
  const response = {v: 1, id: f.id}
  try { response.value = await dispatch(f) }
  catch (error) { response.error = String(error); console.error(error) }
  process.stdout.write(JSON.stringify(response) + '\n')
  if (f.method === 'shutdown') break
}
for (const fiber of mounted.reverse()) await fiber.dispose()
if (ctx.get('tools') !== undefined) throw new Error('tool service not released')
