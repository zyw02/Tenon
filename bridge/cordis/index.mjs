// Host-side adapter. Only the application names plugin implementations.
// A controller sends a target of approved aliases and JSON configuration.
import { isDeepStrictEqual } from 'node:util'
import { bindChannel, createHost } from '../../sdk/cordis/index.mjs'
import { Link, check, control, inbox, reply, tag, valid } from './stream.mjs'
import { Events } from './events.mjs'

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
      for (const offer of plugin.exports) active.set(offer.lease, { plugin, offer })
    }
    const { topics, changed } = this.#events.publish(this.#local)
    if (this.#revision && !changed && active.size === this.#active.size &&
        [...active.keys()].every(k => this.#active.has(k))) return
    const services = [...active.values()].map(it => it.offer)
    this.link.write(tag.catalog, ++this.#revision, 0,
      { plugins: [...this.#policy.keys()], services, topics })
    this.#active = active
  }
  async #dispose(plugin) {
    if (plugin.closing) return plugin.closing
    plugin.controller.abort()
    plugin.closing = (async () => {
      try { await plugin.channel?.close() } finally { await plugin.host.close() }
    })().finally(() => this.#live.delete(plugin))
    return plugin.closing
  }
  async #stage(row, config, input, leases) {
    check(this.#live.size < this.#policy.size * 2 + this.link.limit, 'too many retiring plugins')
    const host = createHost(this.#options.host)
    const plugin = { host, input, leases, exports: [], calls: 0, controller: new AbortController() }
    this.#live.add(plugin)
    try {
      const local = this.#events.bind(plugin, row)
      plugin.channel = bindChannel(local.ctx, {
        local: this.link.local, peer: this.link.peer, inject: local.inject, provide: local.provide,
        send: async msg => this.link.send(msg,
          this.#events.lease(plugin, msg) ?? leases.get(service(msg.key, msg.name))),
      })
      await row.activate(host, config, plugin.controller.signal)
      check(!this.link.closed, 'closed during activation')
      local.install?.()
      for (const api of row.provide ?? []) {
        const implementation = host.ctx.get(api.local ?? api.key)
        check(implementation && api.methods.every(m => typeof implementation[m] === 'function'),
          'factory did not implement the declared service')
        plugin.exports.push({
          ...describe(api), path: [this.link.local.source], lease: ++this.#lease,
        })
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
          const plugin = await this.#stage(row, config, input, leases)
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
    this.#publish()
    for (const [alias, old] of previous) {
      if (old === next.get(alias)) continue
      old.retired = true
      if (!old.calls) await this.#dispose(old)
    }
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
    const slot = this.#active.get(lease)
    const size = data.length + 17
    const reject = code => this.link.result(number, lease, req, reply(this.link.local, req, code))
    const plugin = lease === inbox ? this.#events.resolve(req) : slot?.plugin
    if (!plugin || (slot && (slot.offer.key.service !== req.key ||
        slot.offer.key.name !== (req.name ?? null)))) return reject('revoked')
    if (this.#calls.has(req.requestId)) throw new Error('duplicate request')
    if (this.#calls.size >= this.link.limit || this.#cost + size > this.link.budget)
      return reject('queue_full')
    this.#cost += size
    plugin.calls++
    this.#calls.set(req.requestId, { number, lease, plugin, version: req.version })
    plugin.channel.receive(req)
      .then(response => this.link.result(number, lease, req, response))
      .finally(() => {
        this.#calls.delete(req.requestId)
        this.#cost -= size
        plugin.calls--
        if (plugin.retired && !plugin.calls) return this.#dispose(plugin)
      }).catch(e => this.link.fail(e))
  }
  #read(kind, number, lease, data) {
    if (kind === tag.hello) {
      this.#publish()
      this.#timer = setTimeout(() => this.link.fail(new Error('no activation receipt')), this.link.timeout)
    } else if (kind === tag.notify) {
      this.#events.notify(number, data)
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
