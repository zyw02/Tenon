import type { Json, MethodGrant } from '../../sdk/cordis/index.mjs'

/** Opaque value returned by a plugin that explicitly grants access. */
export type Handle = { readonly identity: number[], readonly grant: number[] }
export type Operation =
  | { Call: Json[] }
  | { Get: string }
  | { Method: [string, Json[]] }
  | 'Await'
export interface ReferenceOperations {
  invoke(handle: Handle, operation: Operation): Promise<Json>
  reserve(handle: Handle): Promise<Handle>
  claim(handle: Handle): Promise<unknown>
  release(handle: Handle): Promise<unknown>
}
/** A failed claim and a failed compensating release. Retry releases only this grant. */
export class ReferenceCleanupError extends AggregateError {
  constructor(claim: unknown, cleanup: unknown, retry: () => Promise<unknown>)
  release(): Promise<unknown>
}
export interface ManagedHandle {
  readonly handle: Handle
  retain(): Promise<this>
  release(): Promise<unknown>
}
export interface Callback extends ManagedHandle {
  (...args: Json[]): Promise<Json>
}
export interface RemoteObject extends ManagedHandle {
  get(property: string): Promise<Json>
  method(method: string, ...args: Json[]): Promise<Json>
}
export interface Deferred extends ManagedHandle {
  wait(): Promise<Json>
}
export const referenceGrant: MethodGrant
export function references(operations: ReferenceOperations): {
  callback(handle: Handle): Callback
  object(handle: Handle): RemoteObject
  future(handle: Handle): Deferred
}
