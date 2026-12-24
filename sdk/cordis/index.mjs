// Keep the upstream object identity, Proxy traps, symbols and augmentation.
import { Context } from '@deepseek-ai/cordis'
import { createHostWith } from './host.mjs'
import { installScopeIndex } from './scoped-events.mjs'
export * from '@deepseek-ai/cordis'
export * from './channel.mjs'
export function createHost(options = {}) {
  const host = createHostWith(options.Context ?? Context)
  if (options.scopedEvents) installScopeIndex(host.ctx, options.scopedEvents)
  return host
}
