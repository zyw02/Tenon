// One AIOS worker publishes all three tool implementations through one catalog.
import { createInterface } from 'node:readline'
import { tools } from './plugins.mjs'

const specs = Array.from(tools.keys(), name => ({
  name, description: 'Process a text input',
  input_schema: { type: 'object', properties: { text: { type: 'string' } },
    required: ['text'], additionalProperties: false },
}))

function dispatch({ method, args }) {
  switch (method) {
    case 'describe': return ['tool']
    case 'tool.list': return specs
    case 'tool.execute': {
      const run = tools.get(args.name)
      if (!run || typeof args.arguments.text !== 'string') throw new Error('invalid request')
      return { failed: false, data: run(args.arguments.text) }
    }
    case 'shutdown': return null
    default: throw new Error('unsupported')
  }
}
const lines = createInterface({ input: process.stdin, terminal: false })
lines.on('line', line => {
  const frame = JSON.parse(line)
  const result = { v: 1, id: frame.id }
  try { result.value = dispatch(frame) } catch (error) { result.error = String(error) }
  process.stdout.write(JSON.stringify(result) + '\n')
  if (frame.method === 'shutdown') lines.close()
})
