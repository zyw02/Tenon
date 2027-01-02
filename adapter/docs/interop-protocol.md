# Adapter interop protocol 1

Status: M0 implementation contract. This is an adapter-internal transport, not
the kernel bridge protocol, S3, or Rutis protocol 5. The existing kernel bridge
remains the node-to-node transport; this small leaf protocol fills its documented
JS object-reference and synchronous-return gap. Do not call the two protocols
compatible.

## Topology and channels

The Rust host creates one private directory per product and two Unix sockets
per worker: `control.sock` and `sync.sock`. A worker connects to both and sends
`hello` on each. The host authenticates the peer UID, worker id, process epoch,
and a per-spawn token. stdout/stderr never carry these frames. A and B never
connect to each other.

Every connection uses UTF-8 JSON, one frame per line, at most 1 MiB per frame.
Writers are bounded. EOF, oversize input, malformed frames, or a bad hello close
that connection and revoke its epoch. A late response or cancel for an unknown
request is ignored; it does not close a healthy replacement connection.

Hosts can register for unexpected worker revocations with
`Interop::on_worker_revoked`. A `WorkerRevocationListener` receives
`WorkerRevocation { worker_id, epoch }` carrying the stable worker id and exact
revoked epoch; deliberate `stop`/`restart` and interop shutdown do not emit
notifications. The transport holds no socket, pending-call, or child lock while
invoking listeners and `Interop` retains only `Weak` references to them.
Callbacks run on the revoking task and must return promptly (spawn async work
for host cleanup). Delivery is at-least-once per registration: a listener
registered after a worker already revoked receives replayed revocations,
including revocations of older epochs while a newer epoch is live. Listeners
must fence stale `(worker_id, epoch)` pairs and tolerate repeats. Host
implementations additionally suppress callbacks once their own shutdown flag
is set.

## Frames

Common fields:

- `v`: integer `1`.
- `kind`: `hello`, `request`, `response`, `cancel`, or `bye`.
- `worker`: host-assigned worker id.
- `epoch`: positive host-assigned process epoch.

`hello` also has `token`, `pid`, and `channel` (`control` or `sync`). `request`
has:

- `requestId`: a UUID string unique in the worker epoch;
- optional `parentRequestId`;
- `service`, `method`, and contract `version`;
- JSON `payload` (tagged references are still JSON);
- optional absolute Unix-millisecond `deadline`;
- `sync: true` only on the sync channel.

`response` has `requestId` and either `status: "ok", payload` or
`status: "error", error`. Errors have `code`, `message`, `stage`, and `started`.
M0 codes include `invalid_request`, `unsupported`, `permission_denied`,
`dependency_unavailable`, `binding_retired`, `would_deadlock`,
`deadline_exceeded`, `cancelled`, `outcome_unknown`, `queue_full`, `too_large`,
and `internal`.

`cancel` has the common fields, `requestId`, and an optional `reason` whose only
wire values are `"cancelled"` and `"deadline_exceeded"`. An omitted `reason`
means `"cancelled"`, preserving legacy explicit-cancellation frames; any other
value (including JSON `null`) fails closed and closes the receiving connection.
JS caller timeouts and Rust host request timeouts send `"deadline_exceeded"`,
while AbortSignal and explicit cancellation send `"cancelled"`. The first abort
reason sticks: a later cancel or local timer cannot overwrite an already-aborted
request's signal or fallback terminal code. Cancellation is advisory; a
response still determines completion. A valid cancel for an already completed
or unknown request is ignored. These rules apply equally to `control` and
`sync` channels.

## Contracts, not arbitrary forwarding

The host registers bindings of `(consumer worker, service, version, method,
provider worker)`. DSH M0 contracts use the string `"1"`; `interop.reference`
uses `"1.0"` (the host also accepts its earlier `"1"` spelling for migration).
The integer frame field `v:1` is a separate protocol version. Method metadata
includes `sync`. DSH bindings are distinct
contracts such as `dsh.fs`, `dsh.tools`, `dsh.systemPrompt`, `dsh.terminals`,
and `dsh.workingDirectory`. There is no public `remote.call(service, method, args)`
operation. Host lifecycle contracts are similarly explicit. A request that is
not present in the consumer's binding is rejected before execution.

Direct external-tool pilots use separate `openclaw.directTool` and
`claudeCode.mod.directTool` contracts. OpenClaw exposes synchronous `register`
plus asynchronous `configure`, `unconfigure`, and `unregister`; Claude exposes
asynchronous `configure`, `register`, `unregister`, and `continue`. OpenClaw
`configure` installs only the declared Hook mappings (message/prompt/tool,
subagent, Session/turn observers); `unconfigure` removes those native listeners
and drains pending observers before A releases their callback references. A
configuration failure rolls back any listeners installed by that attempt. A
owns the original
execute/Hook callbacks and is the registration consumer, so only its
current-epoch tags can be granted to B. B translates registrations into its own
DSH `ToolDefinition` and native event listeners; Rust never invokes the plugin
callback directly or forwards an arbitrary service/method pair.

For Claude, native DSH `agent/created` drives `session.start` before the first
prompt, and `tools/execute` drives `tool.call`. An unchanged single `next(e)`
does not export a short-lived remote callback: B issues a random continuation
token, A calls the dedicated `continue` method with that token, and B retires
the token when the Hook settles. The first outcome is cached, so catch receives
`next.called/error` and replay cannot execute downstream twice. Delegated
native success values carry source/presentation data through DSH's canonical
output projection instead of discarding structured results. Unknown tokens are
rejected. Event rewrites, ordinary repeated `next`, and unsupported result
forms fail explicitly. Claude Mod execution is a direct `tool.call` Hook, not
an MCP transport.

Registration cleanup suppresses a revoked/unknown unregister result only when
the provider's actual child process has exited (`try_wait`). A closed interop
channel with a live SDK process is an error, not proof of native withdrawal.
Request-scoped AbortSignals are notified with `signalAbort` after callback
settlement to clear grantee caches, then released by their owner. Tool
callbacks and short service calls first derive a child signal with explicit
abort-event forwarding, so this cleanup cannot abort the parent tool execution
or turn a completed result into a cancellation. Long-lived operations such as
`terminals.startSend` retain operation-scoped cancellation. Cleanup is scoped to the
current callback invocation with `AsyncLocalStorage`, so a short concurrent
callback cannot abort another callback's signals; repeated argument objects
share their derived clone. Long-lived operations retain their native cancellation and are not aborted
at method return. Per-codec `referenceStats()` supports local ownership checks;
aggregate diagnostics use `endpointReferenceStats(endpoint)` so shared remote
tables are not counted once per codec.

The DSH service mirror takes full snapshots from native Cordis
`internal/service` notifications, accepting only strict `ACTIVE` providers and
excluding its own remote proxies. Rust selects typed proxy components into
independent ToA/ToB targets and pushes those snapshots to the other native
Cordis. A mirrored service is provided only after the real provider exists;
withdrawal first lets the receiving Cordis unload dependents, then removes the
Kernel proxy. Component-specific business bindings remain narrower than the
mirrored catalog. Snapshot reports carry the source epoch and are fenced at
commit time against both the current and stopped epochs, so an accepted older
report cannot be republished after a stop or restart. Endpoint initialization
has an optional ready gate: the object and sync channel are complete before the
control hello authorizes host calls, preventing startup-time undefined-endpoint
requests. Reports use `parentRequestId: null` because they are independent
control notifications, not children of a just-finished business call. The same
rule applies to Cordis lifecycle registration (`tools.register`,
`tools.root.setRoot`, `systemPrompt.section`, and `web.registerFetchProvider`)
and Schedule's activation-time
`deliveryLimits` read, in both the Node request and the Rust Standin route.
Schedule create/list/view/edit and other business calls retain the actual
parent and deadline.

An async contract method is rejected on the sync channel and a synchronous
method is rejected on the control channel. The synchronous channel uses an I/O
worker plus `Atomics.wait`; the Cordis event loop never attempts to wait for its
own response. Every sync request has its own request id and deadline.

`interop.reference` is a reserved lifecycle contract with `invoke`, `release`,
and `signalAbort`. It is not a business service slot. `invoke` has payload
`{ reference: <tag>, method: string|null, args: [...] }`; `release` has
`{ references: [<tag>, ...] }`; `signalAbort` has `{ reference: <tag> }`.
The target tag and every tag nested in `args` are authorized separately.

The Node codec sends owner `signalAbort` notifications with an independent
10-second deadline and no parent request ID. The handler that triggers
cancellation can return before the host routes the notification. The host
still checks the signal owner, epoch and grants. Nested business calls
continue to inherit their parent and deadline.

## Tagged values and ownership

The JS codec represents values outside lossless JSON as:

```json
{ "$aiosRef": {
    "kind": "callback | handle | promise | signal",
    "owner": "a",
    "ownerEpoch": 1,
    "token": "owner-random-id",
    "sync": false,
    "aborted": true
} }
```

`aborted` is optional monotonic metadata for `signal` tags only: it is omitted
while un-aborted and set to `true` once the owner signal has aborted. Any other
type (including `null`, numbers, or strings), or the presence of `aborted` on a
`callback`/`handle`/`promise` tag (even `false`), fails closed during tag
validation. It never changes the reference identity key
`(owner, ownerEpoch, token)` or `kind`/`sync` matching.

A remote proxy is registered in a local `WeakMap`; encoding it again returns the
original tag instead of an empty object or a new local reference. BigInt uses
`{"$aiosBigInt":"123"}`. Reserved-tag collisions become handles.

For every routed payload the host walks tags:

- a new export must belong to the sending worker and its current epoch;
- the host grants that exact reference only to the receiving worker;
- returning an existing reference to its owner requires an existing grant;
- M0 rejects re-export to a third worker;
- invocation requires a live `(owner, epoch, token, grantee)` grant;
- explicit release removes the caller's grant and asks the owning codec to
  destroy its local object only when no other grantee remains (or when the
  owner explicitly revokes the whole reference). A release in flight rejects
  new exports, and a destroyed or outcome-unknown release retires the tag; only
  a failure known not to have dispatched may reopen it. Ordinary tokens use
  exact tombstones; `prefix:<canonical-positive-sequence>` tokens (no leading
  zeroes) use coalesced retired ranges, so short-lived sequential references
  stay bounded without reopening old tags or aliasing other spellings;
- an owner-side signal abort is attempted to every current grantee before any
  error is returned; a grantee-side abort returns to the owner. A disconnected
  recipient does not block the others, and an ignored response cannot hide a
  successful abort;
- the host also records authoritative owner-abort state under one lock keyed by
  `(owner, ownerEpoch, token)` even when `signalAbort` arrives with zero
  grantees. Only a `signalAbort` from the signal owner (or an owner export
  carrying `aborted: true`) marks that state; a grantee-side `signalAbort` merely
  notifies the owner and never marks it. Before forwarding a business or
  reference `invoke` payload (and before returning its result), the host
  upgrades matching authorized signal tags to `aborted: true`. An old payload
  encoded before abort therefore decodes as synchronously aborted on its first
  send, without relying on `queueMicrotask` ordering. Decoded remote signals
  also abort monotonically in place if a later tag carries `aborted: true`, and
  repeated owner exports report current monotonic state. Recorded abort state
  is removed on `complete_release` and worker revoke;
- disconnect or owner retirement revokes associated grants without allowing
  an old reference to enter a later epoch.

A handle tag may additionally carry an explicit `snapshot` path map when a
codec opts into `referenceSnapshot`. Each entry is either `{u:true}` for a real
`undefined`, `{v:<JSON value>}` for projected data, or `{r:<handle|signal tag>}`
for a nested reference. Nested objects and arrays are validated and forbidden
prototype paths are rejected; nested reference tags receive the same strict
owner/epoch/kind authorization as top-level tags. Exact paths such as
`options.subagentDepth`, `session.id`, and `session.header` let an original
class-based Agent expose stable identity data to synchronous native code, while
a ToolExecution snapshot carries its live signal and canonical Agent handle.
Projection callers mark nested references explicitly (`snapshotReference`) so
ordinary data objects whose top-level key is `r` remain plain `{v:...}` data.
Unprojected properties and every method invocation still use the original
owner/epoch/token reference; snapshots never change invocation targets or
authorization. The owner verifies that a payload's snapshot metadata exactly
matches the stored reference before applying the method policy, so stripping or
forging snapshot metadata cannot downgrade a handle into a more permissive
class. This is an explicit per-ecosystem projection, not automatic class
serialization or a snapshot of arbitrary mutable application state.

Sync callback metadata is explicit. DSH marks `execute` asynchronous and native
sync callbacks (`output.render`, `output.presentationMeta`, `presentCall`,
`presentResult`, `isConcurrencySafe`, `projectContent`, `finalizeContent`, and
`resolveHost`) synchronous. A sync local invocation that returns a Promise
object is rejected rather than silently changing the native signature. A
callable thenable Cordis disposer is not a Promise and remains callable.

Native Promises use a distinct `promise` kind and always use the async channel.
Handle methods may be dotted paths such as `ctx.effect`; empty,
`__proto__`, `prototype`, and `constructor` segments are rejected. An invoke
may carry `methodSync: true|false` to override the reference tag's default
channel for that method. Rust routes on this explicit value, and the receiver
rejects channel/method mismatches before invoking user code. This allows the
narrow Schedule Agent-context calls (`ctx.get` for `agentPresets` and
`composedPreset`), Session Projection `stateOf`/schema `parse`,
and tool-execution sync helpers without making every handle method
synchronous. A method-specific `preserveUndefinedMethods` list or
`preserveUndefined` option can retain exact `undefined` only for declared
return paths; all other methods keep the default. Where a native call needs more than channel metadata,
`authorizeMethodCall` runs after argument decoding but before user code, and
`onMethodResult` records any scoped service identity. Scoped result tags
require a non-empty scope key and their session bindings are pruned on
confirmed release/disposal. This binds `agentPresets.composedPreset` to the same
Agent, session and exact native Cordis Context rather than allowing arbitrary
`ctx.get` calls or cross-Agent inputs. Handle property paths are carried as an
explicit `$aiosPath` alongside `$aiosRef` so a nested `agent.ctx` argument keeps
its exact native path during authorization. A Promise-valued getter on a
synchronous handle is awaited through its dotted `done.then` path on the async
channel, while `readOutput` and other ordinary methods retain the handle's
synchronous channel. Promise callbacks are always exported asynchronously.

Only references of `kind: "promise"` auto-release continuation arguments: for
`then`/`catch`/`finally` methods on a `promise` tag they release their direct
function arguments after the native continuation returned by
`then`/`catch`/`finally` settles —
not when the `then` method merely returns. Each continuation invocation wraps
each direct function argument in a fresh one-shot wrapper with its own local
`callback` tag (never reusing the ordinary `localTags` cache), so reusing one
callback across overlapping continuations cannot release another pending
invocation's tag; release tags are deduplicated within the batch. Cleanup calls
the ordinary host `release` route with `parentRequestId: null` and an independent
bounded timeout (`continuationReleaseTimeoutMs`, default 5000 ms). On success
the host route removes owner locals (`releaseLocal` on the tag owner) and the
consumer removes the matching remote-map cache entries; the owner's consumer
side also drops the settled callback WeakRef entries once its continuation
settles. Release batches are grouped by `(owner, ownerEpoch)` so one release
frame never mixes owners, and each batch is NOT atomic: the host processes
`{ references: [...] }`
sequentially, so a retryable failure on a later tag can leave an already-released
prefix already destroyed on its owner and stripped of its grant. Retryable failure
records are retained for unresolved tags. `drainReleases()` waits for
in-flight releases, retries failures and rejects with an `AggregateError`
if any release still fails. A successful codec drain returns `true`. Retries are safe and idempotent (re-releasing an already-released tag
owned by the caller resolves without recreating owner locals) and restore the
final baseline; no atomic batch rollback is claimed. `referenceStats()` and `endpointReferenceStats()`
include continuation releases in `pendingReleases` and `failedReleases`.
Ordinary callback invocations (`method: null`), non-function or nested arguments
of continuations, and non-promise handle methods (such as registration methods)
keep their explicit lifetime. Method-name matching (`isPromiseMethod`) still
selects asynchronous transport for handle methods such as `done.then`; by
default those handle tags never auto-release callbacks even when named `then`
or `finally`. The explicit opt-in `operationHandles: true` codec option is used
only for the DSH `dsh.terminals.startSend` codec: root `done` access on the
decoded handle returns one memoized local Promise per handle tag (settling with
the native `done` value/reason, or rejecting with the bridge failure code if the
`done.then` invocation itself fails before reaching the native callback),
`done.then`/`done.catch`/`done.finally`
callback arguments auto-release like promise continuations, and `readOutput`
stays synchronous on the unchanged handle proxy. Generic handle methods and
`createServiceProxy` remain on explicit callback lifetime. If release fails
with `binding_retired` (owner epoch retired, restart,
or revoke), the tag is treated as already withdrawn: local entries and consumer
remote-cache entries are dropped instead of keeping an unretriable failure
record. For ordinary callbacks `codec.releaseReference(valueOrTag)` resolves
`true` on success, withdrawal or an already released tag, and `false` for a
retained continuation failure. Handles and callbacks explicitly released with
`includeCallbacks: true` use tracked release records. These reject on a
retryable transport error and return `false` for an absent or withdrawn
reference with no pending retry. The caller can inspect `releaseDiagnostics()`
to distinguish a retained record from a completed withdrawal.

A split Present tool keeps its execution proxy alive through synchronous
`tools/result` dispatch. The native listener uses the execution object as a
key, so constructing a replacement proxy would lose the pending delivery.
After dispatch the listener releases the execution and its snapshot handles.
Failed calls release during callback cleanup.

The DSH service mirror uses `releaseReference` for returned sync registration
disposers: after native disposal succeeds (or reports `binding_retired`), the
caller releases the actual disposer tag before dropping the caller record. If
only the release fails, the record stays retryable and a retry releases again
without invoking the native disposer a second time; if native disposal itself
fails, a retry invokes it again. Caller-fiber ownership (`callerCtx.effect`)
is unchanged. `dsh.terminals.startSend` handles are strongly tracked by the
mirror until `done` settles (success or rejection) and then released past the
caller's immediate post-await microtask turn, so `await operation.done` followed
by synchronous `operation.readOutput()` remains valid. The mirror's aggregate
`drainReleases()` awaits in-flight handle releases, runs codec drains to retry
failed continuation/handle release records first, then reconciles settled
handle records (already-released tags resolve locally without another release
frame), and returns remaining pending/failed counts. One `drainReleases()`
restores settled tracking and baselines; mirror `close()` checks remaining
handles and pending/failed release counts and throws an honest error (keeping
real retry via a later `close()`) when releases remain unfinished.

Session Projection registration has a dedicated lifecycle mapping:
`register` synchronously installs the native unit and returns an opaque UUID,
`ready(token)` awaits its ProjectionHandle, and `dispose(token)` releases it.
The JS proxy preserves the native callable-thenable shape while binding the
disposer to the caller fiber. Definition callbacks, schema `parse` callbacks and
registration argument callbacks are normalized to fresh wrappers per
registration so two registrations sharing a module-level function never share
a retirable tag; they are released after native disposal from both consumer
and caller-owner sides. Ready-handle callbacks are released by the caller
record (including a late `ready` response racing disposal), and final fiber
cleanup clears the retired-token handle cache (direct protocol callers keep a
bounded cache for early dispose/ready compatibility). Failed disposal can be
retried, and stale in-flight promises are not reused. Projection
`apply`/`wire.view` returns use a per-registration marker when the A callback
returns its input state unchanged, so B restores the exact native state
reference and preserves `Object.is` change-feed semantics instead of emitting
spurious projection changes (including `wire.viewSchema.parse` runs) on
unrelated events. DSH defines projection folds as pure; a callback that
mutates its input state and returns the same object is outside that
pure-fold contract and is not treated as an unchanged return. The dedicated
`dsh.tools.lookup` contract is authorized only for the todo component and
exposes one `get` method returning non-callable `{ name, description }`
metadata (or preserved `undefined`) so `tool-todo` can check `todo_write`
visibility without gaining access to other tools' callbacks. Other tool
components keep the original `dsh.tools` register-only allowlist.

The `dsh.web.registerFetchProvider` contract accepts a plain provider whose
`available` callback is synchronous, whose `fetch` callback is asynchronous,
and whose returned disposer is owned by the caller fiber; `tool-web`, route
readiness and provider events remain native in B. Callback cancellation aborts
the derived argument `AbortSignal` and releases scoped references instead of
leaking the remote listener. Caller-owner credential cleanup is limited to
declared registration addresses (tools, system prompt, tool root, fetch
provider, session projection, pre-step subscription); A drops its own local
callback tags only after native disposal succeeds (or its owner epoch is
revoked), while B releases its consumer records and host grants.

The synthetic `dsh.agent.preStep` contract exposes only synchronous
`subscribe(listener, options)` over B's native `agent/pre-step` waterfall.
The `prepend`/`global` listener options are forwarded to B's native `ctx.on`
registration so waterfall ordering matches native DSH; the listener receives a
local scope carrier keyed by the payload's Agent and `next`. Each B callback
invocation exports the payload Agent handle under a per-invocation callback
scope key, so overlapping A-side listeners get distinct retirable tags and an
inner listener settling cannot revoke an outer listener's Agent handle. B's
callback cleanup scope tracks that handle as well, while A releases its
receiver tag and `next` after its listener settles; the synthetic session
snapshot telemetry has been removed. Scope admission for A-side listeners
registered inside a DSH scope is not reconstructed by this root-level
synthetic contract: the recreated `this` carrier carries the payload Agent
binding, but registration filtering remains unscoped. No generic event or
`remote.call` surface is exposed.

Mirrored service replacement (`replace`) and mirror `close()` never remove a
`remoteProxies` entry before its Cordis disposer resolves and `reflect._getImpl`
confirms the exact proxy is withdrawn. Per-property cleanup and rollback
failures are collected into an `AggregateError` without stopping other
properties: failed withdrawals and failed rollbacks keep their still-provided
proxies tracked for a later `replace`/`close` retry, successful cleanups remove
only their own records, and a rollback survivor still present in `desired` is
reused rather than double-provided. Native-service conflict checks remain in
force.

Signal/reference cleanup is scoped by invocation. Selected asynchronous handle
methods can opt into `cleanupHandleMethods`; this is used for Skill provider
`list/get`, whose per-call signal and Agent-scope arguments must be released
when the call settles. Both caller and receiver scopes are cleaned, derived
signals are aborted without cancelling their parents, and long-lived provider
control signals or unselected handle methods are not included. DSH mirror
route selection and interop binding share the same per-component allowlist,
so a native service advertisement cannot inject an unauthorized proxy into an
unrelated component.

Codec and service-proxy reference calls default to a 30-second timeout. A
component adapter can explicitly raise that bound when the native contract is
longer. The persistent-Bash adapter uses 305 seconds for tool and terminal
callbacks so the native 300-second command deadline remains authoritative;
cancellation and parent deadlines still apply. For DSH `ask_user_question`,
the enclosing execute callback adds no deadline. The native `ask` can wait
indefinitely. The `askTimed(question, callId, waitMs)` transport allows 30
seconds beyond the native wait, omitting its own timer when the sum exceeds
Node's signed timer range. Both calls inherit parent deadlines and cancellation.

## Calls, cancellation, and failure

The host validates request ids, current epochs, method grants, parent deadline,
and reference grants before execution. A nested deadline cannot exceed its
parent. The host keeps active requests bounded and fails overflow with
`queue_full`.

Error envelopes may additionally carry bounded `name` and `domainCode`
metadata. The ordinary protocol `code` remains authoritative for routing,
retry, cancellation, and outcome handling; a domain code cannot impersonate
`permission_denied`, `outcome_unknown`, or another protocol result. Rust
forwards the optional metadata without changing that distinction. The DSH
layer uses a closed constructor whitelist to restore native `FsError`,
`ScheduleInputError`, `WebError`, `TerminalError`, `UserQuestionError`,
`SkillError`, `AttachmentError`, and exact `HarnessError` values for original
plugin `instanceof` and domain-code branches. Unknown names remain ordinary
protocol errors.

A failure before dispatch is `dependency_unavailable` or `binding_retired`.
Once a request may have executed, loss of its provider connection returns
`outcome_unknown`; the host never replays it. Provider restart creates a new
epoch and new references. Existing persistent components are reassembled by the
kernel, not by replaying an in-flight request.

M0 implements same-host sync-wait cycle detection for independent synchronous
calls: a worker already blocked in a synchronous wait cannot synchronously
re-enter its own wait chain. Such a request fails with `would_deadlock`. A
nested reference callback may return to the ancestor that is actively pumping
it; ordinary business calls retain the strict cycle rule. This is not a claim
to detect every cross-process or thread-pool deadlock.
