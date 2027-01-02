# OpenClaw adapter

This crate started with the original `correlation-id-generator` direct tool and
now also contains an incremental campaign over the 23 external product plugins.
The campaign has a [per-plugin status matrix](tests/ADAPTATION.md) and an
`ADAPTATION.md` under every plugin-specific test directory. A successful direct
tool or Hook subset is never presented as complete OpenClaw compatibility.

The adapter does not start an OpenClaw gateway, channel, or OpenClaw agent loop.
New external cases use the official DSH Web profile; the original sdk-minimal
suite remains as a focused regression path.

```text
A: original index.ts + synchronous registerTool SDK translation
       │ execute(toolCallId, params, signal?, onUpdate?)
       ▼
Rust DirectToolHost + Kernel + interop
       │ openclaw.directTool configure/register/unconfigure/unregister
       ▼
B: official dsh (sdk-minimal regression or Web campaign) + native standin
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

A synchronous Node `module.registerHooks` resolver is scoped to files in the
selected plugin directory. It maps public `openclaw/plugin-sdk/*` imports to the
pinned release and records the explicit compatibility aliases described below.
It is deregistered immediately after import; the TypeScript source is unchanged.
The correlation plugin registers no other capability. Core registration services are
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

External plugins are located by manifest id below `AIOS_OPENCLAW_PLUGIN_ROOT`.
Runtime entries take precedence over source entries; missing declared entries
fail instead of silently selecting another file. BOM manifests are accepted.
Only declared runtime dependencies may fall back to the pinned OpenClaw release,
and those fallbacks are visible in `dependencyFallbacks`. Public SDK imports are
resolved from the pinned release, with explicit recorded aliases for the old
SDK root and `channel-lifecycle` used by the product plugins. A test may instead
supply an isolated `AIOS_OPENCLAW_DEPENDENCY_ROOT`; ESM import conditions are
preserved by the synchronous Node resolver. Deployment-specific absolute imports
require an explicit `AIOS_OPENCLAW_MODULE_ALIASES` JSON map. Undeclared packages
are rejected unless the exact test operator supplies a comma-delimited
`AIOS_OPENCLAW_ALLOW_UNDECLARED`; both choices are diagnosed, never silent.

The Hook bridge currently has dedicated mappings for direct user messages,
prompt contributions, pre/post tool execution, subagent lifecycle, Session end,
and turn end. Unsupported events, options, parameter rewrites, and unsupported
result fields fail explicitly. Hook listeners are withdrawn and pending
observers drained before A releases its callback references.

Run the deterministic suite:

```sh
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --all-targets
```

External original-plugin tests are intentionally ignored by default and require
`AIOS_OPENCLAW_PLUGIN_ROOT`; see [the campaign matrix](tests/ADAPTATION.md) for
individual commands and the distinction between functional and expected-failure
cases. No real model or external business service is required by default.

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
sockets are reclaimed. The external Web campaign also passed
`real_deepseek_web_calls_external_openclaw_tool_and_recovers`; the other six
plugins with functional paths have their own recorded real-model commands in
their adaptation records. All use deepseek-flash with reasoning off and 512
output tokens; subagent reasoning settings are a separate concern.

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
`AIOS_OPENCLAW_TEST_CONFIGURE_FAIL_ONCE` is likewise an inert file hook when
absent. The dispatch-plugin restart counterexample proves that a newly spawned
B remains stoppable when its first Hook configuration fails; `stop_provider`
does not mistake that partial restart for an already-withdrawn process.
