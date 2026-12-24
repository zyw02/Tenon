import { createInterface } from 'node:readline'
import { stdin, stdout } from 'node:process'

function checksum(text: string): number {
  let n = 2166136261
  // Inputs are ASCII, so the char codes and the UTF-8 bytes are identical.
  for (let i = 0; i < text.length; i++) {
    n = Math.imul(n ^ text.charCodeAt(i), 16777619)
  }
  return n >>> 0
}

const lines = createInterface({ input: stdin, terminal: false })
lines.on('line', (s: string) => stdout.write(String(checksum(s)) + '\n'))
stdout.write('ready\n')
