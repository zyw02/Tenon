// Check the complete, pinned upstream surface, including type-only exports.
// Resolve both packages in the consumer's realm; an extra copy of Cordis can
// look identical and still break class identity or module augmentation.
import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import { dirname, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import test from 'node:test'

const fixture = process.env.AIOS_DSH_ROOT
const dev = createRequire(fixture ? resolve(fixture, 'package.json') : import.meta.url)
const directory =
  process.env.AIOS_CORDIS_CONSUMER || fileURLToPath(new URL('../../../sdk/cordis/', import.meta.url))
const consumer = createRequire(resolve(directory, 'package.json'))
const pkg = '@deepseek-ai/cordis'
const sdk = '@plugin-sdk/cordis'
assert.equal(consumer(pkg + '/package.json').version, '4.2.1')

test('every upstream runtime export resolves to the original value', async (t) => {
  const upstream = await import(pathToFileURL(consumer.resolve(pkg)))
  const wrapped = await import(pathToFileURL(consumer.resolve(sdk)))
  const names = Object.keys(upstream)
  assert(names.includes('Context') && names.includes('symbols'))
  for (const name of names) {
    assert(Object.hasOwn(wrapped, name), name)
    assert.strictEqual(wrapped[name], upstream[name], name)
  }
  t.diagnostic(
    names.length + ' native bindings, ' + (Object.keys(wrapped).length - names.length) + ' additions'
  )
})

test('every original TS export, including type-only names, has the same declaration symbol', (t) => {
  const ts = dev('typescript')
  const sourceDir = dirname(consumer.resolve(pkg + '/package.json'))
  const nativePath = resolve(sourceDir, consumer(pkg + '/package.json').types)
  const sdkPath = resolve(dirname(consumer.resolve(sdk)), 'index.d.mts')
  const compiler = ts.createProgram([nativePath, sdkPath], {
    target: ts.ScriptTarget.ES2024,
    module: ts.ModuleKind.NodeNext,
    moduleResolution: ts.ModuleResolutionKind.NodeNext,
    noEmit: true,
    strict: true,
    types: ['node'],
    typeRoots: [dirname(dirname(dev.resolve('@types/node/package.json')))],
  })
  const messages = ts.getPreEmitDiagnostics(compiler)
  assert.equal(
    messages.length,
    0,
    messages.map((m) => ts.flattenDiagnosticMessageText(m.messageText, '\n')).join('\n')
  )
  const checker = compiler.getTypeChecker()
  function exportsOf(path) {
    const file = compiler.getSourceFile(path)
    assert(file, path)
    const symbol = checker.getSymbolAtLocation(file)
    assert(symbol, path)
    return new Map(
      checker
        .getExportsOfModule(symbol)
        .map((s) => [s.name, s.flags & ts.SymbolFlags.Alias ? checker.getAliasedSymbol(s) : s])
    )
  }
  const upstream = exportsOf(nativePath)
  const wrapped = exportsOf(sdkPath)
  assert(upstream.has('Volatile') && upstream.has('Context'))
  for (const [name, value] of upstream) {
    assert(wrapped.has(name), name)
    assert(wrapped.get(name) === value, 'symbol identity mismatch for ' + name)
  }
  t.diagnostic(
    upstream.size + ' native declarations including types, ' + (wrapped.size - upstream.size) + ' additions'
  )
})
