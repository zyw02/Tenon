import type { Context, Fiber, Plugin } from '@deepseek-ai/cordis'
export * from '@deepseek-ai/cordis'
export * from './channel.mjs'
type ConfigOf<P> =
  P extends Plugin.Transform<infer Raw, any>
    ? Raw
    : P extends (ctx: Context, ...args: infer A) => any
      ? A[0]
      : P extends new (ctx: Context, ...args: infer A) => any
        ? A[0]
        : P extends { apply(ctx: Context, ...args: infer A): any }
          ? A[0]
          : never
type Activation<P> =
  undefined extends ConfigOf<P> ? [config?: ConfigOf<P>, name?: string] : [config: ConfigOf<P>, name?: string]
export interface PluginHost extends AsyncDisposable {
  readonly ctx: Context
  readonly plugin: Context['plugin']
  /** Require immediate activation, rolling back a pending or failed entry. */
  activate<P extends Plugin>(plugin: P, ...args: Activation<P>): Promise<Fiber>
  close(): Promise<void>
}
export interface HostOptions {
  Context?: typeof Context
  /** Opt in only for native DSH scope carriers with pure filters and stable listener tags. */
  scopedEvents?: {
    topics: readonly string[]
    scope: {
      scopeOf(ctx: Context): object | undefined
      isScopeCarrier(value: unknown): boolean
      carrierKeyOf(receiver: unknown): object | undefined
      scopeChainOf(key: object | undefined): readonly object[]
    }
  }
}
export function createHost(options?: HostOptions): PluginHost
