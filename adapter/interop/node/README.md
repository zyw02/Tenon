# JavaScript interop endpoint and value proxies

This directory implements the worker side of `adapter/docs/interop-protocol.md`.
It does not implement host routing, contract admission, reference grants, or
authorization. The host must route each request to the appropriate endpoint and
rewrite the common `worker`/`epoch` fields for the receiving worker.

## Endpoint

```js
import { connectEndpoint } from "./endpoint.mjs";

const endpoint = await connectEndpoint({
  worker: "renderer",
  socketPath: "/run/product/renderer/control.sock",
  syncSocketPath: "/run/product/renderer/sync.sock", // Optional for async-only workers.
  token: process.env.AIOS_INTEROP_TOKEN,
  handlers: new Map([
    ["documents.read", async (payload, context) => ({ id: payload.id })],
  ]),
  onClose(error) {},
});
```

`AIOS_INTEROP_EPOCH` must contain a positive safe integer. `endpoint.identity`
is a frozen `{ worker, epoch }` object. A handler key is exactly
`${service}.${method}`. Its context contains `requestId`, `parentRequestId`,
`service`, `method`, `version`, `deadline`, `sync`, `signal`, `worker`, and
`epoch`. Incoming cancellation and deadlines abort `context.signal`; completion
still comes from the handler's eventual response.

The asynchronous and synchronous call forms are:

```js
await endpoint.request(service, method, payload, options, version);
endpoint.requestSync(service, method, payload, options, version);
```

Both `options` and `version` are optional. The fourth argument can instead be a
version string, so these are equivalent:

```js
await endpoint.request("documents", "read", { id: 7 }, "2.0");
await endpoint.request("documents", "read", { id: 7 }, {}, "2.0");
await endpoint.request("documents", "read", { id: 7 }, { timeoutMs: 500 }, "2.0");
```

The fifth argument is only needed when the fourth argument is an options
object. Do not put `version` inside that object. The default version is `1.0`.
Options are `signal`, `timeoutMs` (default 30000, or `Infinity` for no local
deadline), and `parentRequestId`. A timeout or abort removes the local pending
entry and sends an advisory `cancel` with `reason` set to `"deadline_exceeded"`
or `"cancelled"` respectively; a later response is ignored. Incoming cancels
may omit `reason` for legacy explicit cancellation (`"cancelled"`); the first
abort reason is never overwritten by a later cancel or timer. Inside a
handler, an `AsyncLocalStorage` scope makes nested `request` and `requestSync`
calls inherit the current `requestId` as `parentRequestId`. Their absolute
deadline is the earlier of the parent deadline and the newly requested timeout;
an explicit `parentRequestId` still takes precedence. Synchronous signals are
checked before and during message pumping, but JavaScript cannot run an abort
event listener on a thread blocked in `Atomics.wait`.

`requestSync` requires `syncSocketPath`. Its I/O worker owns the sync UDS while
the calling thread waits on a `SharedArrayBuffer`. Every call has a fresh UUID.
While waiting, the calling thread pumps sync requests from the I/O worker, so a
nested synchronous callback can run and return without an event-loop turn.
Synchronous handlers and synchronous local references must not return Promises.
`close()` is idempotent and returns a Promise after transport and pending-call
cleanup.

## Values and service proxies

```js
import {
  createValueCodec,
  createServiceProxy,
  describeService,
} from "./proxy.mjs";

const codec = createValueCodec(endpoint); // Exported callbacks are asynchronous.
const syncCodec = createValueCodec(endpoint, { isSync: true });
```

The codec automatically installs the three reserved handlers
`interop.reference.invoke`, `interop.reference.release`, and
`interop.reference.signalAbort` when used with `connectEndpoint`. Multiple
codecs share a dispatcher and are selected by their reference token. They
also share remote proxy identity, WeakRefs, and remote-signal ownership across
service boundaries; a reference decoded by one service codec can therefore be
passed through another without becoming an empty plain object. Local objects
remain owned by the codec that exported their token. An explicit
`{ references: [...] }` release removes only the caller's grant; the owning
codec destroys its local object after the last grantee is gone, or when the
owner revokes the whole reference. New exports are rejected while that last
release is in flight and after the tag is destroyed. An owner-side signal
abort is attempted to every current grantee before errors are returned;
ignored responses do not overwrite a successful abort. `referenceStats()`
reports one codec's local objects and the endpoint-shared remote tables.
`endpointReferenceStats(endpoint)` sums local objects across codecs but reads
those shared remote tables exactly once; adapters must use it for aggregate
diagnostics instead of summing remote counts per codec. Both stats objects also
report `pendingContinuationReleases` and `failedContinuationReleases`. Abort
cleanup also removes the corresponding remote-map entry. Adapters forwarding a fresh request-scoped
AbortSignal must notify `signalAbort` after settlement to clear grantee caches
and then release the owner tag; this prevents per-call leaks. Callback and
short-call adapters derive a child AbortSignal first, so this cleanup does not
abort the parent tool execution or change its result into a cancellation.
Exports are tracked per callback invocation with `AsyncLocalStorage`, preventing
one concurrent callback from aborting another. Repeated argument objects share
their derived clone. Control-plane snapshots can use `parentRequestId: null` to remain independent
of the business request that happened to trigger them. `connectEndpoint` also
accepts an optional `ready` Promise; its control hello is sent only after the
endpoint object, sync channel, and caller's initialization are complete. The host compacts
sequential retired tokens into ranges rather than dropping their anti-replay
tombstones.
Business handlers remain responsible for decoding arguments and encoding results:

```js
handlers.set("callbacks.run", payload => {
  const callback = codec.decode(payload);
  return Promise.resolve(callback("ready")).then(result => codec.encode(result));
});
```

`encode`/`decode` support BigInt, callbacks, handles, native Promises, symbols,
AbortSignals, arrays, and plain objects. Symbols are exported as handles. Object properties
whose value is `undefined` are omitted, while array entries and a top-level
`undefined` remain `null`. Local reference tags contain the current `worker` and `epoch`.
Remote proxies and signals are recorded in a `WeakMap`; encoding a decoded
reference again returns its original tag. A reference returned to its owner is
decoded to the original local object. Reserved-tag collisions and non-plain
objects become handles. Native Promises receive a distinct `promise` tag and
always use asynchronous invocation, including their callbacks. Handle method
names may be dotted paths such as `ctx.effect`; a Promise-valued getter can
therefore be awaited through `done.then` while `readOutput` remains synchronous.
Prototype-related path segments are rejected. Signal tags optionally carry
`aborted: true` (boolean `signal` tags only; omitted while un-aborted). Tag
validation rejects non-boolean `aborted` values or `aborted` metadata on
non-signal tags. Once a signal is aborted, later owner exports carry `aborted:
true` with the same canonical `(owner, ownerEpoch, token)` key, and decoding an
already-aborted tag returns an already-aborted `AbortSignal` synchronously (or
aborts an existing decoded signal in place) without waiting on `signalAbort`
delivery or a microtask race. Host routing additionally upgrades matching tags
from persistent owner-abort state for old pre-encoded payloads.
Callable thenable Cordis disposers remain callable and are not mistaken for
Promise objects.

`kind: "promise"` `then`/`catch`/`finally` calls wrap direct function arguments
with a distinct per-invocation tag and release those tags through the host
`release` route after the actual native continuation settles, using
`parentRequestId: null` and a bounded timeout. Handle methods (including names
such as `done.then` or handle `then`/`finally` registration methods) keep
explicit callback lifetime. Create codecs with `continuationReleaseTimeoutMs`
(default `5000`) to bound that cleanup timeout. Host multi-tag release batches
are sequential and non-atomic: a later-tag retryable failure can leave an
already-released prefix already gone on its owner. Retryable failure records
are retained for unresolved tags (and their local entries stay live) and
increment `failedContinuationReleases`, except `binding_retired`, which means
the binding was already withdrawn and drops local/remote cache bookkeeping
without a retry record. Retries are idempotent and restore the final baseline.
`codec.drainReleases()`
returns a Promise resolving to
`{ pendingContinuationReleases, failedContinuationReleases }` after awaiting
already-settled/in-flight releases and retrying failed ones. Automatic release
failures do not reject the continuation's own result and never produce
unhandled rejections. Non-continuation handle methods and callback invocations
do not auto-release their callbacks.
`invokeLocal` and `invokeLocalSync` accept `{ reference, method, args }`;
`method: null` invokes a callback, while a string invokes a handle method. With
the reserved handler context they also implement release and signal-abort
operations.

`codec.releaseReference(valueOrTag)` explicitly releases a decoded remote proxy
(or tag) through the same bounded `parentRequestId: null` continuation-release
bookkeeping. It resolves `true` when released or when release fails with
`binding_retired` (already withdrawn, no retry record), and `false` on a
retryable failure retained in `failedContinuationReleases` for `drainReleases()`.
With `operationHandles: true` (used by the service mirror's
`dsh.terminals.startSend` codec), root handle `done` access is memoized as one
local Promise per handle tag with exact settlement value/reason (or the bridge
failure code if the `done.then` invocation itself fails), and
`done.then`/`done.catch`/`done.finally` continuation callbacks use the
per-invocation auto-release lifecycle; `done` stays asynchronous and
`readOutput` stays synchronous on the unchanged proxy object.

`createValueCodec` and `createServiceProxy` accept `requestTimeoutMs` (default
30000) for components whose native operation deadline is explicitly longer.

`describeService(service, object, { version = "1.0", syncMethods = [] })`
returns `{ service, version, methods, props }`. Methods found on the object or
its prototype are described as `{ name, sync }`; JSON-serializable own data
properties are copied to `props`.

```js
const descriptor = describeService("output", outputImplementation, {
  version: "1.0",
  syncMethods: ["render"],
});
const output = createServiceProxy(endpoint, descriptor); // Optional { version, isSync }.
const text = output.render(value => String(value)); // Synchronous, not a Promise.
```

Service method payloads have the shape `{ args: [...] }`, and results use the
same value codec. A codec created with `isSync: true` exports callbacks and
handles tagged `sync: true`. For path-sensitive behavior, pass
`isSync(path, value)`. Direct codec paths start at the value root; object keys
are strings and array indices are numbers. `createServiceProxy` prefixes these
paths with `[service, method]`, so a tool callback is at a path such as
`["tools", "register", "args", 0, "execute"]`. Without an `isSync` override,
service proxies retain the descriptor's per-method `sync` behavior. The
predicate can therefore keep `tools.register` synchronous while tagging its
nested `execute` callback asynchronous, and independently mark the native
`output` methods synchronous. Decoded synchronous references use
`requestSync`, independent of which codec decoded them, except native Promise
references and Promise `then`/`catch`/`finally` paths, which are asynchronous.
