# OpenClaw direct-tool pilot

This crate adapts only the original `correlation-id-generator` plugin's
`generate_correlation_id` tool. It does not start an OpenClaw gateway, channel,
agent loop, hook, or background task.

```text
A: original index.ts + synchronous registerTool SDK translation
       │ execute(toolCallId, params, signal?, onUpdate?)
       ▼
Rust DirectToolHost + Kernel + interop
       │ openclaw.directTool register/unregister
       ▼
B: full dsh --profile sdk-minimal + native tools registry + standin
```

## Rust control plane and replaceable registry backend

The plugin worker does not call the Node standin directly. Its versioned
registration request enters the Rust direct-tool control plane:
`DirectToolControl` resolves the Kernel `DirectToolRegistration` service, while
`DirectToolInvoker` commits successful descriptors to the registration catalog.
The current service provider is the Node DSH standin: it translates the standard
descriptor into a real `ctx.tools.register` call. Kernel-managed restoration and
withdrawal use that same service interface.

Consequently, a future Rust DSH tool registry can provide the same Kernel
service without changing the original plugin worker, the synchronous
registration contract, callback ownership, or catalog recovery. The Node
process bootstrap before provider activation and the final native drain after
the Kernel target has been withdrawn remain deployment-specific backend work;
they are not disguised as calls to an already-withdrawn service. No Rust DSH
implementation is included here.

A unit test installs a second, explicitly test-only in-memory provider through
the same control plane. It proves that registration, restoration and withdrawal
are not hard-wired to the Node standin without claiming to provide a production
Rust DSH registry.

A narrowly scoped Node `module.registerHooks` resolver maps only the original
entry's public `openclaw/plugin-sdk/plugin-entry` import to the pinned release.
It is deregistered immediately after import; the TypeScript source is unchanged.
The plugin registers no other capability. Core registration services are
mounted before `register(api)` starts, so its concrete `api.registerTool` call
synchronously reaches B's real `ctx.tools.register`; it is not collected for a
later host-side batch. Unsupported APIs, factories, options, and duplicate
names fail instead of being silently ignored. No fake default tool option is
added to the plugin's description.

B constructs a real DSH `ToolDefinition`. OpenClaw's `{ content, details }`
becomes a canonical `{ text, details }` value, text content, and
`meta.openclaw.details`. `parameters` remains the original JSON Schema. B calls
A with the native four-argument execute signature, including the actual call id
and `exec.signal`. The callback codec derives and cleans a child signal rather
than aborting the completed parent execution. B's registry disposer is
withdrawn before A retires its execute reference with owner-wide
`interop.reference.release`. A stop/restart restores process-scoped tools from
the successful SDK registration catalog and marks their diagnostic origin as
`restore`, distinguishing it from an original `sdk` call.

The byte-identical fixture and hashes are in
`tests/fixtures/correlation-id-generator/SOURCE.txt`. Random IDs have only 16
random bits; tests assert their format and text/details consistency, not a
false guarantee that every pair must differ.

Run the deterministic suite:

```sh
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --all-targets
```

Run the opt-in live-model evidence separately (the key is read only from the
environment and the generated overlay contains no mock model):

```sh
DEEPSEEK_API_KEY=... cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test correlation-id-generator real_deepseek_calls_original_openclaw_tool \
  -- --ignored --nocapture
```

The live case uses `deepseek-flash`, reasoning off, and bounded output. It
executes the original callback directly as a native baseline, then requires a
real model tool call and a final answer containing the returned ID. It repeats
the model-driven call after a fresh B epoch and checks both processes and their
sockets are reclaimed.

The integration covers direct native callback results, two SDK model calls,
metadata, forged-callback and undeclared-method rejection, B stop/restart,
stale-reference rejection, and process/socket cleanup. Additional counterexamples
prove that a fail-once release can be retried, live-B transport loss is not
reported as native withdrawal, and local/remote signal and reference counts
return to their baselines after every call. Sequential host tombstones coalesce
into bounded ranges without reopening old tags.
`AIOS_DIRECT_TOOL_TEST_RELEASE_FAIL_ONCE`,
`AIOS_DIRECT_TOOL_TEST_UNKNOWN_AFTER_REGISTER`, and
`AIOS_DIRECT_TOOL_TEST_DROP_BEFORE_UNREGISTER` are inert test-only file hooks
when their exact files are absent. The unknown-after-register case proves that
a native registration whose response outcome is unknown remains in the
withdrawal catalog until B's real registration list reaches zero.
