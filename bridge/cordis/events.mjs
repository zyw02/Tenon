// Typed, opt-in forwarding through the same authenticated service channel.
// Each topic has at most one receiving Cordis root. It can contain many
// listeners. Cordis owns their ordering, filtering and disposal.
import { randomUUID } from 'node:crypto'
import { decodeEnvelope, encodeEnvelope, protocolVersion, symbols, validateEnvelope } from '../../sdk/cordis/index.mjs'
import { check, inbox, tag, valid } from './stream.mjs'

const internal = 'bridge.inbox'
const paths = Object.freeze({ name: 'bridge.paths', major: 1, minor: 0, mode: 'emit' })
const fromPeer = Symbol('incoming event')
const receiver = Object.freeze({ [fromPeer]: true })
const modes = ['emit', 'parallel', 'serial', 'waterfall', 'bail']

function parse({ name, mode, version }) {
  check(valid(name) && !name.startsWith('internal/') && name !== paths.name && modes.includes(mode) &&
    typeof version === 'string' && /^(0|[1-9]\d{0,4})\.(0|[1-9]\d{0,4})$/.test(version),
  'invalid public event contract')
  const [major, minor] = version.split('.').map(Number)
  check(major <= 65535 && minor <= 65535, 'invalid event version')
  return { name, mode, major, minor }
}

function supports(offer, topic) {
  return offer && offer.mode === topic.mode && offer.major === topic.major && offer.minor >= topic.minor
}

export function eventScope(ctx, isClosed) {
  const bus = ctx.events[symbols.original] ?? ctx.events
  const events = Object.create(bus)
  for (const method of ['on', 'once', 'dispatch', ...modes]) {
    events[method] = function (...args) {
      check(!isClosed(), 'plugin is unloaded')
      return bus[method].apply(this, args)
    }
  }
  return ctx.extend({ events })
}

// Cordis cannot indicate a stop with these three values. A remote Rust
// listener that explicitly stopped must not accidentally permit later hooks.
function decision(result) {
  if (result?.action === 'continue') {
    check(Object.keys(result).length === 1, 'invalid continue decision')
    return
  }
  check(result?.action === 'stop' && result.value != null && result.value !== false,
    'cannot represent this stop value in Cordis serial')
  return result.value
}

export class Events {
  #link
  #plans = new Map()
  #receivers = new Map()
  #grants = new Map()
  #targets = new Map()
  #next = new Map()
  #sent = 0
  #received = 0

  constructor(link, policy) {
    this.#link = link
    for (const row of policy.values()) {
      const send = (row.sendEvents ?? []).map(parse)
      const receive = (row.receiveEvents ?? []).map(parse)
      const names = new Map()
      for (const item of send) {
        // A JS caller cannot synchronously wait for a network response
        // on the event loop that must service that same response.
        check(item.mode !== 'bail', 'a Cordis peer cannot initiate synchronous remote bail')
        check(!names.has(item.name), 'duplicate local sender')
        names.set(item.name, item)
      }
      for (const item of receive) {
        const outgoing = names.get(item.name)
        check(!this.#grants.has(item.name) && (!outgoing || supports(outgoing, item) && supports(item, outgoing)),
          'duplicate or inconsistent event grant')
        this.#grants.set(item.name, item)
      }
      for (const api of [...(row.provide ?? []), ...(row.inject ?? [])]) {
        check(api.key !== internal && api.local !== internal, 'reserved event service')
      }
      if (send.length || receive.length) this.#plans.set(row, { send, receive })
    }
  }

  // Publish only mounted roots. The table is replaced even when a change
  // leaves the topic contracts unchanged but changes their owning root.
  publish(plugins) {
    const now = new Map()
    for (const plugin of plugins.values()) {
      if (!plugin.events) continue
      plugin.events.active = true
      for (const topic of plugin.events.receive) now.set(topic.name, { plugin, topic })
    }
    const changed = now.size !== this.#receivers.size ||
      [...now].some(([name, entry]) => this.#receivers.get(name)?.topic !== entry.topic)
    this.#receivers = now
    const topics = [...now.values()].map(entry => entry.topic)
    if (this.#plans.size) topics.push(paths)
    return { changed, topics }
  }

  catalog(topics, listeners = []) {
    const offered = new Map()
    const add = (topic, path) => {
      const { name, major, minor, mode } = topic
      check(valid(name) && name !== paths.name && modes.includes(mode) &&
        [major, minor].every(n => Number.isInteger(n) && n >= 0 && n <= 65535),
      'invalid event advertisement')
      if (!offered.has(name)) offered.set(name, [])
      offered.get(name).push({ topic, path })
    }
    let extended = false
    for (const topic of topics) {
      if (topic.name === paths.name) {
        check(!extended && supports(topic, paths) && topic.minor === 0, 'invalid path capability')
        extended = true
      } else {
        check(!offered.has(topic.name), 'duplicate event advertisement')
        add(topic, [this.#link.remote])
      }
    }
    check(Array.isArray(listeners) && listeners.length <= 4096 &&
      (extended || !listeners.length), 'unnegotiated listener catalog')
    for (const { topic, path } of listeners) {
      check(Array.isArray(path) && path.length >= 2 && path.length <= 8 && path.every(valid) &&
        new Set(path).size === path.length && !path.includes(this.#link.local.source) &&
        path.at(-1) === this.#link.remote, 'invalid listener path')
      add(topic, path)
    }
    for (const list of offered.values()) list.sort((a, b) => a.path.length - b.path.length ||
      Buffer.compare(Buffer.from(a.path.join('\0')), Buffer.from(b.path.join('\0'))))
    // Snapshot once per catalog. A dispatch uses one shortest compatible
    // path per origin, even when the same listener is visible via two relays.
    const targets = new Map()
    for (const plan of this.#plans.values()) {
      for (const item of plan.send) {
        const byOrigin = new Map()
        for (const { topic, path } of offered.get(item.name) ?? []) {
          if (supports(topic, item) && !byOrigin.has(path[0]))
            byOrigin.set(path[0], path.slice(0, -1))
        }
        if (byOrigin.size) targets.set(item, [...byOrigin.values()])
      }
    }
    this.#targets = targets
  }

  #owner(msg, notify) {
    validateEnvelope(msg)
    const peer = this.#link.peer
    check(msg.source === peer.source && msg.scopeId === peer.scopeId && msg.revision === peer.revision,
      'event identity mismatch')
    const hook = msg.kind === 'hook'
    if (hook ? !['serial', 'waterfall', 'bail'].includes(msg.phase) || notify :
      msg.kind !== 'event' || notify !== Object.hasOwn(msg, 'sequence')) return
    const name = hook ? msg.hook : msg.topic
    const mode = hook ? msg.phase : notify ? 'emit' : 'parallel'
    const [major, minor] = msg.version.split('.').map(Number)
    if (supports(this.#grants.get(name), { mode, major, minor })) {
      // A notification sent before a withdrawal can reach a removed root.
      // Consume its sequence without dispatching into a disposed application.
      return this.#receivers.get(name)?.plugin ?? null
    }
  }

  notify(number, bytes) {
    const msg = decodeEnvelope(bytes)
    check(number === this.#received + 1 && msg.sequence === number, 'out of order notification')
    const owner = this.#owner(msg, true)
    check(owner !== undefined, 'ungranted notification')
    this.#received = number
    if (!owner) return
    return {
      owner,
      async dispatch() {
        const ctx = owner.host.ctx
        // Resolve as emit, including its filters and internal observation,
        // but retain the callbacks' completion for withdrawal of this row.
        const args = [receiver, msg.topic, msg.payload]
        const callbacks = ctx.events.dispatch('emit', args)
        const results = await Promise.allSettled(callbacks.map(async callback => callback(...args)))
        for (const result of results) {
          if (result.status === 'rejected') ctx.logger.error(result.reason)
        }
      },
    }
  }

  // A return to next() needs both a live ticket and the actual outer call.
  resolve(req) {
    if (req.key !== internal || req.name !== this.#link.remote) return
    if (req.method === 'deliver') return this.#owner(req.payload, false)
    if (req.method !== 'proceed' || !req.parentRequestId) return
    const entry = this.#next.get(req.payload)
    if (entry && entry.parent === req.parentRequestId) return entry.plugin
  }

  bind(plugin, row) {
    const bus = this
    const ctx = plugin.host.ctx
    const { inject = [], provide = [] } = row
    const plan = this.#plans.get(row)
    if (!plan) return { ctx, inject, provide }
    const { send, receive } = plan
    const link = this.#link
    const side = plugin.events = { receive, active: false }
    let proxy
    const calls = this.#next
    const listener = {
      async deliver(msg) {
        if (msg.kind === 'event') {
          await ctx.parallel(receiver, msg.topic, msg.payload)
          return null
        }
        if (msg.phase === 'serial' || msg.phase === 'bail') {
          const value = msg.phase === 'bail' ? ctx.bail(receiver, msg.hook, msg.payload)
            : await ctx.serial(receiver, msg.hook, msg.payload)
          check(typeof value?.then !== 'function', 'bail requires synchronous handlers')
          return value === undefined ? { action: 'continue' } : { action: 'stop', value }
        }
        return ctx.waterfall(receiver, msg.hook, msg.payload, () => proxy.proceed(msg.requestId))
      },
      proceed(ticket) {
        const entry = calls.get(ticket)
        check(entry && entry.plugin === plugin, 'continuation already used')
        calls.delete(ticket)
        return entry.next()
      },
    }

    // Reuse the SDK parent/child, cancellation and reply logic. The inbox
    // never becomes a plugin-visible service or an ordinary advertised lease.
    const binding = (items, name, a, b) => {
      const methods = [...(a ? ['deliver'] : []), ...(b ? ['proceed'] : [])]
      return methods.length ? [...items, { key: internal, version: '1.0', name, methods }] : items
    }
    const asyncMode = t => t.mode !== 'emit'
    const waterfall = t => t.mode === 'waterfall'
    const forward = (item, route, payload, next) => {
      const h = { ...link.local, protocolVersion, version: item.major + '.' + item.minor, payload }
      const routed = msg => route.length ? { ...msg, route } : msg
      if (item.mode === 'emit') {
        const sequence = this.#sent + 1
        const message = { ...h, kind: 'event', topic: item.name, sequence }
        const text = encodeEnvelope(message)
        link.write(tag.notify, sequence, 0, route.length ? routed(message) : text)
        this.#sent = sequence
        return
      }
      if (item.mode === 'parallel') return proxy.deliver(routed({ ...h, kind: 'event', topic: item.name }))
      const requestId = randomUUID()
      const msg = { ...h, kind: 'hook', hook: item.name, phase: item.mode, requestId }
      if (item.mode === 'serial') return proxy.deliver(routed(msg)).then(decision)
      check(typeof next === 'function', 'async waterfall requires next')
      calls.set(requestId, { plugin, next })
      return proxy.deliver(routed(msg)).finally(() => calls.delete(requestId))
    }
    const dispatch = (item, routes, payload, next) => {
      if (routes.length === 1) return forward(item, routes[0], payload, next)
      if (item.mode === 'emit') {
        for (const path of routes) forward(item, path, payload)
        return
      }
      if (item.mode === 'waterfall') {
        const chain = routes.reduceRight((step, path) =>
          () => forward(item, path, payload, step), next)
        return chain()
      }
      if (item.mode === 'parallel') {
        return Promise.allSettled(routes.map(async path => forward(item, path, payload)))
          .then(results => {
            const rejected = results.filter(r => r.status === 'rejected')
            if (rejected.length) throw new AggregateError(rejected.map(r => r.reason))
          })
      }
      return (async () => {
        for (const path of routes) {
          const result = await forward(item, path, payload)
          if (result !== undefined) return result
        }
      })()
    }
    return {
      ctx: {
        get: name => name === internal ? listener : ctx.get(name),
        effect: (...args) => ctx.effect(...args),
        provide(name, value) {
          if (name !== internal) return ctx.provide(name, value)
          proxy = value
          return () => { proxy = undefined }
        },
      },
      inject: binding(inject, link.local.source, send.some(asyncMode), receive.some(waterfall)),
      provide: binding(provide, link.remote, receive.some(asyncMode), send.some(waterfall)),
      install() {
        for (const item of send) {
          ctx.on(item.name, function (...args) {
            const wrap = item.mode === 'waterfall'
            const routes = bus.#targets.get(item)
            if (this?.[fromPeer] || !side.active || link.closed || !routes)
              return wrap ? args.at(-1)() : undefined
            check(args.length === (wrap ? 2 : 1), 'expected one JSON event payload')
            return dispatch(item, routes, args[0], args[1])
          })
        }
      },
    }
  }

  lease(plugin, request) {
    if (request.key !== internal) return
    if (request.method === 'deliver' && request.payload?.phase === 'waterfall') {
      const entry = this.#next.get(request.payload.requestId)
      check(entry && entry.plugin === plugin && !entry.parent, 'inactive waterfall')
      entry.parent = request.requestId
    }
    return inbox
  }
}
