import { readFileSync } from 'node:fs'

export function toolStats(text: string): string {
  const limit = Number(text)
  if (!Number.isInteger(limit) || limit < 0) throw new Error('invalid threshold')
  const values = new Uint32Array(JSON.parse(readFileSync(process.argv[4], 'utf8')))
  const n = values.length
  if (!n) throw new Error('empty log')
  values.sort()
  let lo = 0
  let hi = n
  while (lo < hi) {
    const mid = (lo + hi) >>> 1
    if (values[mid] <= limit) lo = mid + 1
    else hi = mid
  }
  return [n, n - lo, values[Math.ceil(n * 0.95) - 1]].join(',')
}
