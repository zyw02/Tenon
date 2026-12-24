// A single Rust-approved channel lives in this worker for one activation.
// The fast path needs no wire ticket, extra Promise, timer, or per-call
// AbortController. Only blocked calls allocate queue links and cancellation
// listeners. JavaScript serializes counter transitions on this event loop.
import { randomUUID } from 'node:crypto'
import { performance } from 'node:perf_hooks'
import { addAbortListener } from 'node:events'

class Turn {
  constructor(channel, stop, parent, external, timeoutMs) {
    this.channel = channel
    this.stop = stop
    this.parent = parent
    this.external = external
    this.deadline = parent?.deadline
    if (timeoutMs !== null) this.deadline = Math.min(this.deadline ?? Infinity, Date.now() + timeoutMs)
    this.end =
      this.deadline === undefined ? Infinity : performance.now() + Math.max(0, this.deadline - Date.now())
  }
  // Preserve currentCall() and nested cancellation without creating an
  // unused UUID or composing signals for every successful leaf read.
  get requestId() {
    return (this.id ??= randomUUID())
  }
  get signal() {
    if (!this.combined) {
      const sources = [this.stop]
      if (this.parent) sources.push(this.parent.signal)
      if (this.external) sources.push(this.external)
      if (this.timer) sources.push(this.timer.signal)
      this.combined = AbortSignal.any(sources)
    }
    return this.combined
  }
  get expired() {
    return (
      this.deadline !== undefined &&
      (performance.now() >= this.end || Date.now() >= this.deadline || this.timer?.signal.aborted)
    )
  }
  get cancelled() {
    return this.stop.aborted || this.external?.aborted || this.parent?.signal.aborted
  }
  arm() {
    if (this.deadline === undefined) return
    this.timer = new AbortController()
    const wake = () => {
      if (this.expired) this.timer.abort(new Error('deadline exceeded'))
      else {
        this.clock = setTimeout(wake, Math.min(0x7fffffff, Math.ceil(this.end - performance.now())))
        this.clock.unref?.()
      }
    }
    wake()
  }
  clear() {
    if (this.clock !== undefined) clearTimeout(this.clock)
  }
}

// An intrusive FIFO, private to the one delegated provider. A waiter can be
// removed in constant time on cancellation or deadline expiry. There is no
// second queue on the Rust side while a delegation is active.
export class LocalGate {
  constructor(grant, calls, ErrorType) {
    this.grant = grant
    this.calls = calls
    this.ErrorType = ErrorType
    this.channel = Symbol()
    this.stop = new AbortController()
    this.head = this.tail = null
    this.stats = {
      running: 0,
      queued: 0,
      queuedBytes: 0,
      ...(grant.backpressure ? { backpressured: 0, peakBackpressured: 0 } : {}),
      peakRunning: 0,
      peakQueued: 0,
      peakQueuedBytes: 0,
      admitted: 0,
      settled: 0,
      rejected: 0,
      cancelled: 0,
      expired: 0,
    }
  }
  load() {
    return Object.freeze({ ...this.stats })
  }
  error(code, stage, started = false) {
    return new this.ErrorType({ code, message: code, stage, started })
  }
  reject(code, stage = 'admission') {
    this.stats.rejected++
    throw this.error(code, stage)
  }
  stopReason(turn, stage, started = false) {
    if (turn.expired) {
      this.stats.expired++
      return this.error('deadline_exceeded', stage, started)
    }
    this.stats.cancelled++
    return this.error('cancelled', stage, started)
  }
  unlink(entry) {
    const { prev, next } = entry
    if (prev) prev.next = next
    else this.head = next
    if (next) next.prev = prev
    else this.tail = prev
    entry.prev = entry.next = null
    if (entry.sender) this.stats.backpressured--
    else {
      this.stats.queued--
      this.stats.queuedBytes -= this.grant.entryBytes
    }
    entry.abort?.[Symbol.dispose]()
    entry.linked = false
  }
  enqueue(turn, sender) {
    // One FIFO for buffered entries and suspended calls. Arguments stay
    // on the caller's async frame until it owns a reservation.
    const w = { ...Promise.withResolvers(), prev: this.tail, next: null, linked: true, turn, sender }
    if (this.tail) this.tail.next = w
    else this.head = w
    this.tail = w
    const s = this.stats
    if (sender) {
      s.backpressured++
      s.peakBackpressured = Math.max(s.peakBackpressured, s.backpressured)
    } else {
      s.queued++
      s.queuedBytes += this.grant.entryBytes
      s.peakQueued = Math.max(s.peakQueued, s.queued)
      s.peakQueuedBytes = Math.max(s.peakQueuedBytes, s.queuedBytes)
    }
    // Route shutdown drains the queue directly. No listener per waiter on
    // the same route-wide signal.
    if (turn.external || turn.parent || turn.timer) {
      const cancel = () => {
        if (!w.linked) return
        this.unlink(w)
        w.reject(this.stopReason(turn, 'queue'))
      }
      w.abort = addAbortListener(turn.signal, cancel)
      if (turn.signal.aborted) cancel()
    }
    return w.promise
  }
  finish() {
    const s = this.stats
    s.running--
    s.settled++
    // Reserve the slot before waking the waiter. A new call cannot overtake
    // a waiting one between resolution and the next microtask.
    while (this.head && !this.stop.signal.aborted) {
      const w = this.head
      this.unlink(w)
      if (w.turn.expired || w.turn.cancelled) {
        w.reject(this.stopReason(w.turn, 'queue'))
        continue
      }
      s.running++
      s.admitted++
      w.resolve()
      break
    }
    if (!s.running) this.idle?.resolve()
  }
  async run(invoke, caller, args, external) {
    if (this.stop.signal.aborted) throw this.error('closed', 'admission')
    const parent = this.calls.getStore()
    for (let p = parent; p; p = p.parent) {
      if (p.channel === this.channel) this.reject('would_deadlock')
    }
    const s = this.stats,
      g = this.grant
    const turn = new Turn(this.channel, this.stop.signal, parent, external, g.timeoutMs)
    if (turn.cancelled || turn.expired) throw this.stopReason(turn, 'admission')
    const wait = s.running >= g.maxInFlight
    const sender =
      wait &&
      (!g.queueCapacity || s.queued >= g.queueCapacity || g.entryBytes > g.queueBytes - s.queuedBytes)
    if (sender && !g.backpressure) this.reject(g.queueCapacity ? 'queue_full' : 'busy', 'queue')
    turn.arm()
    let held = false
    try {
      if (wait) await this.enqueue(turn, sender)
      else {
        s.running++
        s.admitted++
        s.peakRunning = Math.max(s.peakRunning, s.running)
      }
      held = true
      if (turn.cancelled || turn.expired) throw this.stopReason(turn, 'queue')
      let value
      try {
        value = await this.calls.run(turn, invoke, caller, args)
      } catch (e) {
        if (turn.cancelled || turn.expired) throw this.stopReason(turn, 'execution', true)
        throw e
      }
      if (turn.cancelled || turn.expired) throw this.stopReason(turn, 'execution', true)
      return value
    } finally {
      turn.clear()
      if (held) this.finish()
    }
  }
  async close() {
    this.stop.abort(new Error('local route closed'))
    while (this.head) {
      const w = this.head
      this.unlink(w)
      w.reject(this.stopReason(w.turn, 'queue'))
    }
    if (this.stats.running) await (this.idle ??= Promise.withResolvers()).promise
  }
}
