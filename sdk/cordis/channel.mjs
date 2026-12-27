// S3 is a transport boundary. Local Cordis calls do not serialize, and the
// bridge never creates a second queue or translates a Hook into an event.
import { AsyncLocalStorage } from 'node:async_hooks'
import { Buffer } from 'node:buffer'
import { randomUUID } from 'node:crypto'
import { Context, getTraceable, symbols } from '@deepseek-ai/cordis'
import { activate } from './host.mjs'
import { LocalGate } from './local.mjs'
import { addAbortListener } from 'node:events'

const calls = new AsyncLocalStorage()
export const protocolVersion = '0.1'
export function currentCall() {
  const state = calls.getStore()
  if (!state) return undefined
  const { requestId, signal, deadline } = state
  return Object.freeze({ requestId, signal, deadline })
}
const headers = ['kind', 'protocolVersion', 'source', 'scopeId', 'revision', 'version']
const shape = {
  request: [
    ['requestId', 'key', 'method', 'payload'],
    ['parentRequestId', 'name', 'deadline'],
  ],
  ok: [['requestId', 'status', 'payload']],
  error: [['requestId', 'status', 'error']],
  cancel: [['requestId']],
  event: [['topic', 'payload'], ['sequence']],
  hook: [['requestId', 'hook', 'phase', 'payload']],
  lifecycle: [['change'], ['payload']],
}
const idFields = [
  'source',
  'scopeId',
  'key',
  'method',
  'name',
  'topic',
  'requestId',
  'parentRequestId',
  'hook',
  'phase',
  'change',
]
// Build the mandatory/optional key sets once per message kind. A mutable
// envelope is still checked on every boundary, including a second encoding.
const countFields = ['revision', 'sequence', 'deadline']
for (const [name, [body, extra = []]] of Object.entries(shape)) {
  const required = headers.concat(body)
  const allowed = new Set([...required, ...extra])
  shape[name] = {
    required,
    allowed,
    ids: idFields.filter((k) => allowed.has(k)),
    counts: countFields.filter((k) => allowed.has(k)),
  }
}
const utf8 = new TextDecoder('utf-8', { fatal: true })
const id = (s) => typeof s === 'string' && /\S/u.test(s)
const count = (n) => Number.isSafeInteger(n) && n >= 0
function ensure(ok, reason) {
  if (!ok) throw new TypeError(reason)
}
const v1 = Object.freeze([1, 0])
function version(v) {
  if (v === '1.0') return v1
  ensure(
    typeof v === 'string' && /^(0|[1-9][0-9]{0,4})\.(0|[1-9][0-9]{0,4})$/u.test(v),
    'invalid contract version'
  )
  const pair = v.split('.').map(Number)
  ensure(
    pair.every((n) => n <= 65535),
    'invalid contract version'
  )
  return pair
}
function exact(value, required, optional = []) {
  ensure(value && typeof value === 'object' && !Array.isArray(value), 'expected object')
  for (const key of required) if (!Object.hasOwn(value, key)) throw new TypeError('missing ' + key)
  for (const key of Object.keys(value))
    if (!required.includes(key) && !optional.includes(key)) throw new TypeError('unexpected ' + key)
}
function checkJson(value, depth = 0) {
  if (value === null || typeof value === 'boolean' || typeof value === 'string') return
  if (typeof value === 'number') return ensure(Number.isFinite(value), 'nonfinite value')
  ensure(typeof value === 'object' && depth < 126, 'invalid JSON value or nesting')
  if (Array.isArray(value)) {
    for (const member of value) checkJson(member, depth + 1)
  } else {
    const proto = Object.getPrototypeOf(value)
    ensure(proto === null || proto === Object.prototype, 'non-JSON object')
    for (const key of Object.keys(value)) checkJson(value[key], depth + 1)
  }
}
export function validateEnvelope(value) {
  ensure(value?.protocolVersion === protocolVersion, 'unsupported protocolVersion')
  const { kind, status } = value
  ensure(
    ['request', 'response', 'cancel', 'event', 'hook', 'lifecycle'].includes(kind),
    'invalid message kind'
  )
  if (kind === 'response') ensure(status === 'ok' || status === 'error', 'invalid response status')
  const { required, allowed, ids, counts } = shape[kind === 'response' ? status : kind]
  ensure(typeof value === 'object' && !Array.isArray(value), 'expected object')
  for (const key of required) if (!Object.hasOwn(value, key)) throw new TypeError('missing ' + key)
  for (const key of Object.keys(value)) if (!allowed.has(key)) throw new TypeError('unexpected ' + key)
  for (const key of ids)
    if (Object.hasOwn(value, key) && !id(value[key])) throw new TypeError('invalid ' + key)
  for (const key of counts)
    if (Object.hasOwn(value, key) && !count(value[key])) throw new TypeError('invalid ' + key)
  version(value.version)
  if (kind === 'request') ensure(value.requestId !== value.parentRequestId, 'self-referential request')
  if (kind === 'response' && status === 'error') {
    exact(value.error, ['code', 'message', 'stage', 'started'])
    const { code, message, stage, started } = value.error
    ensure(
      id(code) &&
        id(message) &&
        ['admission', 'queue', 'execution', 'cleanup'].includes(stage) &&
        (started === null || typeof started === 'boolean'),
      'invalid error'
    )
  }
  if (Object.hasOwn(value, 'payload')) checkJson(value.payload)
  return value
}
export function decodeEnvelope(text) {
  return validateEnvelope(JSON.parse(typeof text === 'string' ? text : utf8.decode(text)))
}
export function encodeEnvelope(value) {
  return JSON.stringify(validateEnvelope(value))
}

const reserved = new Set([...Object.getOwnPropertyNames(Object.prototype), 'then', 'prototype'])
const publicName = (name) => id(name) && !reserved.has(name)
function identity(value) {
  ensure(id(value?.source) && id(value?.scopeId) && count(value.revision), 'invalid channel identity')
  return Object.freeze({ source: value.source, scopeId: value.scopeId, revision: value.revision })
}
function same(message, peer) {
  return (
    message.source === peer.source && message.scopeId === peer.scopeId && message.revision === peer.revision
  )
}
function contracts(list) {
  const out = new Map()
  const names = new Set()
  for (const item of list ?? []) {
    const { key, name, local = key, methods } = item
    const contract = item.version ?? item.minVersion
    const [major, minor] = version(contract)
    ensure(
      publicName(key) && publicName(local) && (name === undefined || id(name)) && !item.multiple,
      'invalid or unbound service'
    )
    ensure(
      Array.isArray(methods) &&
        methods.length &&
        methods.every(publicName) &&
        new Set(methods).size === methods.length,
      'invalid service methods'
    )
    const address = JSON.stringify([key, name])
    ensure(!out.has(address), 'duplicate service')
    ensure(!names.has(local), 'duplicate local service alias')
    names.add(local)
    const arity = new Map()
    const config = item.arity ?? {}
    ensure(typeof config === 'object' && !Array.isArray(config), 'invalid method arity')
    for (const [method, n] of Object.entries(config)) {
      ensure(methods.includes(method) && count(n) && n <= 255, 'invalid method arity')
      arity.set(method, n)
    }
    out.set(address, { key, name, local, methods: [...methods], arity, contract, major, minor })
  }
  return out
}
function timeout(controller, deadline) {
  if (deadline === undefined) return
  let timer
  function schedule() {
    const left = deadline - Date.now()
    if (left <= 0) controller.abort(new Error('deadline exceeded'))
    else {
      timer = setTimeout(schedule, Math.min(left, 0x7fffffff))
      timer.unref?.()
    }
  }
  schedule()
  return () => clearTimeout(timer)
}

// No signal is needed on a successfully completed round trip unless a
// provider inspects currentCall() or starts a nested call. Never wait for
// observation to propagate a cancel frame or to record the abort reason.
class Cancellation {
  get signal() {
    return (this.controller ??= new AbortController()).signal
  }
  get aborted() {
    return this.controller?.signal.aborted
  }
  abort(reason) {
    if (this.aborted) return
    ;(this.controller ??= new AbortController()).abort(reason)
    this.cancel?.()
  }
}
class Delivery {
  constructor(channel, req, deadline, parent) {
    this.channel = channel
    this.requestId = req.requestId
    this.version = req.version
    this.deadline = deadline
    this.upstream = parent?.cancellation
  }
  get signal() {
    if (!this.combined) {
      const own = (this.controller ??= new AbortController()).signal
      this.combined = this.upstream ? AbortSignal.any([own, this.upstream.signal]) : own
    }
    return this.combined
  }
  get aborted() {
    return this.controller?.signal.aborted || this.upstream?.aborted
  }
  abort(reason) {
    ;(this.controller ??= new AbortController()).abort(reason)
  }
}

// The v0.1 failure envelope stays unchanged. Only a deliberate application
// rejection may disclose business data; ordinary Error objects stay local.
export class ApplicationError extends Error {
  constructor(name, code, message, data = null) {
    super(message)
    this.name = name
    this.code = code
    this.data = data
  }
}

const failureId = value => typeof value === 'string' && /^[A-Za-z0-9_.-]{1,128}$/u.test(value)

function publicFailure(error) {
  try {
    if (!(error instanceof ApplicationError)) return
    const { name, code, message, data } = error
    if (!failureId(name) || !failureId(code) || !id(message)) return
    checkJson(data)
    const encoded = JSON.stringify({ name, code, message, data })
    if (Buffer.byteLength(encoded) <= 8192) {
      return { code: 'application_error', message: encoded, stage: 'execution', started: true }
    }
  } catch {
    // Unrepresentable error data uses the normal redacted execution error.
  }
}

function remoteFailure(failure) {
  if (failure.code === 'application_error' && failure.stage === 'execution'
      && failure.started === true && Buffer.byteLength(failure.message) <= 8192) {
    try {
      const body = JSON.parse(failure.message)
      exact(body, ['name', 'code', 'message', 'data'])
      if (failureId(body.name) && failureId(body.code) && id(body.message)) {
        checkJson(body.data)
        return new ApplicationError(body.name, body.code, body.message, body.data)
      }
    } catch {
      // Preserve the original receipt if its public detail is unrecognized.
    }
  }
  return new ChannelError(failure)
}

export class ChannelError extends Error {
  constructor(failure) {
    super(failure.message)
    this.name = 'ChannelError'
    this.failure = Object.freeze({ ...failure })
  }
}

// Bind once to a host-authenticated peer and a product-approved set of methods.
// send() resolves a request only when the peer has actually finished processing.
export function bindChannel(ctx, options) {
  return bindServices(ctx, ctx, options)
}

// Install per-service labels *before* a consumer resolves its dependencies.
// A provider and a managed consumer can run in the same Cordis root. Only
// this subtree sees the proxy. The original provider must never recurse
// into its own import, even if the import and export share a service key.
export async function routeServices(ctx, options) {
  const bindings = contracts(options.inject)
  ensure(bindings.size, 'expected at least one routed service')
  let scoped = ctx
  for (const { local } of bindings.values()) scoped = scoped.isolate(local)
  let channel
  const owner = await activate(scoped, {
    name: 'service-route',
    apply(child) {
      channel = bindServices(child, ctx, options)
    },
  })
  let closing
  const close = () =>
    (closing ??= Promise.resolve().then(async () => {
      try {
        await channel.close()
      } finally {
        await owner.dispose()
      }
    }))
  return Object.freeze({ ctx: owner.ctx, receive: channel.receive, close, [Symbol.asyncDispose]: close })
}

// A single cut through the same Rust provider channel for two JS plugins in
// one realm. The callback carries an opaque ticket, never the original values.
const admission = contracts([{ key: 'aios.admission', version: '1.0', methods: ['run'] }])
const control = admission.values().next().value
export async function routeLocalServices(ctx, options) {
  if (Object.hasOwn(options, 'grant')) return delegateServices(ctx, options)
  const bindings = contracts(options.inject)
  ensure(bindings.size && !options.provide, 'local routing requires selected imports only')
  for (const b of bindings.values()) {
    ensure(b.key === b.local && !b.name && !b.arity.size, 'local routing preserves native signatures')
  }
  let channel, scoped, closing
  const owner = await activate(ctx, {
    name: 'local-route',
    inject: [...bindings.values()].map((b) => b.key),
    apply(provider) {
      scoped = provider
      for (const binding of bindings.values()) scoped = scoped.isolate(binding.key)
      channel = bindServices(scoped, provider, options, bindings)
    },
  })
  const close = () =>
    (closing ??= Promise.resolve().then(async () => {
      try {
        await channel.close()
      } finally {
        await owner.dispose()
      }
    }))
  return Object.freeze({
    get ctx() {
      return scoped
    },
    receive(frame) {
      return channel.receive(frame)
    },
    close,
    [Symbol.asyncDispose]: close,
  })
}

// Host metadata is read once at activation. It is never part of a plugin
// request. Each host process has to receive its own exclusive authority.
const ownership = new WeakMap()
const consumed = new WeakSet()
const liveLeases = new Set()
async function delegateServices(ctx, options) {
  exact(options, ['local', 'peer', 'grant', 'signal', 'release'])
  const { signal, release, grant: g } = options
  ensure(signal instanceof AbortSignal && typeof release === 'function', 'invalid channel owner')
  signal.throwIfAborted()
  const local = identity(options.local),
    peer = identity(options.peer)
  exact(g, [
    'kind',
    'leaseId',
    'issuer',
    'holder',
    'component',
    'scopeId',
    'revision',
    'service',
    'maxInFlight',
    'queueCapacity',
    'queueBytes',
    'entryBytes',
    'timeoutMs',
  ], ['backpressure'])
  ensure(!Object.hasOwn(g, 'backpressure') || typeof g.backpressure === 'boolean', 'invalid backpressure')
  ensure(
    g.kind === 'local-grant' &&
      id(g.leaseId) &&
      id(g.component) &&
      id(g.scopeId) &&
      g.scopeId === local.scopeId &&
      g.scopeId === peer.scopeId &&
      same(identity(g.holder), local) &&
      same(identity(g.issuer), peer) &&
      count(g.revision),
    'invalid local authority'
  )
  ensure(
    count(g.maxInFlight) &&
      g.maxInFlight &&
      count(g.queueCapacity) &&
      count(g.queueBytes) &&
      !g.queueCapacity === !g.queueBytes &&
      count(g.entryBytes) &&
      g.entryBytes &&
      (g.timeoutMs === null || (count(g.timeoutMs) && g.timeoutMs > 0 && g.timeoutMs <= 0xffffffff)),
    'invalid channel limits'
  )
  exact(g.service, ['key', 'version', 'methods'])
  const binding = contracts([g.service]).values().next().value
  ensure(!binding.methods.includes('ctx'), 'reserved local method')
  ensure(Context.is(ctx), 'expected a Cordis context')
  const root = ctx[Context.root]
  let records = ownership.get(root)
  if (!records) ownership.set(root, (records = new Map()))
  const key = JSON.stringify([peer.source, g.scopeId, g.component])
  const previous = records.get(key)
  const serial = /^([1-9][0-9]{0,9})-([1-9][0-9]{0,19})$/.exec(g.leaseId)
  ensure(serial, 'invalid lease id')
  const seq = BigInt(serial[2])
  ensure(
    !consumed.has(g) &&
      !liveLeases.has(g.leaseId) &&
      (!previous ||
        (!previous.active &&
          previous.revision <= g.revision &&
          previous.issuer === serial[1] &&
          previous.seq < seq)),
    'duplicate or stale local grant'
  )
  const record = { issuer: serial[1], seq, revision: g.revision, active: true }
  records.set(key, record)
  consumed.add(g)
  liveLeases.add(g.leaseId)
  const gate = new LocalGate(
    {
      maxInFlight: g.maxInFlight,
      backpressure: Object.hasOwn(g, 'backpressure') && g.backpressure === true,
      queueCapacity: g.queueCapacity,
      queueBytes: g.queueBytes,
      entryBytes: g.entryBytes,
      timeoutMs: g.timeoutMs,
    },
    calls,
    ChannelError
  )
  const leaseId = g.leaseId
  let scoped, owner, closing, draining, listener
  function drain() {
    if (draining) return draining
    const done = Promise.withResolvers()
    draining = done.promise
    gate
      .close()
      .then(async () => {
        listener?.[Symbol.dispose]()
        try {
          await release(
            Object.freeze({
              kind: 'local-drained',
              leaseId,
              holder: local,
              revision: record.revision,
              load: gate.load(),
            })
          )
          record.active = false
        } finally {
          liveLeases.delete(leaseId)
        }
      })
      .then(done.resolve, done.reject)
    return draining
  }
  function close() {
    if (closing) return closing
    const done = Promise.withResolvers()
    closing = done.promise
    drain()
      .finally(() => owner?.dispose())
      .then(done.resolve, done.reject)
    return closing
  }
  listener = addAbortListener(signal, () => {
    close().catch(() => {})
  })
  try {
    owner = await activate(ctx, {
      name: 'local-channel',
      inject: [binding.key],
      apply(provider) {
        if (draining) return
        scoped = provider.isolate(binding.key)
        scoped.provide(binding.key, nativeProxy(provider, binding, null, gate))
        scoped.effect(() => drain, 'AIOS local admission')
      },
    })
    if (draining || signal.aborted) {
      await owner.dispose()
      throw new Error('local grant revoked during activation')
    }
  } catch (e) {
    await drain()
    throw e
  }
  return Object.freeze({ ctx: scoped, load: () => gate.load(), close, [Symbol.asyncDispose]: close })
}

function nativeProxy(provider, binding, invoke, gate) {
  const proxy = Object.create(null)
  const root = provider[Context.root]
  // Cordis binds the get mixin to this provider. Reuse the lookup across calls.
  const lookup = provider.get
  Object.defineProperty(proxy, symbols.tracker, { value: { property: 'ctx', noShadow: true } })
  for (const method of binding.methods) {
    ensure(method !== 'ctx', 'reserved local method')
    function run(caller, args) {
      // Resolve the service only after admission. This preserves rebinding
      // and the caller's Cordis intercepts without caching an old target.
      const offered = lookup(binding.key)
      ensure(offered, 'unavailable service')
      const service = getTraceable(caller, offered[symbols.original] ?? offered)
      const fn = service[method]
      ensure(typeof fn === 'function', 'unavailable method')
      return Reflect.apply(fn, service, args)
    }
    proxy[method] = function (...args) {
      try {
        let caller = this?.ctx ?? provider
        ensure(Context.is(caller) && caller[Context.root] === root, 'invalid method receiver')
        // getTraceable reads the declaration from symbols.shadow and the
        // use site from its prototype. Keep that pair local to this call.
        const declaredBy = this?.[symbols.caller]
        if (declaredBy !== undefined && declaredBy !== caller) {
          ensure(Context.is(declaredBy) && declaredBy[Context.root] === root, 'invalid method receiver')
          caller = { __proto__: caller, [symbols.shadow]: declaredBy }
        }
        // Optional AbortSignal stays local and retains its original identity.
        const last = args.at(-1)
        const signal =
          last instanceof AbortSignal
            ? last
            : last && typeof last === 'object'
              ? Object.getOwnPropertyDescriptor(last, 'signal')?.value
              : undefined
        if (gate) return gate.run(run, caller, args, signal instanceof AbortSignal ? signal : undefined)
        return remote(caller, args, signal)
      } catch (error) {
        return Promise.reject(error)
      }
    }
    async function remote(caller, args, signal) {
      const ticket = randomUUID()
      const job = { ticket, run: () => run(caller, args) }
      await invoke(control, 'run', ticket, signal instanceof AbortSignal ? { signal } : {}, job)
      ensure(job.done, 'missing local completion')
      if (Object.hasOwn(job, 'error')) throw job.error
      return job.value
    }
  }
  return proxy
}

function bindServices(ctx, provider, options, native) {
  const local = identity(options.local)
  const peer = identity(options.peer)
  const exports = native ? admission : contracts(options.provide)
  const imports = native ?? contracts(options.inject)
  const send = options.send
  ensure(!imports.size || typeof send === 'function', 'imported services require a transport')
  const inbound = new Map()
  const outbound = new Map()
  const removals = []
  let closed = false,
    closing,
    drained
  function settled() {
    if (drained && !inbound.size && !outbound.size) drained.resolve()
  }
  function reply(req, result) {
    return validateEnvelope({
      protocolVersion,
      ...local,
      kind: 'response',
      requestId: req.requestId,
      version: req.version,
      ...result,
    })
  }
  function reject(req, code, stage, started) {
    return reply(req, { status: 'error', error: { code, message: code, stage, started } })
  }
  async function receive(frame, expectedProvider) {
    const req = validateEnvelope(frame)
    ensure(same(req, peer), 'unexpected channel peer or revision')
    if (req.kind === 'cancel') {
      const current = inbound.get(req.requestId)
      if (!current || current.version !== req.version) return false
      current.abort(new Error('request cancelled'))
      return true
    }
    ensure(req.kind === 'request', 'service channel requires a request or cancellation')
    if (closed) return reject(req, 'closed', 'admission', false)
    const binding = native
      ? req.key === control.key && req.name === undefined
        ? control
        : undefined
      : exports.get(JSON.stringify([req.key, req.name]))
    const [major, minor] = version(req.version)
    if (!binding || !binding.methods.includes(req.method) || major !== binding.major || minor > binding.minor)
      return reject(req, 'unsupported', 'admission', false)
    if (inbound.has(req.requestId)) return reject(req, 'duplicate', 'admission', false)
    const parent = req.parentRequestId === undefined ? undefined : outbound.get(req.parentRequestId)
    if (req.parentRequestId !== undefined && !parent) return reject(req, 'unknown_parent', 'admission', false)
    const job = parent?.job
    if (native && (!job || job.ticket !== req.payload || job.used))
      return reject(req, 'invalid_ticket', 'admission', false)
    const deadline =
      parent?.deadline === undefined ? req.deadline : Math.min(parent.deadline, req.deadline ?? Infinity)
    const current = new Delivery(inbound, req, deadline, parent)
    // Transports can reuse a frame object after submitting it. From this
    // point the admission, response and cleanup use the same captured ID.
    inbound.set(current.requestId, current)
    const clear = timeout(current, deadline)
    let started = false
    try {
      if (current.aborted)
        return reject(
          current,
          parent?.cancellation.aborted ? 'cancelled' : 'deadline_exceeded',
          'admission',
          false
        )
      if (native) {
        job.used = true
        started = true
        try {
          job.value = await calls.run(current, job.run)
        } catch (error) {
          job.error = error
        } finally {
          job.done = true
        }
        return current.aborted
          ? reject(current, 'cancelled', 'execution', true)
          : reply(current, { status: 'ok', payload: null })
      }
      const n = binding.arity.get(req.method) ?? 1
      if (
        (n === 0 && req.payload !== null) ||
        (n > 1 && (!Array.isArray(req.payload) || req.payload.length !== n))
      )
        return reject(current, 'invalid_payload', 'admission', false)
      const args = n === 0 ? [] : n === 1 ? [req.payload] : req.payload
      const service = provider.get(binding.local)
      if (expectedProvider !== undefined && (service?.[symbols.original] ?? service) !== expectedProvider)
        return reject(current, 'revoked', 'admission', false)
      const fn = service?.[req.method]
      if (typeof fn !== 'function') return reject(current, 'unavailable', 'admission', false)
      started = true
      const payload = await calls.run(current, () => Reflect.apply(fn, service, args))
      if (current.aborted) return reject(current, 'cancelled', 'execution', true)
      return reply(current, { status: 'ok', payload: payload === undefined ? null : payload })
    } catch (error) {
      const detail = started && !current.aborted && publicFailure(error)
      if (detail) return reply(current, { status: 'error', error: detail })
      return reject(
        current,
        current.aborted ? 'cancelled' : 'service_error',
        started ? 'execution' : 'admission',
        started
      )
    } finally {
      clear?.()
      inbound.delete(current.requestId)
      job?.completion?.resolve()
      settled()
    }
  }
  async function invoke(binding, method, payload, options = {}, job) {
    ensure(!closed, 'channel closed')
    const parent = calls.getStore()
    const nested = parent?.channel === inbound
    if (job && nested)
      throw new ChannelError({
        code: 'would_deadlock',
        message: 'recursive admission to the same local route',
        stage: 'admission',
        started: false,
      })
    ensure(!nested || inbound.get(parent.requestId) === parent, 'parent request ended')
    const requestId = randomUUID()
    const deadline =
      options.deadline === undefined
        ? parent?.deadline
        : Math.min(options.deadline, parent?.deadline ?? Number.MAX_SAFE_INTEGER)
    if (options.deadline !== undefined) ensure(count(options.deadline), 'invalid deadline')
    const request = validateEnvelope({
      protocolVersion,
      ...local,
      kind: 'request',
      version: binding.contract,
      requestId,
      key: binding.key,
      method,
      payload,
      ...(nested && { parentRequestId: parent.requestId }),
      ...(binding.name !== undefined && { name: binding.name }),
      ...(deadline !== undefined && { deadline }),
    })
    const upstream =
      options.signal && parent
        ? AbortSignal.any([options.signal, parent.signal])
        : (options.signal ?? parent?.signal)
    upstream?.throwIfAborted()
    const cancellation = new Cancellation()
    const listener = upstream && addAbortListener(upstream, () => cancellation.abort(upstream.reason))
    const clear = timeout(cancellation, deadline)
    try {
      if (cancellation.aborted) cancellation.signal.throwIfAborted()
      cancellation.cancel = () => {
        // A cancellation is never proof of completion. Only send one
        // if the original request has actually reached the transport.
        const frame = { protocolVersion, ...local, kind: 'cancel', version: binding.contract, requestId }
        Promise.resolve()
          .then(() => send(frame))
          .catch(() => {})
      }
      outbound.set(requestId, { cancellation, deadline, job })
      const response = validateEnvelope(await send(request))
      ensure(
        same(response, peer) &&
          response.kind === 'response' &&
          response.requestId === requestId &&
          response.version === binding.contract,
        'response mismatch'
      )
      if (response.status === 'error') throw remoteFailure(response.error)
      if (cancellation.aborted) cancellation.signal.throwIfAborted()
      return response.payload
    } finally {
      cancellation.cancel = undefined
      outbound.delete(requestId)
      settled()
      // A broken transport can end the parent before the JS callback. Only
      // this exceptional path needs a separate completion promise.
      if (job?.used && !job.done) await (job.completion = Promise.withResolvers()).promise
      clear?.()
      listener?.[Symbol.dispose]()
    }
  }
  function release() {
    if (closing) return closing
    closed = true
    closing = Promise.resolve().then(async () => {
      if (inbound.size || outbound.size) {
        drained = Promise.withResolvers()
        for (const call of inbound.values()) call.abort(new Error('channel closed'))
        for (const { cancellation } of outbound.values()) cancellation.abort(new Error('channel closed'))
        await drained.promise
      }
      const results = await Promise.allSettled(
        removals.reverse().map((remove) => Promise.resolve().then(remove))
      )
      const failures = results.filter((r) => r.status === 'rejected')
      if (failures.length)
        throw new AggregateError(
          failures.map((r) => r.reason),
          'channel cleanup failed'
        )
    })
    return closing
  }
  try {
    for (const binding of imports.values()) {
      if (native) {
        removals.push(ctx.provide(binding.local, nativeProxy(provider, binding, invoke)))
        continue
      }
      const proxy = Object.create(null)
      for (const method of binding.methods) {
        // Arity is a local adapter rule. A single array parameter is never
        // confused with multiple arguments or with transport options.
        const n = binding.arity.get(method) ?? 1
        proxy[method] = async (...args) => {
          ensure(args.length === n || args.length === n + 1, 'invalid argument count')
          const options = args.length === n ? {} : (args.pop() ?? {})
          exact(options, [], ['signal', 'deadline'])
          const value = n === 0 ? null : n === 1 ? args[0] : args
          return invoke(binding, method, value, options)
        }
      }
      removals.push(ctx.provide(binding.local, proxy))
    }
    ctx.effect(() => release, 'AIOS service channel')
  } catch (error) {
    closed = true
    for (const remove of removals.reverse()) Promise.resolve(remove()).catch(() => {})
    throw error
  }
  return Object.freeze({ receive, close: release })
}
