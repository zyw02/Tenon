import type { Socket } from 'node:net'
import { serveCordisPeer, type CordisComponent } from '../cordis/index.mjs'

import { references, referenceGrant, type Handle, type ReferenceOperations } from '../cordis/references.mjs'
import { values, readValue, type WireValue } from '../cordis/values.mjs'
import { publishReferences, referenceOffer } from '../cordis/publisher.mjs'

const sample: CordisComponent<string> = {
  inject: [{ key: 'lookup', version: '1.0', methods: ['label'] }],
  provide: [{ key: 'render', version: '1.0', methods: ['format'] }],
  sendEvents: [{ name: 'notice', version: '1.0', mode: 'emit' }],
  receiveEvents: [{ name: 'policy', version: '1.0', mode: 'waterfall' }],
  configure(value) {
    if (typeof value !== 'string') throw new Error('color required')
    return value
  },
  async activate(host, color, signal) {
    signal.throwIfAborted()
    await host.activate({
      name: 'renderer',
      apply(ctx) {
        ctx.provide('render', { async format(id: number) { return color + id } })
      },
    })
  },
}
declare const socket: Socket
void serveCordisPeer(socket, {
  id: 'edge', scope: 'device', peer: 'control', plugins: { format: sample },
})

declare const operations: ReferenceOperations
declare const handle: Handle
const refs = references(operations)
const sampleWithReferences: CordisComponent<string> = { ...sample, inject: [referenceGrant] }
void sampleWithReferences
void refs.callback(handle).retain().then(fn => fn('first', 2))
void refs.object(handle).method('add', 7)
void refs.future(handle).wait()

const record: WireValue = values.record({
  now: values.instant('2026-12-27T13:00:00Z'),
  ids: values.list([42n, values.bytes(new Uint8Array([1]))]),
})
void readValue(record)

const samplePublisher: CordisComponent<null> = {
  provide: [referenceOffer],
  configure: () => null,
  async activate(host, config, signal) {
    await host.activate({
      apply(ctx) {
        const publisher = publishReferences(ctx, signal)
        const reference = publisher.function(payload => payload)
        publisher.revoke(reference)
      },
    })
  },
}
void samplePublisher
