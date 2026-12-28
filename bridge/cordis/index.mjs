// Host-side adapter. Only the application names plugin implementations.
// A controller sends a target of approved aliases and JSON configuration.
import { isDeepStrictEqual } from 'node:util'
import { bindChannel, createHost, symbols } from '../../sdk/cordis/index.mjs'
import { createHostAt } from '../../sdk/cordis/host.mjs'
import { Link, check, control, inbox, reply, tag, valid } from './stream.mjs'
import { Events, eventScope } from './events.mjs'

const service = (key, name) => JSON.stringify([key, name ?? null])
function describe(contract) {
  const { key, name, methods, arity = {} } = contract
  const version = contract.version ?? contract.minVersion
  check(typeof version === 'string' && /^\d{1,5}\.\d{1,5}$/.test(version), 'invalid service version')
  const [major, minor] = version.split('.').map(Number)
  check(valid(key) && (!name || valid(name)) && major <= 65535 && minor <= 65535 &&
    methods.length && methods.every(valid) && new Set(methods).size === methods.length,
  'invalid service declaration')
  return {
    key: { service: key, name: name ?? null, major }, minor,
    methods: Object.fromEntries(methods.map(m => [m, arity[m] ?? 1])),
  }
}
function offersFor(contracts, available) {
  const leases = new Map()
  for (const contract of contracts) {
    const address = service(contract.key, contract.name)
    const item = available.get(address)
    const spec = describe(contract)
    if (!item || item.key.major !== spec.key.major || item.minor < spec.minor ||
      Object.entries(spec.methods).some(([m, n]) => item.methods[m] !== n)) return undefined
    leases.set(address, item.lease)
  }
  return leases
}

function exportInstance(ctx, { local, methods }) {
  const implementation = ctx.get(local)
  if (implementation && methods.every(method => typeof implementation[method] === 'function')) {
    return implementation[symbols.original] ?? implementation
  }
}

class Runtime {
  #events
  #policy
  #options
  #local = new Map()
  #active = new Map()
  #live = new Set()
  #calls = new Map()
  #offered = new Map()
  #highest = 0
  #requested = {}
  #waiting = []
  #revision = 0
  #received = 0
  #desired = 0
  #confirmed = 0
  #lease = 0
  #inflight = 0
  #cost = 0
  #queued = 0
  #bytes = 0
  #control = Promise.resolve()
  #ack = false
  #timer
  constructor(socket, options) {
    this.link = new Link(socket, options)
    this.#options = options
    this.#policy = new Map(Object.entries(options.plugins))
    this.#events = new Events(this.link, this.#policy)
    const addresses = new Set()
    for (const [alias, row] of this.#policy) {
      check(valid(alias) && typeof row.activate === 'function' && typeof row.configure === 'function',
        'expected approved plugin, configuration validator and factory')
      for (const api of row.provide ?? []) {
        describe(api)
        const key = service(api.key, api.name)
        check(!addresses.has(key), 'duplicate local service')
        addresses.add(key)
      }
      for (const api of row.inject ?? []) describe(api)
    }
  }
  #publish() {
    const active = new Map()
    for (const plugin of this.#local.values()) {
      for (const { live } of plugin.exports) {
        if (live) active.set(live.offer.lease, { plugin, ...live })
      }
    }
    const { topics, changed } = this.#events.publish(this.#local)
    if (this.#revision && !changed && active.size === this.#active.size &&
        [...active.keys()].every(k => this.#active.has(k))) return
    const services = [...active.values()].map(it => it.offer)
    this.link.write(tag.catalog, ++this.#revision, 0,
      { plugins: [...this.#policy.keys()], services, topics })
    this.#active = active
  }
  #updateExports(plugin) {
    let changed = false
    for (const slot of plugin.exports) {
      const instance = exportInstance(plugin.host.ctx, slot)
      if (slot.live?.instance === instance) continue
      slot.live = instance === undefined ? undefined : {
        instance,
        offer: { ...slot.shape, path: [this.link.local.source], lease: ++this.#lease },
      }
      changed = true
    }
    return changed
  }
  #refresh(plugin) {
    if (!this.link.closed && this.#local.get(plugin.alias) === plugin && this.#updateExports(plugin)) {
      this.#publish()
    }
  }
  async #dispose(plugin) {
    if (plugin.closing) return plugin.closing
    plugin.cleaning = true
    plugin.controller.abort()
    plugin.closing = (async () => {
      try { await plugin.app?.close() } finally {
        // The root owns the transport and the opt-in event hooks. Keep it
        // alive through the child application's awaited cleanup actions.
        plugin.closed = true
        if (plugin.events) plugin.events.active = false
        try { await plugin.channel?.close() } finally { await plugin.host.close() }
      }
    })().finally(() => this.#live.delete(plugin))
    return plugin.closing
  }
  #retire(plugin) {
    const quiet = plugin.calls ? (plugin.drained = Promise.withResolvers()).promise : Promise.resolve()
    return quiet.then(() => this.#dispose(plugin))
  }
  #reserve(plugin, bytes) {
    if (this.#inflight >= this.link.limit || this.#cost + bytes > this.link.budget) return false
    this.#inflight++
    this.#cost += bytes
    plugin.calls++
    return true
  }
  #release(plugin, bytes) {
    this.#inflight--
    this.#cost -= bytes
    if (--plugin.calls === 0) plugin.drained?.resolve()
  }
  async #stage(alias, row, config, input, leases) {
    check(this.#live.size < this.#policy.size * 2 + this.link.limit, 'too many retiring plugins')
    const host = createHost(this.#options.host)
    const exports = (row.provide ?? []).map(api => ({
      local: api.local ?? api.key, methods: api.methods, shape: describe(api),
    }))
    const plugin = { alias, host, input, leases, exports, calls: 0, controller: new AbortController() }
    this.#live.add(plugin)
    try {
      const local = this.#events.bind(plugin, row)
      plugin.channel = bindChannel(local.ctx, {
        local: this.link.local, peer: this.link.peer, inject: local.inject, provide: local.provide,
        send: async msg => {
          const event = this.#events.lease(plugin, msg)
          check(!plugin.cleaning || msg.kind !== 'request' || event === inbox,
            'plugin is unloading')
          return this.link.send(msg, event ?? leases.get(service(msg.key, msg.name)))
        },
      })
      await host.activate(async ctx => {
        plugin.app = createHostAt(eventScope(ctx, () => plugin.closed))
        await row.activate(plugin.app, config, plugin.controller.signal)
      }, undefined, alias)
      check(!this.link.closed, 'closed during activation')
      local.install?.()
      for (const slot of exports) {
        check(exportInstance(host.ctx, slot) !== undefined, 'factory did not implement the declared service')
      }
      if (exports.length) {
        const names = new Set(exports.map(slot => slot.local))
        const changed = name => {
          if (!names.has(name)) return
          try { this.#refresh(plugin) } catch (error) { this.link.fail(error) }
        }
        host.ctx.on('internal/service', changed, { global: true })
        host.ctx.on('internal/set', (_ctx, name, _value, _error, next) => {
          try { return next() } finally { changed(name) }
        }, { global: true })
      }
      return plugin
    } catch (error) {
      await this.#dispose(plugin)
      throw error
    }
  }
  async #select(rows) {
    const waiting = [], next = new Map(), staged = []
    try {
      check(rows && typeof rows === 'object' && !Array.isArray(rows), 'invalid selection')
      const plans = Object.entries(rows).map(([alias, input]) => {
        const row = this.#policy.get(alias)
        check(row, 'plugin not granted')
        const config = row.configure(structuredClone(input))
        return { alias, input, config, row, leases: offersFor(row.inject ?? [], this.#offered) }
      })
      for (const { alias, input, config, row, leases } of plans) {
        if (!leases) {
          waiting.push(alias)
          continue
        }
        const old = this.#local.get(alias)
        if (old && isDeepStrictEqual(old.input, input) && isDeepStrictEqual(leases, old.leases)) {
          next.set(alias, old)
        } else {
          const plugin = await this.#stage(alias, row, config, input, leases)
          staged.push(plugin)
          next.set(alias, plugin)
        }
      }
    } catch (error) {
      await Promise.all(staged.map(p => this.#dispose(p)))
      throw error
    }
    const previous = this.#local
    this.#local = next
    this.#requested = rows
    // Allocate only when publishing. During asynchronous staging another
    // live row can refresh and advertise leases ahead of this selection.
    for (const plugin of next.values()) this.#updateExports(plugin)
    this.#publish()
    const unloaded = []
    for (const [alias, old] of previous) {
      if (old === next.get(alias)) continue
      const retired = this.#retire(old)
      // An explicit unload receipt guarantees that cleanup has completed.
      // A replacement may keep draining the prior activation after its receipt.
      if (!Object.hasOwn(rows, alias) || !old.calls) unloaded.push(retired)
      else retired.catch(error => this.link.fail(error))
    }
    await Promise.all(unloaded)
    this.#waiting = waiting
  }

  async #catalog(number, data) {
    if (number <= this.#received) return
    const seen = new Set()
    const available = new Map()
    let high = this.#highest
    const catalog = control(data)
    this.#events.catalog(catalog.topics, catalog.listeners)
    for (const offer of catalog.services) {
      const key = service(offer.key.service, offer.key.name)
      const { lease, path } = offer
      check(valid(offer.key.service) && !available.has(key) && !seen.has(lease) &&
        Number.isSafeInteger(lease) && lease > 0 &&
        (lease > this.#highest || isDeepStrictEqual(this.#offered.get(key), offer)) &&
        Array.isArray(path) && path.length <= 8 && path.every(valid) &&
        path.at(-1) === this.link.remote && !path.includes(this.link.local.source) &&
        new Set(path).size === path.length, 'invalid service advertisement')
      high = Math.max(high, lease)
      seen.add(lease)
      available.set(key, offer)
    }
    this.#highest = high
    this.#offered = available
    if (!this.#received) this.link.write(tag.desired, 1, 0, {})
    this.#received = number
    const previous = this.#waiting
    await this.#select(this.#requested)
    if (this.#confirmed && !isDeepStrictEqual(previous, this.#waiting)) {
      this.link.write(tag.ack, this.#confirmed, 0, { accepted: true, waiting: this.#waiting })
    }
  }

  async #apply(kind, number, data) {
    if (this.link.closed) return
    if (kind === tag.catalog) return this.#catalog(number, data)
    check(this.#received, 'missing initial service catalog')
    if (kind === tag.ack) {
      const ack = control(data)
      check(number === 1 && !this.#ack && ack.accepted === true && ack.waiting?.length === 0,
        'unexpected activation receipt')
      this.#ack = true
      clearTimeout(this.#timer)
      return
    }
    check(kind === tag.desired, 'unsupported control message')
    if (number <= this.#desired) return
    this.#desired = number
    const rows = control(data)
    const previous = this.#local
    try {
      await this.#select(rows)
    } catch (error) {
      // A rollback is possible only before publication. Disconnect if
      // cleanup or transmission failed after publishing the new selection.
      if (this.#local !== previous) throw error
      this.link.write(tag.ack, number, 0, { accepted: false, waiting: [] })
      return
    }
    this.#confirmed = number
    this.link.write(tag.ack, number, 0, { accepted: true, waiting: this.#waiting })
  }

  #call(number, lease, data) {
    const req = this.link.decode(data, 'request')
    const previous = this.#active.get(lease)
    // Direct ctx.set does not notify. Revalidate before admitting a call on
    // that lease, including a replacement made from outside an inbound call.
    if (previous) this.#refresh(previous.plugin)
    const slot = this.#active.get(lease)
    const size = data.length + 17
    const reject = code => this.link.result(number, lease, req, reply(this.link.local, req, code))
    const plugin = lease === inbox ? this.#events.resolve(req) : slot?.plugin
    if (!plugin || (slot && (slot.offer.key.service !== req.key ||
        slot.offer.key.name !== (req.name ?? null)))) return reject('revoked')
    if (this.#calls.has(req.requestId)) throw new Error('duplicate request')
    if (!this.#reserve(plugin, size)) return reject('queue_full')
    this.#calls.set(req.requestId, { number, lease, plugin, version: req.version })
    plugin.channel.receive(req, slot?.instance)
      .then(response => {
        this.#refresh(plugin)
        this.link.result(number, lease, req, response)
      })
      .finally(() => {
        this.#calls.delete(req.requestId)
        this.#release(plugin, size)
      }).catch(e => this.link.fail(e))
  }
  #read(kind, number, lease, data) {
    if (kind === tag.hello) {
      this.#publish()
      this.#timer = setTimeout(() => this.link.fail(new Error('no activation receipt')), this.link.timeout)
    } else if (kind === tag.notify) {
      const notification = this.#events.notify(number, data)
      if (notification) {
        const { owner, dispatch } = notification
        const size = data.length + 17
        check(this.#reserve(owner, size), 'notification queue full')
        dispatch().finally(() => this.#release(owner, size)).catch(error => this.link.fail(error))
      }
    } else if (kind === tag.request) {
      this.#call(number, lease, data)
    } else if (kind === tag.cancel) {
      const msg = this.link.decode(data, 'cancel')
      const call = this.#calls.get(msg.requestId)
      if (!call) return
      check(call.number === number && call.lease === lease && call.version === msg.version,
        'invalid cancellation binding')
      call.plugin.channel.receive(msg).catch(e => this.link.fail(e))
    } else {
      check([tag.catalog, tag.desired, tag.ack].includes(kind), 'unsupported bridge frame')
      this.#bytes += data.length + 17
      check(++this.#queued <= 16 && this.#bytes <= this.link.budget, 'control queue full')
      // Wait for activations in order without blocking incoming replies.
      this.#control = this.#control.then(async () => {
        const alarm = setTimeout(() => this.link.fail(new Error('activation timed out')), this.link.timeout)
        try { await this.#apply(kind, number, data) } finally {
          clearTimeout(alarm)
          this.#queued--
          this.#bytes -= data.length + 17
        }
      }).catch(e => this.link.fail(e))
    }
  }
  async run() {
    try {
      await this.link.run((...args) => this.#read(...args))
    } finally {
      clearTimeout(this.#timer)
      this.link.shutdown()
      // Signal pending factories before awaiting them. Plugins must release
      // their own untracked I/O on cancellation.
      for (const plugin of this.#live) plugin.controller.abort()
      await this.#control
      const results = await Promise.allSettled([...this.#live].map(p => this.#dispose(p)))
      const errors = results.filter(r => r.status === 'rejected').map(r => r.reason)
      if (errors.length) throw new AggregateError(errors, 'plugin teardown failed')
    }
  }
}

/** Serve one pre-authenticated Rust peer. Keep separate applications on
 * separate streams. This function owns the socket until disconnect. */
export async function serveCordisPeer(socket, options) {
  try {
    return await new Runtime(socket, options).run()
  } finally {
    socket.destroy()
  }
}
