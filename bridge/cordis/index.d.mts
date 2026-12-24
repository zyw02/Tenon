import type { Duplex } from 'node:stream'
import type { HostOptions, Json, MethodGrant, PluginHost } from '../../sdk/cordis/index.mjs'

/** One JSON payload per topic. Waterfall handlers must await next(). */
export interface EventGrant {
  readonly name: string
  readonly version: string
  readonly mode: 'emit' | 'parallel' | 'serial' | 'waterfall'
}

/** A local, trusted factory. Each selected alias owns an independent Cordis root.
 * A single activation may install multiple plugins that share services in this root.
 */
export interface CordisComponent<C = Json> {
  readonly inject?: readonly MethodGrant[]
  readonly provide?: readonly MethodGrant[]
  readonly sendEvents?: readonly EventGrant[]
  readonly receiveEvents?: readonly (EventGrant | (Omit<EventGrant, 'mode'> & {readonly mode: 'bail'}))[]
  configure(input: Json): C
  activate(host: PluginHost, config: C, signal: AbortSignal): Promise<void> | void
}
export interface CordisPeerOptions {
  id: string
  scope: string
  peer: string
  peerScope?: string
  host?: HostOptions
  plugins: Readonly<Record<string, CordisComponent<unknown>>>
  limit?: number
  maxFrame?: number
  bufferedBytes?: number
  /** Activation and outgoing request timeout in milliseconds. */
  timeout?: number
}
/** Authenticate the socket before calling. Resolves after normal peer
 * shutdown and cleanup. Abnormal disconnect or cleanup failure rejects.
 */
export function serveCordisPeer(socket: Duplex, options: CordisPeerOptions): Promise<void>
