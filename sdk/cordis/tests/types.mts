import {
  createHost,
  bindChannel,
  routeServices,
  type Context,
  type Envelope,
  type Plugin,
} from '@plugin-sdk/cordis'
import type { Context as Native } from '@deepseek-ai/cordis'
declare module '@deepseek-ai/cordis' {
  interface Context {
    memory: { search(q: string): Promise<string> }
  }
}
const host = createHost()
const ctx: Native = host.ctx
const same: Context = ctx
const plugin = {
  inject: ['memory'],
  apply(ctx: Native, config: { query: string }) {
    const result: Promise<string> = ctx.memory.search(config.query)
    return result.then(() => undefined)
  },
} satisfies Plugin
// @ts-expect-error immediate activation also checks plugin configuration
host.activate(plugin, { query: 42 })
const registration = host.plugin(plugin, { query: 'AIOS' })
registration.update({ query: 'next' })
// @ts-expect-error reject a wrong config even through the host facade
host.plugin(plugin, { query: 42 })
// @ts-expect-error transport fields do not become new Cordis interface names
same.with_dependency('memory')
const valid: Envelope = {
  protocolVersion: '0.1',
  kind: 'cancel',
  version: '1.0',
  scopeId: 's',
  revision: 1,
  source: 'a',
  requestId: 'q',
}
// @ts-expect-error cancellation always needs a request identity
const invalid: Envelope = {
  protocolVersion: '0.1',
  kind: 'cancel',
  version: '1.0',
  scopeId: 's',
  revision: 1,
  source: 'a',
}
const channel = bindChannel(ctx, {
  local: { source: 'a', scopeId: 's', revision: 1 },
  peer: { source: 'b', scopeId: 's', revision: 2 },
  provide: [{ key: 'memory', methods: ['search'], version: '1.0' }],
})
const received: Promise<boolean> = channel.receive(valid)
await received
const route = await routeServices(ctx, {
  local: valid,
  peer: valid,
  inject: [{ key: 'memory', methods: ['search'], minVersion: '1.0' }],
  async send() {
    throw new Error('type test')
  },
})
const managed: Native = route.ctx
managed.plugin(plugin, { query: 'managed' })
await route.close()
await channel.close()
await host.close()

import { routeLocalServices, type LocalGrant, type LocalReceipt } from '@plugin-sdk/cordis'
async function delegated(grant: LocalGrant, signal: AbortSignal, release: (r: LocalReceipt) => void) {
  const routed = await routeLocalServices(ctx, { local: valid, peer: valid, grant, signal, release })
  const result: Promise<string> = routed.ctx.memory.search('example')
  const count: number = routed.load().running
  // @ts-expect-error no second inbound route while this channel is delegated
  routed.receive(valid)
  await result
  await routed.close()
}
async function sameRealm() {
  const routed = await routeLocalServices(ctx, {
    local: valid,
    peer: valid,
    inject: [{ key: 'memory', version: '1.0', methods: ['search'] }],
    send: async () => {
      throw new Error('test only')
    },
  })
  const result: Promise<string> = routed.ctx.memory.search('example')
  await result
  await routed.close()
}
