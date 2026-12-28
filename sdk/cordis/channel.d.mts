import type { Context } from '@deepseek-ai/cordis'
export type Json = null | string | number | boolean | Json[] | { [key: string]: Json }
export interface Identity {
  readonly source: string
  readonly scopeId: string
  readonly revision: number
}
export const protocolVersion: '0.1'
interface Header extends Identity {
  protocolVersion: '0.1'
  version: string
}
export interface Failure {
  code: string
  message: string
  stage: 'admission' | 'queue' | 'execution' | 'cleanup'
  started: boolean | null
}
export type Request = Header & {
  kind: 'request'
  requestId: string
  parentRequestId?: string
  key: string
  method: string
  name?: string
  deadline?: number
  payload: Json
}
export type Response = Header & { kind: 'response'; requestId: string } & (
    | { status: 'ok'; payload: Json }
    | { status: 'error'; error: Failure }
  )
export type Cancel = Header & { kind: 'cancel'; requestId: string }
export type EventFrame = Header & { kind: 'event'; topic: string; sequence?: number; payload: Json }
export type HookFrame = Header & {
  kind: 'hook'
  requestId: string
  hook: string
  phase: string
  payload: Json
}
export type Lifecycle = Header & { kind: 'lifecycle'; change: string; payload?: Json }
export type Envelope = Request | Response | Cancel | EventFrame | HookFrame | Lifecycle
export function validateEnvelope(input: unknown): Envelope
export function encodeEnvelope(input: Envelope): string
export function decodeEnvelope(text: string | Uint8Array): Envelope
export type MethodGrant = {
  key: string
  name?: string
  local?: string
  methods: readonly string[]
  /** Positional argument counts. The default is a single JSON value. */
  arity?: Readonly<Record<string, number>>
} & ({ version: string } | { minVersion: string })
export interface ChannelOptions {
  local: Identity
  peer: Identity
  provide?: readonly MethodGrant[]
  inject?: readonly MethodGrant[]
  send?: (message: Request | Cancel) => Promise<Response | boolean | void>
}
export interface ServiceChannel {
  /** With a provider's original Cordis object, admit only that published instance. */
  receive(frame: Request, expectedProvider?: unknown): Promise<Response>
  receive(frame: Cancel): Promise<boolean>
  receive(frame: Request | Cancel): Promise<Response | boolean>
  close(): Promise<void>
}
/** Explicitly public business data. Ordinary exceptions stay local. */
export class ApplicationError extends Error {
  readonly code: string
  readonly data: Json
  constructor(name: string, code: string, message: string, data?: Json)
}
export class ChannelError extends Error {
  readonly failure: Readonly<Failure>
  constructor(failure: Failure)
}
export function bindChannel(ctx: Context, options: ChannelOptions): ServiceChannel
export interface ServiceRoute extends ServiceChannel, AsyncDisposable {
  readonly ctx: Context
}
/** Mount consumers below route.ctx. Existing provider scopes remain unchanged. */
export function routeServices(
  ctx: Context,
  options: ChannelOptions & {
    inject: readonly MethodGrant[]
  }
): Promise<ServiceRoute>
export function currentCall():
  | Readonly<{ requestId: string; signal: AbortSignal; deadline?: number }>
  | undefined

/** A product-approved set of asynchronous methods from one provider instance.
 * Bind to an Endpoint<AdmissionService> on the same duplex connection. */
export interface LocalRouteOptions {
  local: Identity
  peer: Identity
  inject: readonly {
    key: string
    methods: readonly string[]
    version: string
  }[]
  send: NonNullable<ChannelOptions['send']>
}
export function routeLocalServices(ctx: Context, options: LocalRouteOptions): Promise<ServiceRoute>

/** Host control only. Forward the grant from Rust on its original connection. */
export interface LocalGrant {
  readonly kind: 'local-grant'
  readonly leaseId: string
  readonly issuer: Identity
  readonly holder: Identity
  readonly component: string
  readonly scopeId: string
  readonly revision: number
  readonly service: LocalRouteOptions['inject'][number]
  readonly maxInFlight: number
  readonly queueCapacity: number
  readonly queueBytes: number
  readonly backpressure?: boolean
  readonly entryBytes: number
  readonly timeoutMs: number | null
}
export interface LocalLoad {
  readonly running: number
  readonly queued: number
  readonly queuedBytes: number
  readonly peakRunning: number
  readonly peakQueued: number
  readonly peakQueuedBytes: number
  readonly backpressured?: number
  readonly peakBackpressured?: number
  readonly admitted: number
  readonly settled: number
  readonly rejected: number
  readonly cancelled: number
  readonly expired: number
}
export interface LocalReceipt {
  readonly kind: 'local-drained'
  readonly leaseId: string
  readonly holder: Identity
  readonly revision: number
  readonly load: LocalLoad
}
export interface DelegatedRouteOptions {
  local: Identity
  peer: Identity
  grant: LocalGrant
  /** Abort when Rust withdraws this grant or the control connection fails. */
  signal: AbortSignal
  /** Return the receipt to the issuer after the last provider call settles. */
  release(receipt: LocalReceipt): Promise<void> | void
}
export interface DelegatedRoute extends AsyncDisposable {
  readonly ctx: Context
  load(): LocalLoad
  close(): Promise<void>
}
export function routeLocalServices(ctx: Context, options: DelegatedRouteOptions): Promise<DelegatedRoute>
