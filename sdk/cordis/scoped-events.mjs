// Optional index for DSH's scoped dispatch snapshots. The adapter owns this
// root. Cordis retains its original listener list, filters and disposers.
// Never modify a dependency's prototype, a plugin, or a listener record.
import { symbols } from '@deepseek-ai/cordis'

class ScopeIndex {
  constructor(scope) {
    this.scope = scope
    this.order = new WeakMap()
    this.groups = new WeakMap()
    this.shared = []
    this.first = this.last = 0
  }
  add(hook, order) {
    const tag = hook.global ? undefined : this.scope.scopeOf(hook.ctx)
    let group = this.shared
    if (tag !== undefined) {
      group = this.groups.get(tag)
      if (!group) this.groups.set(tag, (group = []))
    }
    // Removal belongs to the original Cordis fiber. A cached candidate
    // must not retain a detached listener, callback, context or plugin.
    group.push(new WeakRef(hook))
    this.order.set(hook, order)
  }
  candidates(hooks, receiver) {
    // Cordis 4.2.1 only prepends, appends or removes listeners. Each new
    // listener therefore lies before the first survivor or after the last.
    // Each live listener is indexed once between compactions.
    let i = 0
    while (i < hooks.length && !this.order.has(hooks[i])) ++i
    this.first -= i
    for (let j = 0; j < i; ++j) this.add(hooks[j], this.first + j)
    i = hooks.length
    while (i > 0 && !this.order.has(hooks[i - 1])) --i
    for (; i < hooks.length; ++i) this.add(hooks[i], ++this.last)
    const selected = []
    let previous = -Infinity,
      sorted = true
    const collect = (group) => {
      if (!group) return
      let active = 0
      for (const item of group) {
        const hook = item.deref()
        if (!hook || hook.removed) continue
        group[active++] = item
        const order = this.order.get(hook)
        if (order < previous) sorted = false
        previous = order
        selected.push(hook)
      }
      group.length = active
    }
    collect(this.shared)
    for (const key of this.scope.scopeChainOf(this.scope.carrierKeyOf(receiver)))
      collect(this.groups.get(key))
    // Most snapshots contain just one scope in registration order.
    // Reorder only if prepends or mixed groups interleaved listeners.
    if (!sorted) selected.sort((a, b) => this.order.get(a) - this.order.get(b))
    return selected
  }
}

export function installScopeIndex(ctx, options) {
  const { scope, topics } = options
  if (
    !Array.isArray(topics) ||
    !topics.length ||
    !topics.every((t) => typeof t === 'string' && t.trim() && !t.startsWith('internal/')) ||
    !['scopeOf', 'scopeChainOf', 'carrierKeyOf', 'isScopeCarrier'].every(
      (k) => typeof scope?.[k] === 'function'
    )
  ) {
    throw new TypeError('expected scoped event topics and the native DSH scope API')
  }
  const enabled = new Set(topics)
  const tables = new WeakMap()
  const bus = ctx.events[symbols.original]
  if (!bus || !bus._hooks || typeof bus.dispatch !== 'function')
    throw new TypeError('unsupported Cordis event service')
  const events = Object.create(bus)
  events.dispatch = function (type, args) {
    const receiver = args[0],
      name = args[1]
    const hooks = enabled.has(name) && bus._hooks[name]
    // A dispatch observer may mutate the original list before filtering.
    // Retain the native path in that case, and for all opaque receivers.
    if (
      type !== 'emit' ||
      !hooks ||
      hooks.length < 8 ||
      bus._hooks['internal/dispatch']?.length ||
      !scope.isScopeCarrier(receiver)
    )
      return bus.dispatch.call(this, type, args)
    let index = tables.get(hooks)
    if (!index || index.last - index.first > hooks.length * 2) {
      index = new ScopeIndex(scope)
      tables.set(hooks, index)
    }
    // Use a temporary view only for this snapshot. The native implementation
    // still runs the original filter, checks removals and binds the receiver.
    const snapshot = Object.create(bus)
    snapshot._hooks = { [name]: index.candidates(hooks, receiver) }
    return bus.dispatch.call(snapshot, type, args)
  }
  ctx.events = events
}
