# Web profile single-component verification

## Composition under test

The pinned DSH 0.3.0-rc.4 release defines the official `web` profile as these
bundles, in order:

1. `@deepseek-ai/dsh-base`
2. `@deepseek-ai/dsh-web-app`

`web_provider_worker_spec` launches the unmodified CLI as
`dsh --profile web --patch <test-overlay> --no-open --port 0`. A fresh
temporary `DSH_HOME` prevents user profiles and saved credentials from changing
the composition. The random listener port avoids collisions; tests do not open
a browser.

The profile is substantially larger than `sdk-minimal`: it includes the shared
sandbox, persistence, Web providers, session/projections infrastructure, the
HTTP/browser host, and declarative per-Agent presets. A successful process
start is not treated as compatibility evidence for those components.

## Exact native/split seam

The current vertical slice is the original `dsh-tool-fs` text `read` path with
image/write/edit/apply-patch disabled.

The standard Web preset normally owns a scoped `tool-fs` row. To compare the
same registration seam on both sides, the test overlay is generated from the
pinned `standard.patch.yml` and removes exactly that row while retaining the
other preset rows. It then uses the existing unscoped native tool root:

- **Native baseline:** B enables the original read-only `tool-fs` at the root.
- **Split:** B disables that root row; A mounts only the original read-only
  `tool-fs` and its adapter proxies.

Thus the split does not claim to relocate a preset-scoped fiber into A. It
verifies the same original component and root tool-registration contract in a
fully booted Web composition. The test checks `profile=web`, active `webApp`
and `webServer`, the mounted `standard` preset, exactly one visible `read`, and
the continued presence of other preset tools such as `bash` and `web_fetch`.

A's dependencies are the real B services mirrored through the existing named
`dsh.fs`, `dsh.tools`, `dsh.systemPrompt`, and `dsh.workingDirectory`
contracts. In particular, `dsh.fs` is supplied by Web's native `fs-sandbox`;
no `fs-local` or other native support component is mounted in A.

## Unfiltered native tool root

The second vertical slice is the original `@deepseek-ai/dsh-tool-registry-native`
root with `allow` omitted. Native B leaves the standard preset and root row
untouched. Split B disables only that root and mounts it in A with an empty
config override, preserving the native Web omitted-filter behavior. The
worker's admission whitelist accepts only `allow` as an omitted or
nonempty-string array and rejects malformed overrides; this slice exercises the
omitted-filter Web mount, not filtered or empty-list visibility. The standard
preset's `read`, `bash`, `web_fetch`, and remaining tools stay visible on both
sides.

`scripted_web_native_and_split_tool_root_with_restart` covers config admission,
out-of-contract calls and forged root handles, native/split reads, B restart
with stale-epoch rejection, root withdrawal after A unmount, remount recovery,
and process cleanup. `real_deepseek_web_native_and_split_tool_root` repeats the
native, split, and post-restart split read with real `deepseek-flash`. This is
root-selection evidence; it does not claim preset-scoped migration or other
`allow` filter combinations.

## Test-only Agent driver

The Web profile does not contain the sdk-minimal stdio JSON-RPC server.
`tests/fixtures/web-driver-plugin.mjs` is therefore an explicit test overlay
in B. It uses the public native `ctx.agents.create` API, mounts the requested
preset in the creation `setup` callback, sends a public `followup` message,
waits for `whenIdle`, and returns native Session events over the dedicated
`adapter.dsh.test.webAgent` test contract.

This fixture replaces only the external test driver. It is not a production
browser client, an arbitrary service-forwarding API, or an A-side native
support package. Production tool execution still travels from B's native tool
pipeline through Rust and the named DSH contracts to A.

## Evidence

`scripted_web_native_and_split_read_with_live_restart` covers:

- native Web and split Web model → `read` → tool result → final response;
- the marker in the next scripted model request;
- strict A mount, original module identity, and an A Cordis inventory whose
  fibers are only the original component (including any native optional-service
  child); no adapter support plugin;
- a genuine in-flight B `fs.readText`, stopped after the native handler was
  entered;
- failed in-flight turn, A retaining its PID/epoch, and native Cordis moving
  the business fiber to `PENDING`;
- B restart with a new PID/epoch, native reactivation, and another read;
- Agent disposal and process/socket cleanup.

`real_deepseek_web_native_and_split_read` was explicitly run with
`deepseek-flash`, reasoning off, and at most 512 output tokens for the main
request. Native Web, split Web, and post-restart split Web each produced one
real `read` call, a non-error result containing the file marker, and the
requested final answer. No live overlay mounted the scripted model. The real
credential was injected only into B/native baseline, and A retained its dummy
credential.

## Interactive browser verification

`manual_web_browser_split` keeps the split host running and exposes B's
ordinary tokenized Web URL. It does not insert the native Agent test driver or
the scripted model. Set the credential in the invoking shell, then run:

```sh
export DEEPSEEK_API_KEY='...'
RUSTUP_TOOLCHAIN=1.97.1 CARGO_TARGET_DIR=/tmp/unified-adapter-pr01 \
cargo test --manifest-path adapter/Cargo.toml -p unified-adapter-dsh \
  --test web-tool-fs manual_web_browser_split -- --ignored --exact --nocapture
```

The terminal prints the A/B PIDs, a temporary workspace, the exact prompt and
the expected marker. Wait for `B stdout | dsh web: ...` and open the complete
URL, including its token. Keep the `standard` preset and
`deepseek-official / deepseek-flash` selection, start a chat, and submit the
printed prompt. The browser should show one `read` call and the marker in the
final response.

After the result completes, return to the same terminal and press **Enter**,
not Ctrl+C. The runner then reads B's actual `dsh.fs.readText` mirror count,
requires at least one browser-driven A→Rust→B call, and shuts down both
workers. A successful run ends with the test passing. Closing the browser tab
alone does not stop the runner.

## Not established by this slice

- splitting any preset-scoped component while retaining per-Agent scope;
- preset-scoped or filtered `tool-registry-native` variants beyond the
  unfiltered Web root;
- `tool-web`, `ctx.web` provider selection/readiness, Web search/fetch, or the
  `agents`/credential/provider event family;
- browser HTTP/WebSocket/Typert RPC, authentication cookies, UI bundles, HMR,
  Session projection streams, or remote client behavior;
- `read_image`, attachments/blob transport, file mutation, Bash, or any other
  Web/base component;
- Windows PowerShell or platform-specific UI/sandbox behavior;
- replacing B's native Agent Loop or Web host with Rust implementations.

Those paths require their own contracts and behavioral evidence. This document
does not promote the single text-read result into general Web compatibility.
