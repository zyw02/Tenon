import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { argv, stdin, stdout } from 'node:process'
import { createInterface } from 'node:readline'

const root = argv[2]
const files = readdirSync(root, { withFileTypes: true })
  .filter(f => f.isFile() && f.name.endsWith('.md'))
  .map(f => f.name).sort().map(name => ({ name, path: join(root, name) }))
if (!files.length) throw new Error('no documents')

function search(term: string): string {
  if (!term || /[\r\n]/.test(term)) throw new Error('expected a single nonempty search term')
  let output = ''
  for (const file of files) {
    const lines = readFileSync(file.path, 'utf8').split(/\r?\n/)
    for (let i = 0; i < lines.length; i++) {
      if (lines[i].includes(term)) output += file.name + ':' + (i + 1) + ':' + lines[i] + '\n'
    }
  }
  return output
}

type Frame = {id: number, method: string, args: {name: string, arguments: {text: string}}}

function dispatch({ method, args }: Frame) {
  switch (method) {
    case 'describe': return ['tool']
    case 'tool.list': return [{
      name: 'search_docs',
      description: 'Search local Markdown files. Return filename, line number and text.',
      input_schema: { type: 'object', properties: { text: { type: 'string' } },
        required: ['text'], additionalProperties: false }
    }]
    case 'tool.execute':
      if (args.name !== 'search_docs' || Object.keys(args.arguments).length !== 1 ||
          typeof args.arguments.text !== 'string') throw new Error('invalid query')
      return { failed: false, data: search(args.arguments.text) }
    case 'shutdown': return null
    default: throw new Error('unsupported')
  }
}

const lines = createInterface({input: stdin, terminal: false})
lines.on('line', line => {
  const f: Frame = JSON.parse(line)
  try {
    stdout.write(JSON.stringify({v: 1, id: f.id, value: dispatch(f)}) + '\n')
  } catch (e) {
    stdout.write(JSON.stringify({v: 1, id: f.id, error: String(e)}) + '\n')
  }
  if (f.method === 'shutdown') lines.close()
})
