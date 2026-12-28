import type { Json, MethodGrant } from '../../sdk/cordis/index.mjs'
import type { Handle } from './references.mjs'

export const referenceOffer: MethodGrant

export interface PublisherOptions {
  /** Total active and reserved grants, and separate producer and waiter bounds. */
  capacity?: number
  /** Reservation lifetime and maximum deferred computation time, in milliseconds. */
  timeout?: number
  /** Total retained JSON bytes for settled deferred results. */
  bufferedBytes?: number
  /** Pass the native Cordis currentCall function to observe request cancellation. */
  currentCall?: () => { readonly signal: AbortSignal } | undefined
}

export interface Publisher {
  function(handler: (args: Json, signal?: AbortSignal) => Json | Promise<Json>): Handle
  /** Provide an explicit property and method allowlist inside the handler. */
  object(handler: (op: { Get: string } | { Method: [string, Json] },
    signal?: AbortSignal) => Json | Promise<Json>): Handle
  /** Start once. Waiters share settlement, and losing the last grant aborts work. */
  future(timeoutMs: number, work: (signal: AbortSignal) => Json | Promise<Json>): Handle
  /** Withdraw all grants and reservations for this object. */
  revoke(handle: Handle): void
}

/** Register in the same plugin activation that exports referenceOffer to its approved peer. */
export function publishReferences(ctx: { provide(name: string, value: unknown): unknown },
  signal: AbortSignal, options?: PublisherOptions): Publisher
