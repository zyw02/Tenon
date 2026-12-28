import test from 'node:test'
import assert from 'node:assert/strict'
import { readValue, values } from '../cordis/values.mjs'

const throughJson = value => JSON.parse(JSON.stringify(value))
const raw = (type, value) => ({ type, value })

test('all ten Rust kinds preserve wire tags, spelling and container order', () => {
  const blob = Uint8Array.of(0, 127, 128, 255)
  const count = -900719925474099312345678901234567890n
  const stamp = '2024-02-29T00:00:00.123456789Z'
  const local = '2024-02-29T23:59:59.987654321'
  const time = '23:59:59.000000001'
  const price = '10000000000000000000.01000'
  const uuid = 'a9a6bdf2-e8f5-490a-8f13-6bc9cf189492'
  const wire = values.list([
    values.instant(stamp), values.datetime(local), values.date('2000-02-29'), values.time(time),
    values.bytes(blob), values.map(new Map([
      ['z', values.record({ text: '十种值 🌱' })], ['a', values.decimal('-0.01000')],
    ])),
    values.set(new Set([true, 1, '1'])), count, values.decimal(price), values.uuid(uuid),
  ])
  assert.deepEqual(wire.value.map(node => node.type), [
    'instant', 'datetime', 'date', 'time', 'bytes', 'map', 'set', 'bigint', 'decimal', 'uuid',
  ])
  assert.deepEqual(wire.value[4], raw('bytes', 'AH+A/w=='))
  const output = readValue(throughJson(wire))
  assert.deepEqual(output, [
    raw('instant', stamp), raw('datetime', local), raw('date', '2000-02-29'), raw('time', time),
    blob, new Map([['z', { text: '十种值 🌱' }], ['a', raw('decimal', '-0.01000')]]),
    new Set([true, 1, '1']), count, raw('decimal', price), raw('uuid', uuid),
  ])
  assert.deepEqual([...output[5].keys()], ['z', 'a'])
  assert.deepEqual(values.from(output), wire)
})

test('native maps, sets, big integers and byte views survive JSON with no aliasing', () => {
  const storage = Uint8Array.from({ length: 80 * 1024 + 2 }, (_, i) => i % 251)
  const bytes = storage.subarray(1, -1)
  const expected = bytes.slice()
  const encoded = values.from(new Map([
    [1, new Set([1n, '1', false])], ['1', bytes], [1n, new Uint8Array()],
    [values.decimal('1'), values.bigint('999999999999999999999999999999')],
    [values.decimal('1.0'), values.data(null)],
  ]))
  bytes.fill(0)
  const decoded = readValue(throughJson(encoded))
  assert.deepEqual(decoded.get(1), new Set([1n, '1', false]))
  assert.deepEqual(decoded.get('1'), expected)
  assert.deepEqual(decoded.get(1n), new Uint8Array())
  assert.deepEqual([...decoded].slice(-2), [
    [raw('decimal', '1'), 999999999999999999999999999999n], [raw('decimal', '1.0'), null],
  ])
  assert.deepEqual(values.from(decoded), encoded)
})

test('ordinary JSON, prototype-shaped fields and opaque references stay ordinary', () => {
  const handle = { identity: [1, 2], grant: [3, 4] }
  const lookalikes = Object.fromEntries([
    ['type', 'bytes'], ['value', 'not base64'], ['reference', { type: 'reference', value: handle }],
    ['wrapped', values.bigint(123n)], ['__proto__', { marker: true }],
  ])
  const wrapped = values.from(lookalikes)
  assert.equal(wrapped.type, 'data')
  const output = readValue(wrapped)
  assert.deepEqual(output, throughJson(lookalikes))
  assert.equal(Object.getPrototypeOf(output), Object.prototype)
  assert.equal(Object.hasOwn(output, '__proto__'), true)
  assert.deepEqual(values.from(output.wrapped), raw('data', raw('bigint', '123')))
  assert.deepEqual(values.data(handle), raw('data', handle))
  assert.throws(() => readValue(raw('reference', handle)), /unsupported wire value/)
  assert.equal(values.from([1, 2]).type, 'data')
  assert.equal(values.list([1, 2]).type, 'list')
  assert.deepEqual(values.undefined(), { type: 'undefined' })
  assert.equal(readValue(values.undefined()), undefined)
  assert.deepEqual(values.from(undefined), values.undefined())
})

test('the reader rejects malformed literals, unsupported keys and duplicate values', () => {
  for (const [type, value] of [
    ['date', '1900-02-29'], ['date', '0000-01-01'], ['date', '2026-04-31'], ['date', '2000-02-29\n'],
    ['instant', '2026-01-01T00:00:00+00:00'], ['datetime', '2026-01-01T00:00:00Z'],
    ['time', '24:00:00'], ['time', '01:01:60'], ['time', '22:00:01.'], ['time', '21:00:00.1234567890'],
    ['decimal', '11.'], ['decimal', '-.3'], ['decimal', '+1'], ['decimal', '1e3'],
    ['bigint', '001'], ['bigint', '-0'], ['bigint', '0.1'], ['bigint', '3\n'],
    ['bytes', 'AA'], ['bytes', 'Af=='], ['bytes', 'YQ==\n'], ['bytes', '_w=='],
    ['uuid', '12345678-ABCD-0123-4321-123456789abc'],
  ]) assert.throws(() => readValue(raw(type, value)), TypeError, `${type} ${JSON.stringify(value)}`)

  const same = raw('data', 1)
  const string = raw('data', '1')
  for (const wire of [
    { ...same, extra: true }, raw('undefined', null), raw('list', [{ type: 'undefined' }]),
    raw('record', { child: { type: 'undefined' } }), raw('map', [[same]]),
    raw('set', [same, same]), raw('map', [[raw('data', 0), same], [raw('data', -0), string]]),
    raw('map', [[raw('bytes', 'AA=='), same]]), raw('set', [raw('instant', '2026-01-01T00:00:00Z')]),
    raw('set', [raw('data', null)]), raw('data', NaN), raw('data', Infinity), raw('data', new Date()),
    raw('data', { n: 9007199254740992 }), raw('data', '\ud800'),
  ]) assert.throws(() => readValue(wire), TypeError)
  assert.throws(() => values.set(new Set([values.decimal('1.0'), values.decimal('1.0')])), /duplicate/)
  assert.throws(() => values.map(new Map([[null, 1]])), /unsupported map key/)
  assert.throws(() => values.from({ nested: 1n }), /inexact JSON data/)
  assert.throws(() => values.bytes([0, 1]), /Uint8Array/)
  assert.throws(() => values.bigint(9007199254740992), /unsupported wire value/)
  assert.throws(() => values.decimal(0.1), /unsupported wire value/)
})

test('decimal precision and the 32-level and 4300-digit bounds match the Rust contract', () => {
  const exact = '1'.repeat(4299) + '.0'
  assert.deepEqual(readValue(values.decimal(exact)), raw('decimal', exact))
  assert.deepEqual(readValue(values.decimal('-0')), raw('decimal', '-0'))
  assert.equal(readValue(values.bigint(BigInt('9'.repeat(4300)))), BigInt('9'.repeat(4300)))
  assert.throws(() => values.decimal(exact + '0'), TypeError)
  assert.throws(() => values.bigint('1'.repeat(4301)), TypeError)
  let layer = values.data(9007199254740991)
  for (let i = 0; i < 32; i++) layer = values.list([layer])
  assert.deepEqual(values.from(readValue(throughJson(layer))), layer)
  assert.throws(() => values.list([layer]), /too deep/)
  assert.throws(() => readValue(raw('list', [layer])), /too deep/)
  let data = 0
  for (let i = 0; i < 32; i++) data = [data]
  assert.deepEqual(readValue(values.data(data)), data)
  assert.throws(() => values.data([data]), /too deep/)
  assert.throws(() => values.list([values.data(data)]), /too deep/)
})
