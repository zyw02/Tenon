import { Buffer } from 'node:buffer'

const maxDepth = 32
const tagged = new WeakSet()
// Decoded arrays and records retain their structural tag when written back.
const structures = new WeakMap()
const literalKeys = new Set(['bigint', 'decimal', 'uuid', 'date', 'time', 'datetime'])
const textKinds = ['instant', 'datetime', 'date', 'time', 'decimal', 'uuid']

function invalid(message) {
  throw new TypeError(message)
}

function atDepth(depth) {
  if (depth > maxDepth) invalid('wire value too deep')
}

function plain(value) {
  if (value === null || typeof value !== 'object') return false
  const prototype = Object.getPrototypeOf(value)
  return prototype === Object.prototype || prototype === null
}

function exactString(value) {
  // With the Unicode flag, the range matches lone surrogates, not pairs.
  return typeof value === 'string' && !/[\uD800-\uDFFF]/u.test(value)
}

function json(value, depth, read) {
  atDepth(depth)
  if (value === null || typeof value === 'boolean' || exactString(value)) return value
  if (typeof value === 'number' && Number.isFinite(value)
      && (!Number.isInteger(value) || Number.isSafeInteger(value))) return value
  if (Array.isArray(value)) {
    if (read) return Array.from(value, item => json(item, depth + 1, read))
    for (const item of value) json(item, depth + 1, read)
    return
  }
  if (!plain(value)) invalid('invalid or inexact JSON data')
  const entries = Object.entries(value)
  for (const entry of entries) {
    if (!exactString(entry[0])) invalid('invalid JSON field name')
    const item = json(entry[1], depth + 1, read)
    if (read) entry[1] = item
  }
  if (read) return Object.fromEntries(entries)
}

function date(value) {
  const parts = /^(\d{4})-(\d{2})-(\d{2})$/u.exec(value)
  if (parts?.[0] !== value) return false
  const year = Number(parts[1])
  const month = Number(parts[2])
  const day = Number(parts[3])
  const leap = year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0)
  const days = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
  return year > 0 && day > 0 && day <= days[month - 1]
}

function time(value) {
  return /^(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d{1,9})?$/u.exec(value)?.[0] === value
}

function literal(type, value) {
  if (typeof value !== 'string') return false
  switch (type) {
    case 'date': return date(value)
    case 'time': return time(value)
    case 'instant':
      return value.endsWith('Z') && literal('datetime', value.slice(0, -1))
    case 'datetime':
      return value[10] === 'T' && date(value.slice(0, 10)) && time(value.slice(11))
    case 'uuid':
      return value.length === 36 && /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/u.test(value)
    case 'bigint':
    case 'decimal': {
      if (value.length > 4302) return false
      const parts = /^-?(0|[1-9]\d*)(?:\.(\d+))?$/u.exec(value)
      return parts?.[0] === value && parts[1].length + (parts[2]?.length ?? 0) <= 4300
        && (type === 'decimal' || (parts[2] === undefined && value !== '-0'))
    }
    default: return false
  }
}

function tag(type, value) {
  const node = Object.freeze(type === 'undefined' ? { type } : { type, value })
  tagged.add(node)
  return node
}

function key(node) {
  const { type, value } = node
  if (literalKeys.has(type)
      || (type === 'data' && ['string', 'number', 'boolean'].includes(typeof value))) {
    return JSON.stringify([type, value])
  }
  invalid('unsupported map key or set element')
}

function walk(node, depth, read) {
  atDepth(depth)
  if (!plain(node) || !Object.hasOwn(node, 'type')) invalid('expected tagged wire value')
  const { type, value } = node
  if (type === 'undefined' && depth === 0 && Object.keys(node).length === 1) return
  if (!Object.hasOwn(node, 'value') || Object.keys(node).length !== 2) invalid('invalid tagged fields')
  switch (type) {
    case 'data': return json(value, depth, read)
    case 'bytes': {
      if (typeof value !== 'string') invalid('invalid bytes')
      const bytes = Buffer.from(value, 'base64')
      if (bytes.toString('base64') !== value) invalid('invalid bytes')
      if (read) return Uint8Array.from(bytes)
      return
    }
    case 'list': {
      if (!Array.isArray(value)) invalid('invalid list')
      if (read) {
        const native = Array.from(value, item => walk(item, depth + 1, read))
        structures.set(native, type)
        return native
      }
      for (const item of value) walk(item, depth + 1, read)
      return
    }
    case 'record': {
      if (!plain(value)) invalid('invalid record')
      const entries = Object.entries(value)
      for (const entry of entries) {
        if (!exactString(entry[0])) invalid('invalid record field name')
        const item = walk(entry[1], depth + 1, read)
        if (read) entry[1] = item
      }
      if (read) {
        const native = Object.fromEntries(entries)
        structures.set(native, type)
        return native
      }
      return
    }
    case 'map':
    case 'set': {
      if (!Array.isArray(value)) invalid(`invalid ${type}`)
      const seen = new Set()
      const native = read ? (type === 'map' ? new Map() : new Set()) : undefined
      for (const item of value) {
        if (type === 'map' && (!Array.isArray(item) || item.length !== 2)) invalid('expected map pair')
        const node = type === 'map' ? item[0] : item
        const decoded = walk(node, depth + 1, read)
        const id = key(node)
        if (seen.has(id)) invalid('duplicate map key or set element')
        seen.add(id)
        if (type === 'map') {
          const mapped = walk(item[1], depth + 1, read)
          native?.set(decoded, mapped)
        } else native?.add(decoded)
      }
      return native
    }
    default:
      if (!literal(type, value)) invalid('invalid or unsupported wire value')
      if (read) return type === 'bigint' ? BigInt(value) : tag(type, value)
  }
}

function encode(value, depth, type) {
  atDepth(depth)
  if (type === undefined) {
    if (tagged.has(value)) return value
    type = structures.get(value)
    if (value === undefined) type = 'undefined'
    else if (typeof value === 'bigint') type = 'bigint'
    else if (value instanceof Uint8Array) type = 'bytes'
    else if (value instanceof Map) type = 'map'
    else if (value instanceof Set) type = 'set'
    else if (!type) type = 'data'
  }
  const child = item => encode(item, depth + 1)
  switch (type) {
    case 'list':
      if (!Array.isArray(value)) invalid('expected an array')
      return tag(type, Array.from(value, child))
    case 'record':
      if (!plain(value)) invalid('expected a plain object')
      return tag(type, Object.fromEntries(Object.entries(value).map(([key, item]) => [key, child(item)])))
    case 'map':
      if (!(value instanceof Map)) invalid('expected a Map')
      return tag(type, Array.from(value, ([key, item]) => [child(key), child(item)]))
    case 'set':
      if (!(value instanceof Set)) invalid('expected a Set')
      return tag(type, Array.from(value, child))
    case 'bytes':
      if (!(value instanceof Uint8Array)) invalid('expected a Uint8Array')
      return tag(type, Buffer.from(value).toString('base64'))
    case 'bigint': return tag(type, typeof value === 'bigint' ? value.toString() : value)
    default: return tag(type, value)
  }
}

function write(value, type) {
  const wire = encode(value, 0, type)
  walk(wire, 0, false)
  return wire
}

/** Convert an explicitly selected Bridge value. Regular JSON is opaque inside data. */
export function readValue(wire) {
  return walk(wire, 0, true)
}

/** Optional constructors. Plain arrays and objects passed to from are JSON data. */
export const values = Object.freeze({
  from: value => write(value),
  undefined: () => write(undefined, 'undefined'),
  ...Object.fromEntries([...textKinds, 'data', 'list', 'record', 'map', 'set', 'bigint', 'bytes']
    .map(type => [type, value => write(value, type)])),
})
