// AIOS-Bridge/1 over a host-authenticated, ordered, full-duplex stream.
// The host owns peer authentication. No TCP listener is opened by this module.
import { decodeEnvelope, encodeEnvelope, protocolVersion } from '../../sdk/cordis/index.mjs'
import { finished } from 'node:stream/promises'

export const tag = Object.freeze({
  hello: 1, catalog: 2, desired: 3, ack: 4, request: 5, response: 6, cancel: 7,
  notify: 8, ping: 9, pong: 10, finish: 11,
})
const version = 'aios-bridge/1'
// Keep the reserved event-inbox lease exact. It cannot be represented by a
// JavaScript Number. Normal service leases remain safe JSON integers.
export const inbox = 0xffff_ffff_ffff_ffffn
const decoder = new TextDecoder('utf-8', { fatal: true })
export const control = (bytes) => JSON.parse(decoder.decode(bytes))
export function check(condition, reason) {
  if (!condition) throw new Error(reason)
}
export function valid(id) {
  return typeof id === 'string' && id.trim() === id && id.length > 0 &&
    Buffer.byteLength(id) <= 192 && !/\p{Cc}/u.test(id)
}
function integer(n) {
  check(Number.isSafeInteger(n) && n >= 0, 'invalid counter')
  return n
}
let epoch = 0
export function reply(local, req, code, started = false) {
  return {
    ...local, kind: 'response', requestId: req.requestId, version: req.version, protocolVersion,
    status: 'error', error: { code, message: code, stage: started ? 'execution' : 'admission', started },
  }
}

export class Link {
  #pending = new Map()
  #serial = 0
  #issued = 0
  #alarm
  #pulse
  #ping = 0
  #socket
  #closed = false
  #ending = false
  #error
  #max
  constructor(socket, { id, scope, peer, peerScope, limit = 1024, maxFrame = 1 << 20,
                        bufferedBytes = 8 << 20, timeout = 30000 }) {
    check(valid(id) && valid(scope) && valid(peer) && peer !== id &&
      (peerScope === undefined || valid(peerScope)), 'invalid node identity')
    check(integer(limit) >= 1 && limit <= 65536 && integer(maxFrame) >= 1024 &&
      maxFrame <= 16 << 20 && integer(bufferedBytes) >= maxFrame && bufferedBytes <= 1 << 30 &&
      integer(timeout) >= 1 && timeout <= 86400000, 'invalid link budget')
    this.local = Object.freeze({ source: id, scopeId: scope, revision: integer(++epoch) })
    this.#socket = socket
    this.#max = maxFrame
    this.remote = peer
    this.peerScope = peerScope
    this.limit = limit
    this.budget = bufferedBytes
    this.timeout = timeout
  }
  get closed() { return this.#closed || this.#ending }
  #watch(ms) {
    clearTimeout(this.#alarm)
    this.#alarm = setTimeout(() => this.fail(new Error('bridge peer timed out')), ms)
  }
  fail(error) {
    if (!this.#closed) {
      this.#error ??= error
      this.#socket.destroy()
    }
  }
  shutdown() {
    this.#closed = true
    clearTimeout(this.#alarm)
    clearInterval(this.#pulse)
    for (const call of this.#pending.values()) {
      clearTimeout(call.timer)
      call.reject(new Error('remote execution outcome unknown'))
    }
    this.#pending.clear()
    this.#socket.destroy()
  }
  write(kind, number, lease, value) {
    check(!this.closed && !this.#socket.destroyed, 'bridge closed')
    const bytes = Buffer.from(typeof value === 'string' ? value : JSON.stringify(value))
    const size = bytes.length + 17
    check(size <= this.#max, 'frame too large')
    check(this.#socket.writableLength + size <= this.budget, 'outgoing bridge queue full')
    const frame = Buffer.allocUnsafe(size + 4)
    frame.writeUInt32BE(size)
    frame[4] = kind
    frame.writeBigUInt64BE(BigInt(integer(number)), 5)
    frame.writeBigUInt64BE(lease === inbox ? inbox : BigInt(integer(lease)), 13)
    bytes.copy(frame, 21)
    this.#socket.write(frame)
  }
  result(number, lease, req, response) {
    if (this.closed) return
    let text
    try {
      text = encodeEnvelope(response)
    } catch {
      text = encodeEnvelope(reply(this.local, req, 'invalid_result', true))
    }
    if (Buffer.byteLength(text) + 17 > this.#max) {
      text = encodeEnvelope(reply(this.local, req, 'result_too_large', true))
    }
    this.write(tag.response, number, lease, text)
  }
  send(request, lease) {
    if (request.kind === 'cancel') {
      const call = this.#pending.get(request.requestId)
      if (call) {
        try {
          this.write(tag.cancel, call.serial, call.lease, encodeEnvelope(request))
        } catch (error) { this.fail(error) }
      }
      return
    }
    check(request.kind === 'request' && lease && this.#pending.size < this.limit &&
      !this.#pending.has(request.requestId), 'unavailable or overloaded route')
    const serial = ++this.#serial
    this.write(tag.request, serial, lease, encodeEnvelope(request))
    const done = Promise.withResolvers()
    const timer = setTimeout(() => {
      this.#pending.delete(request.requestId)
      done.reject(new Error('remote execution outcome unknown'))
      try {
        this.write(tag.cancel, serial, lease, encodeEnvelope({
          ...this.local, kind: 'cancel', requestId: request.requestId,
          version: request.version, protocolVersion,
        }))
      } catch (error) { this.fail(error) }
    }, this.timeout)
    this.#pending.set(request.requestId, { ...done, timer, lease, serial, version: request.version })
    return done.promise
  }
  decode(data, kind) {
    const msg = decodeEnvelope(data)
    check(msg.kind === kind && msg.source === this.peer.source && msg.scopeId === this.peer.scopeId &&
      msg.revision === this.peer.revision && valid(msg.requestId), 'invalid peer, epoch or message')
    return msg
  }
  #answer(number, lease, data) {
    const answer = this.decode(data, 'response')
    const pending = this.#pending.get(answer.requestId)
    if (!pending) return // Expired request. Its id will not be reused.
    check(pending.serial === number && pending.lease === lease && pending.version === answer.version,
      'response does not match request')
    this.#pending.delete(answer.requestId)
    clearTimeout(pending.timer)
    pending.resolve(answer)
  }
  #hello(number, data) {
    const msg = control(data)
    check(number === 0 && data.length + 17 <= 4096 && msg.protocol === version &&
      msg.sender === this.remote && msg.recipient === this.local.source && valid(msg.scope) &&
      (!this.peerScope || this.peerScope === msg.scope) && integer(msg.epoch) > 0 &&
      integer(msg.maxFrame) >= 1024, 'unexpected bridge greeting')
    this.#max = Math.min(this.#max, msg.maxFrame)
    this.peer = Object.freeze({ source: this.remote, scopeId: msg.scope, revision: msg.epoch })
    this.#pulse = setInterval(() => {
      try { this.write(tag.ping, ++this.#ping, 0, '') } catch (e) { this.fail(e) }
    }, 10000)
  }

  async run(receive) {
    this.#watch(5000)
    this.write(tag.hello, 0, 0, {
      protocol: version, sender: this.local.source, recipient: this.remote,
      scope: this.local.scopeId, epoch: this.local.revision, maxFrame: this.#max,
    })
    // Each byte is copied at most once into a bounded frame, even with
    // arbitrarily fragmented reads. A partial frame cannot extend the timer.
    const prefix = Buffer.alloc(4)
    let part = prefix, pos = 0
    for await (const chunk of this.#socket) {
      let offset = 0
      while (offset < chunk.length) {
        const len = chunk.copy(part, pos, offset)
        offset += len
        pos += len
        if (pos < part.length) break
        pos = 0
        if (part === prefix) {
          const n = prefix.readUInt32BE()
          check(n >= 17 && n <= (this.peer ? this.#max : 4096), 'invalid bridge frame length')
          part = Buffer.allocUnsafe(n)
          continue
        }
        const data = part.subarray(17)
        const kind = part[0]
        const number = integer(Number(part.readBigUInt64BE(1)))
        const grant = part.readBigUInt64BE(9)
        const lease = grant === inbox ? inbox : integer(Number(grant))
        part = prefix
        check([tag.request, tag.response, tag.cancel].includes(kind) ? lease !== 0 : lease === 0,
          'unexpected service lease')
        this.#watch(35000)
        if (!this.peer) {
          check(kind === tag.hello, 'expected greeting')
          this.#hello(number, data)
          receive(kind, number, lease, data)
          continue
        }
        check(number > 0 && kind !== tag.hello, 'invalid frame sequence')
        if (kind === tag.finish) {
          check(number === 1 && !data.length, 'invalid close marker')
          clearInterval(this.#pulse)
          this.#watch(5000)
          this.write(tag.finish, 1, 0, '')
          this.#ending = true
          const flushed = finished(this.#socket, { readable: false, cleanup: true })
          this.#socket.end()
          await flushed
          return
        }
        if (kind === tag.ping && !data.length) this.write(tag.pong, number, 0, '')
        else if (kind === tag.pong && !data.length) continue
        else if (kind === tag.response) this.#answer(number, lease, data)
        else {
          if (kind === tag.request) {
            check(number > this.#issued, 'replayed request')
            this.#issued = number
          }
          receive(kind, number, lease, data)
        }
      }
    }
    throw this.#error ?? new Error('bridge closed without a finish frame')
  }
}
