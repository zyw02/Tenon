import { Context } from '@deepseek-ai/cordis'

const root = new Context()
const scope = root.extend({})
if (!scope.registry || scope.get('bench.missing') !== undefined) {
  throw new Error('expected an empty plugin scope')
}
process.stdout.write('ready\n')
process.stdin.once('data', line => {
  if (String(line).trim() !== 'end') throw new Error('expected end')
  // Keep the empty scope and root reachable until the measurement is over.
  if (scope.root !== root) throw new Error('wrong root')
  process.stdin.pause()
})
