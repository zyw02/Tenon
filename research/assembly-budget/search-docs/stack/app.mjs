// In-process Cordis registration. The search function is compiled from worker.ts.
import { Context } from '@deepseek-ai/cordis'
import { createInterface } from 'node:readline'
import { search } from './search.mjs'

const context = new Context()
const plugin = context.plugin(ctx => {
  ctx.provide('searchDocs', { search })
})
await plugin
const tool = context.get('searchDocs')
if (!tool) throw new Error('search_docs registration failed')
const lines = createInterface({ input: process.stdin, terminal: false })
for await (const line of lines) {
  const { text } = JSON.parse(line)
  process.stdout.write(JSON.stringify(tool.search(text)) + '\n')
}
await plugin.dispose()
if (context.get('searchDocs') !== undefined) throw new Error('search_docs still registered')
