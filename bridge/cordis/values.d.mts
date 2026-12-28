export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue }
export type TextKind = 'instant' | 'datetime' | 'date' | 'time' | 'decimal' | 'uuid'
type Tagged<Kind extends string, Value> = { readonly type: Kind, readonly value: Value }
export type TextValue<Kind extends TextKind = TextKind> = Tagged<Kind, string>

export type WireValue =
  | { readonly type: 'undefined' }
  | TextValue
  | Tagged<'bytes' | 'bigint', string>
  | Tagged<'data', JsonValue>
  | { readonly type: 'list' | 'set', readonly value: WireValue[] }
  | { readonly type: 'record', readonly value: { [field: string]: WireValue } }
  | { readonly type: 'map', readonly value: [WireValue, WireValue][] }

export type ValueKey = boolean | number | string | bigint | TextValue<Exclude<TextKind, 'instant'>>
export type DecodedValue =
  | JsonValue | undefined | bigint | Uint8Array | TextValue
  | DecodedValue[] | { [key: string]: DecodedValue }
  | Map<ValueKey, DecodedValue> | Set<ValueKey>
export type ValueInput =
  | WireValue | DecodedValue | ReadonlyMap<ValueInput, ValueInput> | ReadonlySet<ValueInput>

/** Read an explicitly tagged value. Ordinary data is never interpreted as tags. */
export function readValue(wire: unknown): DecodedValue

export const values: Readonly<{
  /** Convert native values explicitly. Plain arrays and objects become JSON data. */
  from(value: ValueInput): WireValue
  undefined(): { readonly type: 'undefined' }
  data<T extends JsonValue>(value: T): Tagged<'data', T>
  list(value: readonly ValueInput[]): Tagged<'list', WireValue[]>
  record(value: Readonly<Record<string, ValueInput>>): Tagged<'record', Record<string, WireValue>>
  map(value: ReadonlyMap<ValueInput, ValueInput>): Tagged<'map', [WireValue, WireValue][]>
  set(value: ReadonlySet<ValueInput>): Tagged<'set', WireValue[]>
  bytes(value: Uint8Array): Tagged<'bytes', string>
  bigint(value: bigint | string): Tagged<'bigint', string>
  instant(value: string): TextValue<'instant'>
  datetime(value: string): TextValue<'datetime'>
  date(value: string): TextValue<'date'>
  time(value: string): TextValue<'time'>
  decimal(value: string): TextValue<'decimal'>
  uuid(value: string): TextValue<'uuid'>
}>
