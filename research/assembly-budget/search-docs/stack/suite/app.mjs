import { Context } from '@deepseek-ai/cordis'
import { createInterface } from 'node:readline'
import { tools } from './plugins.mjs'

const ctx = new Context()
const plugins = []
const services = new Map()
for (const [name, run] of tools) {
  const plugin = ctx.plugin(scope => { scope.provide(name, { run }) })
  await plugin
  plugins.push(plugin)
  const service = ctx.get(name)
  if (!service) throw new Error('plugin registration failed')
  services.set(name, service)
}
const lines = createInterface({ input: process.stdin, terminal: false })
for await (const line of lines) {
  const { name, text } = JSON.parse(line)
  process.stdout.write(JSON.stringify(services.get(name).run(text)) + '\n')
}
for (const plugin of plugins.reverse()) await plugin.dispose()
for (const name of tools.keys()) {
  if (ctx.get(name) !== undefined) throw new Error('service still registered')
}
