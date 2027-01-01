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

The first vertical slice is the original `dsh-tool-fs` text `read` path with
image/write/edit/apply-patch disabled. Later sections in this document cover
persistent Bash, Schedule, the HTTP fetch provider and Todo/Projection slices.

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

## Persistent Bash and Schedule slices

`web-tool-bash` compares persistent Bash under the official Web minimal preset.
Both native and split overlays remove only the preset's persistent-bash row and
install matching root `pty`/`terminal-bash` backends; native keeps the original
persistent-bash component in B, split mounts it only in A. The component's
default config/description, custom config admission and replay, blank and
missing-owner errors, terminal cards, exit/signal reset, fresh cwd/env, output
clipping and multi-page scrollback, configured timeout, real caller cancel,
per-owner serialization and independent Agents are checked. The suite also
covers in-flight `startSend` interruption, restart, explicit PTY kill and
cleanup. Per-execution ToolExecution/signal/scoped-service references are
released when the tool callback settles; the canonical Agent reference remains
cached for the Agent lifetime so persistent Bash owner identity survives turns.

`web-tool-schedule` adds a dedicated `dsh.schedule` contract for
`deliveryLimits/create/list/view/edit` while the Host Schedule service remains
native in B. It verifies the four original tools and guidance, exact
`this_session/new_once/new` target data, list filtering/pagination, edit/conflict/
delete/selector errors, and native `ScheduleInputError` mappings. The 34-step
native/split matrix compares default behavior side by side. Schedule's
`agentPresets` service is bound to the same Agent/session and exact native
Cordis Context; direct unit counterexamples reject cross-Agent contexts,
forged tags, wrong channel, Promise presets and unauthorized `undefined`
values. Automatic task delivery and the Host Schedule implementation remain
native B concerns.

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

### Browser entries for persistent Bash and Schedule

`manual_web_browser_bash_split` and `manual_web_browser_schedule_split` follow
the same manual rules: real `DEEPSEEK_API_KEY` is injected only into B (A keeps
its dummy credential), B boots the official `web` profile with `pipe_stdio=true`
and forwards its tokenized `dsh web:` URL, and neither overlay mounts `mock-llm`
or `dsh-web-test-driver`.

Persistent Bash (split `persistent-bash` in A; `minimal` preset in B):

```sh
export DEEPSEEK_API_KEY='...'
RUSTUP_TOOLCHAIN=1.97.1 CARGO_TARGET_DIR=/tmp/unified-adapter-pr02 \
cargo test --manifest-path adapter/Cargo.toml -p unified-adapter-dsh \
  --test web-tool-bash manual_web_browser_bash_split -- --ignored --exact --nocapture
```

Open the complete tokenized URL, select the `minimal` preset and
`deepseek-official / deepseek-flash`, and start a new chat. The terminal prints
two exact prompts: Prompt 1 exports `AIOS_BASH_MANUAL_STATE`, runs `cd /tmp`, and
prints a first marker via one `bash` call; Prompt 2 prints a second marker with
`$PWD` and that variable via one `bash` call. Submit Prompt 2 in the **same** chat
after Prompt 1 completes and verify the expected second output line
(`AIOS_MANUAL_BASH_SECOND_OK_20261227:/tmp:AIOS_MANUAL_BASH_ENV_OK_20261227`). Then press **Enter** in the runner
terminal (not Ctrl+C): it requires B `dsh.terminals.spawn >= 1` and
`dsh.terminals.startSend >= 2`, then stops/shuts down both workers and checks
process and interop socket cleanup.

Schedule (split `tool-schedule` in A; `standard` preset in B):

```sh
export DEEPSEEK_API_KEY='...'
RUSTUP_TOOLCHAIN=1.97.1 CARGO_TARGET_DIR=/tmp/unified-adapter-pr02 \
cargo test --manifest-path adapter/Cargo.toml -p unified-adapter-dsh \
  --test web-tool-schedule manual_web_browser_schedule_split -- --ignored --exact --nocapture
```

Open the complete tokenized URL, keep the `standard` preset and
`deepseek-official / deepseek-flash`, and submit the single printed prompt in a
new chat. It calls `schedule_create` once with `target="this_session"` and the
two-real-line future `2099-12-31` yearly `rrule`, calls `schedule_view` on the
returned id, then calls `schedule_edit` with `action="delete"` on that same id so
no test task remains. Wait for the printed final marker
`AIOS_MANUAL_WEB_SCHEDULE_DONE_20261227` in the browser, then press **Enter** in
the runner terminal. The runner requires B `dsh.schedule.create`,
`dsh.schedule.view`, and `dsh.schedule.edit` each `>= 1`, then performs the same
orderly shutdown and process/socket cleanup assertions. Each run uses a fresh
temporary `DSH_HOME` that is removed on exit.

## HTTP Fetch provider and Todo/Projection slices

`web-fetch-http` mounts the original `@deepseek-ai/dsh-web-fetch-http` provider
in A and registers it through the mirrored `dsh.web.registerFetchProvider`
contract while the untouched Web standard preset's `tool-web` runs in B. The
native and split paths cover provider selection/readiness callbacks, sync
`available` versus async `fetch`, redirects/encoding/caps, transport failures,
real HTTP socket cancellation, B restart, config admission/replay and unmount
with exact zero reference baselines after drain.

`web-tool-todo` mounts the original `@deepseek-ai/dsh-tool-todo` in A and
mirrors `dsh.sessionProjections`, the restricted `dsh.tools.lookup.get` lookup and a minimal synthetic
`dsh.agent.preStep.subscribe` to B's native standard-preset session/projection
agents. Tests compare native and split `todo_write`, persisted projections,
reminder threshold/truncation/reset behavior, rejected and aborted pre-steps,
B restart, unmount cleanup and reference baselines. The tests also assert that
`prepend` ordering keeps the reminder after regular pre-step context and that
the `todos` projection change feed matches native exactly (no spurious changes
from unrelated events). The reminder/change-feed overlay disables the two
unrelated ptc/cordis preset declarations whose eager tool-todo registration
would otherwise shadow A's `todos` definition; the other todo split tests keep
those presets enabled to verify that A unmount releases only A's projection
reference.

## Filesystem Skill provider and Tool Skill slices

`web-skill-filesystem` mounts the original `@deepseek-ai/dsh-skill-filesystem`
provider in A and mirrors `dsh.fs` (including `listDir`),
`dsh.skills.provider.registerProvider` and `dsh.fs.events.subscribeObserved`.
Tests compare native and split skill discovery across default and custom roots,
watch-driven `fs/observed` mutation propagation versus `watch: false` scans,
repeated mount/unmount with exact subscribe/release counts, and root
restart/re-mount behavior.

`web-tool-skill` mounts the original `@deepseek-ai/dsh-tool-skill` in B and
mirrors `dsh.agents`, `dsh.tools`, `dsh.skills`, `dsh.workingDirectory.host`
and `dsh.agent.preStep` with the B-side `sessionSnapshot` materialization.
Tests compare native and split skill turns byte-for-byte (injected catalog and
skill body), unknown-skill `SkillError` restoration, prepended-listener
ordering with scoped `this`, real in-flight `dsh.skills.get` SIGSTOP stops,
provider restart with epoch invalidation, config admission and strict
reference-count hygiene; the retained exec-snapshot agent child (no
`dsh.tools.result` bridge yet) is documented and bounded in the test.

## Not established by this slice

- splitting any preset-scoped component while retaining per-Agent scope;
- preset-scoped or filtered `tool-registry-native` variants beyond the
  unfiltered Web root;
- Web search provider selection/readiness or Web search itself, or the
  `agents`/credential/provider event family beyond the HTTP fetch and
  Todo/Projection paths above;
- browser HTTP/WebSocket/Typert RPC, authentication cookies, UI bundles, HMR,
  browser Session projection stream transport beyond the Todo/Projection
  registration path, or remote client behavior;
- `read_image`, attachments/blob transport, file mutation, non-persistent
  standard Bash, automatic Schedule delivery, or any other Web/base component
  beyond the filesystem Skill provider/loader slices below;
- Windows PowerShell or platform-specific UI/sandbox behavior;
- replacing B's native Agent Loop or Web host with Rust implementations.

Those paths require their own contracts and behavioral evidence. This document
does not promote these slices into general Web compatibility.
