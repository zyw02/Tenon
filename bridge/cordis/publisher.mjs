import { Buffer } from 'node:buffer'
import { randomBytes } from 'node:crypto'
import { addAbortListener } from 'node:events'

export const referenceOffer = Object.freeze({
  key: 'bridge.references', local: 'operations', version: '1.0',
  methods: Object.freeze(['invoke', 'retain', 'reserve', 'claim', 'release', 'reap_reservation']),
  arity: Object.freeze({ invoke: 2 }),
})

const activations = new WeakSet()
const maxTimer = 2 ** 31 - 1
const revoked = 'unknown or revoked reference'
const overBudget = Symbol('deferred result capacity exhausted')

function require(ok, message) {
  if (!ok) throw new Error(message)
}

const integer = (n, max) => Number.isInteger(n) && n > 0 && n <= max
const token = () => Object.freeze([...randomBytes(16)])

function key(bytes) {
  require(Array.isArray(bytes) && bytes.length === 16, 'invalid reference token')
  for (const b of bytes) require(Number.isInteger(b) && b >= 0 && b <= 255, 'invalid reference token')
  return Buffer.from(bytes).toString('hex')
}

function handleKeys(handle) {
  require(handle && typeof handle === 'object' && Object.keys(handle).length === 2 &&
    Object.hasOwn(handle, 'identity') && Object.hasOwn(handle, 'grant'), 'invalid reference handle')
  return [key(handle.identity), key(handle.grant)]
}

function validName(name) {
  return typeof name === 'string' && name.length > 0 && name.trim() === name &&
    Buffer.byteLength(name) <= 192 && !/\p{Cc}/u.test(name)
}

function operationFor(kind, op) {
  if (kind === 'future' && op === 'Await') return op
  require(op && typeof op === 'object' && Object.keys(op).length === 1, 'invalid reference operation')
  if (kind === 'function' && Object.hasOwn(op, 'Call')) return op.Call
  if (kind === 'object') {
    if (Object.hasOwn(op, 'Get') && validName(op.Get)) return op
    if (Object.hasOwn(op, 'Method') && Array.isArray(op.Method) &&
        op.Method.length === 2 && validName(op.Method[0])) return op
  }
  throw new Error('invalid reference operation')
}

// Snapshot ordinary JSON once. Charge while encoding, before copying a result
// into the cache, and refuse values JSON.stringify would silently change.
function encode(value, limit) {
  const parts = []
  function append(text) {
    limit -= Buffer.byteLength(text)
    if (limit < 0) throw overBudget
    parts.push(text)
  }
  function text(value) {
    if (value.length > limit) throw overBudget
    require(!/[\uD800-\uDFFF]/u.test(value), 'invalid deferred JSON result')
    append(JSON.stringify(value))
  }
  function visit(value, depth) {
    if (typeof value === 'string') return text(value)
    if (value === null || typeof value === 'boolean' || Number.isFinite(value)) return append(String(value))
    require(value && typeof value === 'object' && depth < 126, 'invalid deferred JSON result')
    if (Array.isArray(value)) {
      append('[')
      for (const [index, item] of value.entries()) {
        if (index) append(',')
        visit(item, depth + 1)
      }
      append(']')
      return
    }
    const proto = Object.getPrototypeOf(value)
    require(proto === Object.prototype || proto === null, 'invalid deferred JSON result')
    append('{')
    let first = true
    for (const name in value) {
      if (!Object.hasOwn(value, name)) continue
      if (!first) append(',')
      first = false
      text(name)
      append(':')
      visit(value[name], depth + 1)
    }
    append('}')
  }
  visit(value, 0)
  return parts.join('')
}

class Deferred {
  #controller = new AbortController()
  #waiters = new Set()
  #budget
  #deadline
  #timer
  #result

  constructor(work, timeout, budget) {
    require(budget.running < budget.capacity, 'deferred work capacity exhausted')
    this.#budget = budget
    this.#deadline = performance.now() + timeout
    this.#timer = setTimeout(() => this.#expire(), timeout)
    budget.running++
    Promise.resolve().then(() => {
      if (!this.#controller.signal.aborted) return work(this.#controller.signal)
    }).then(
      value => {
        budget.running--
        this.#complete(() => {
          const data = encode(value, budget.bufferedBytes - budget.used)
          return { data, size: Buffer.byteLength(data) }
        })
      },
      () => {
        budget.running--
        this.#complete(() => ({ error: 'deferred reference failed' }))
      },
    )
  }

  #complete(makeResult) {
    if (this.#result) return
    if (performance.now() >= this.#deadline) return this.#expire()
    let result
    try {
      result = makeResult()
    } catch (error) {
      result = { error: error === overBudget ? overBudget.description : 'invalid deferred JSON result' }
    }
    // A producer's getters can synchronously revoke their own reference.
    if (this.#result) return
    if (performance.now() >= this.#deadline) return this.#expire()
    if (result.size) this.#budget.used += result.size
    this.#settle(result)
  }

  #expire() {
    if (this.#result) return
    const error = 'deferred reference timed out'
    this.#settle({ error })
    this.#controller.abort(new Error(error))
  }

  #settle(result) {
    this.#result = result
    clearTimeout(this.#timer)
    for (const resolve of this.#waiters) resolve(result)
  }

  wait(signal) {
    const read = result => {
      if (result.error) throw new Error(result.error)
      return JSON.parse(result.data)
    }
    if (!this.#result && performance.now() >= this.#deadline) this.#expire()
    if (this.#result) return read(this.#result)
    const budget = this.#budget
    require(budget.waiting < budget.capacity, 'deferred wait capacity exhausted')
    return new Promise((resolve, reject) => {
      let listener
      const finish = result => {
        if (!this.#waiters.delete(finish)) return
        budget.waiting--
        listener?.[Symbol.dispose]()
        try { resolve(read(result)) } catch (error) { reject(error) }
      }
      this.#waiters.add(finish)
      budget.waiting++
      if (signal) listener = addAbortListener(signal, () => finish({ error: 'cancelled reference operation' }))
    })
  }

  close() {
    if (this.#result?.size) this.#budget.used -= this.#result.size
    const error = 'deferred reference revoked'
    this.#settle({ error })
    this.#controller.abort(new Error(error))
  }
}

/** In the single approved plugin, bind referenceOffer with its activation signal. */
export function publishReferences(ctx, signal, options = {}) {
  const { capacity = 64, timeout = 30_000, bufferedBytes = 1 << 20, currentCall } = options
  require(signal instanceof AbortSignal && !signal.aborted && !activations.has(signal) &&
    typeof ctx?.provide === 'function', 'expected one live reference publisher per activation')
  require(integer(capacity, 65536) && integer(timeout, maxTimer) && integer(bufferedBytes, 1 << 30) &&
    (currentCall === undefined || typeof currentCall === 'function'), 'invalid reference publisher limits')

  const entries = new Map()
  const grants = new Map()
  // All reservations use the same duration, so insertion order is expiry order.
  const pending = new Map()
  const budget = { capacity, bufferedBytes, used: 0, running: 0, waiting: 0 }
  let closed = false

  function alive() {
    require(!closed && !signal.aborted, 'reference publisher closed')
  }

  function forget(id, reservation) {
    pending.delete(id)
    grants.get(reservation.source)?.children.delete(id)
  }

  function allocate(identity) {
    if (grants.size + pending.size >= capacity) {
      const head = pending.entries().next().value
      require(head && head[1].until <= performance.now(), 'reference capacity exhausted')
      forget(...head)
    }
    const grant = token()
    const id = key(grant)
    require(!grants.has(id) && !pending.has(id), 'reference already in use')
    return [id, Object.freeze({ identity, grant })]
  }

  function find(identity, id) {
    const entry = grants.get(id)
    require(entry?.target.id === identity, revoked)
    return entry
  }

  function add(id, target) {
    grants.set(id, { target, children: new Set() })
    target.grants.add(id)
  }

  function remove(id, entry) {
    for (const child of entry.children) forget(child, pending.get(child))
    grants.delete(id)
    const target = entry.target
    target.grants.delete(id)
    if (target.grants.size === 0) {
      entries.delete(target.id)
      if (target.kind === 'future') target.value.close()
    }
  }

  function publish(kind, create) {
    alive()
    const identity = token()
    const id = key(identity)
    require(!entries.has(id), 'reference already in use')
    const [grant, handle] = allocate(identity)
    const target = { id, identity, kind, value: create(), grants: new Set() }
    entries.set(id, target)
    add(grant, target)
    return handle
  }

  const operations = {
    async invoke(handle, op) {
      alive()
      const call = currentCall?.()?.signal
      require(!call?.aborted, 'cancelled reference operation')
      const { target } = find(...handleKeys(handle))
      const input = operationFor(target.kind, op)
      if (target.kind === 'future') return target.value.wait(call)
      const handler = target.value
      return handler(input, call)
    },
    async retain(handle) {
      alive()
      const { target } = find(...handleKeys(handle))
      const [id, child] = allocate(target.identity)
      add(id, target)
      return child
    },
    async reserve(handle) {
      alive()
      const [identity, source] = handleKeys(handle)
      const parent = find(identity, source)
      const [id, child] = allocate(parent.target.identity)
      pending.set(id, { identity, source, until: performance.now() + timeout })
      parent.children.add(id)
      return child
    },
    async claim(handle) {
      alive()
      const [identity, id] = handleKeys(handle)
      if (grants.get(id)?.target.id === identity) return null
      const reservation = pending.get(id)
      require(reservation?.identity === identity, 'unknown or expired reservation')
      if (reservation.until <= performance.now()) {
        forget(id, reservation)
        throw new Error('unknown or expired reservation')
      }
      const { target } = find(identity, reservation.source)
      forget(id, reservation)
      add(id, target)
      return null
    },
    async release(handle) {
      alive()
      const [identity, id] = handleKeys(handle)
      const reservation = pending.get(id)
      if (reservation?.identity === identity) forget(id, reservation)
      else remove(id, find(identity, id))
      return null
    },
    // A relay may free its accounting only after this publisher confirms
    // that the exact reservation never became an active grant.
    async reap_reservation(handle) {
      alive()
      const [identity, id] = handleKeys(handle)
      if (grants.has(id)) return false
      const reservation = pending.get(id)
      if (!reservation) return true
      if (reservation.identity !== identity || performance.now() < reservation.until) return false
      forget(id, reservation)
      return true
    },
  }

  function close() {
    closed = true
    const published = [...entries.values()]
    entries.clear()
    grants.clear()
    pending.clear()
    for (const target of published) if (target.kind === 'future') target.value.close()
  }

  activations.add(signal)
  const cleanup = addAbortListener(signal, close)
  try {
    ctx.provide(referenceOffer.local, operations)
  } catch (error) {
    cleanup[Symbol.dispose]()
    activations.delete(signal)
    close()
    throw error
  }

  return Object.freeze({
    function(handler) {
      require(typeof handler === 'function', 'expected callback handler')
      return publish('function', () => handler)
    },
    object(handler) {
      require(typeof handler === 'function', 'expected object handler')
      return publish('object', () => handler)
    },
    future(ms, work) {
      require(integer(ms, timeout) && typeof work === 'function', 'invalid deferred reference')
      return publish('future', () => new Deferred(work, ms, budget))
    },
    revoke(handle) {
      alive()
      const [identity] = handleKeys(handle)
      const target = entries.get(identity)
      require(target, revoked)
      for (const id of target.grants) remove(id, grants.get(id))
    },
  })
}
