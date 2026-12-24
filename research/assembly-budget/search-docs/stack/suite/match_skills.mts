import { readFileSync } from 'node:fs'
const catalog = readFileSync(process.argv[3], 'utf8').trimEnd().split('\n').map(line => {
  const [name, description] = line.split('\t')
  return { name, search: (name + ' ' + description).toLowerCase() }
})

export function matchSkills(query: string): string {
  const words = query.toLowerCase().trim().split(/\s+/)
  if (!words[0]) throw new Error('missing terms')
  let result = ''
  for (const { name, search } of catalog) {
    if (words.every(word => search.includes(word))) result += name + '\n'
  }
  return result
}
