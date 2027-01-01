# Unified plugin adapter: M0 and selected single-component extensions

This independent workspace separates runtime-neutral interoperability
(`interop/`) from ecosystem adapters (`ecosystems/`). It is outside the
kernel's default build and adds no host `main.rs`.

## Implemented topology

```text
Rust DshHost + Kernel + interop supervisor
       │ contract calls / references / cancellation / epochs
       ├── UDS control + sync ── A: native Cordis + original tool + mirrored proxies
       └── UDS control + sync ── B: official dsh --profile sdk-minimal | web
                                   + native service mirror + scripted or live model
```

- A mounts only the unmodified DSH 0.3.0-rc.4 `tool-fs` with read enabled and
  image/write/edit/apply-patch disabled. It does not mount native support
  plugins.
- B boots the official CLI/profile. Its overlay disables the selected native
  row and adds only the adapter standin and deterministic test model (or the
  existing native DeepSeek provider for opt-in live tests).
- The additional `persistent-bash` scenario mounts only the original
  `dsh-tool-bash-persistent` in A and disables that row in B. Its native PTY,
  terminal backend, directory, tools, and all other components remain in B.
- `fs`, `tools`, `systemPrompt`, `terminals`, and `workingDirectory` use
  separate versioned contracts. There is no arbitrary
  `remote.call(service, method, args)` slot.
- Calls enter dedicated `KernelInvoker` services, then use `call_remote` to the
  native provider. This avoids bypassing the kernel and avoids invoker
  recursion.
- Each native Cordis reports full snapshots of services whose providers are
  actually `ACTIVE`. Rust selects predeclared typed proxy components into the
  corresponding target, then mirrors those services into the other process's
  native Cordis with `ctx.provide` and native disposal. No proxy is provided
  before the real service exists, and no adapter-owned lifecycle state machine
  decides when a business fiber starts, stops, or resumes.
- ToA and ToB use independent Kernel scopes. Service discovery does not widen
  the component-specific method bindings: `tool-fs`, persistent Bash, reverse
  fs-local, and the native tool root each retain their authorized contracts.
- Tool callbacks and short service calls pass derived child AbortSignals.
  Cleanup aborts/releases only those derived signals, leaving the parent tool
  execution and its final result intact. Long-lived terminal operations keep
  their native operation-scoped cancellation rather than being cancelled at
  method return. Mirrored sync registration disposers release their remote
  reference after successful native disposal (`binding_retired` counts as
  already withdrawn) without re-running native disposal on a release-only
  retry; `terminals.startSend` handles stay strongly tracked until `done`
  settles and are released afterwards. Mirrored service `replace`/`close`
  keep any still-provided proxy tracked on cleanup or rollback failure for a
  real retry, removing only records whose disposal and withdrawal are both
  confirmed.
- For sdk-minimal, B stdin/stdout remains native SDK JSON-RPC and interop
  frames never use it. The Web profile has no SDK stdio server; its tests use
  a dedicated B-side native Agent driver over interop and leave Web stdout
  unused rather than pretending it is JSON-RPC.

The adapter leaf protocol is not the kernel bridge protocol, S3, or Rutis
protocol 5. It fills the existing Cordis bridge's documented JS object-reference
and synchronous-return gap. See `docs/interop-protocol.md` for exact semantics
and scope.

## Verification

Use the repository-pinned Rust toolchain (currently 1.97.1), Node 24.22.3, and
the pinned DSH release. The default release
path is `../dsh-releases/0.3.0-rc.4` relative to the unified-plugin-layer
checkout. Override it with `AIOS_DSH_ROOT`; override Node with `AIOS_NODE`.

```sh
export AIOS_NODE=/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node

cargo clippy --manifest-path adapter/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path adapter/Cargo.toml --workspace --all-targets

/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node --test \
  adapter/interop/node/test/*.test.mjs \
  adapter/ecosystems/dsh/tests/fixtures/*.test.mjs

python3 verification/check_layout.py
```

The additional `sdk-minimal-service-sync` integration mounts no model or fake
provider. A test controller mounts and disposes the real `dsh-fs-local` in B,
while A's original tool-fs is observed moving through native Cordis
`PENDING → ACTIVE → PENDING → ACTIVE`. The test proves that a missing service
blocks activation, a later real provider releases it, a single-service
withdrawal revokes dependents without killing B, and restoration uses the same
pending fiber. Explicit disposal is tested separately as non-recoverable.

The real `sdk-minimal-tool-fs` integration covers:

- the original SDK turn: scripted model → `read` → native tool result → second
  model request containing the marker → final response;
- strict A mounts, exact read-only config, and independent A/B processes;
- async `execute`, synchronous rendering, and synchronous `fs.processPath`;
- Agent/Session identity returned across service-codec boundaries;
- dedicated-method and forged-identity rejection with native call counts;
- an actual in-flight `fs.readText` stopped with B, A remaining alive;
- B restart with a new epoch and rejection of an old disposer;
- native `systemPrompt.section` disposer rejection as a cleanup counterexample;
- a separate unmodified native sdk-minimal baseline using the same assertions;
- native SDK shutdown, process reaping, and socket/directory cleanup.

The additional `sdk-minimal-tool-bash` integration covers native/split state
parity across two commands, real PTY creation and explicit kill, forged Agent
rejection, an actual in-flight `terminals.startSend` failure, A survival and B
restart, and normal cleanup. Its class-based operation fixture covers a
Promise-valued `done` getter, synchronous `readOutput`, and nested
`agent.ctx.effect` with a callable thenable Cordis disposer. An explicit slow
test also proves a 31-second command is not cut off by a 30-second bridge
timeout.

The reverse `sdk-minimal-fs-local` integration keeps native read-only `tool-fs`
in B while A mounts only the original `dsh-fs-local`. B's dedicated fs proxy
calls A through Rust; `processPath` remains synchronous and the other three
methods remain asynchronous. Tests verify actual A/B invocation counts, strict
mounts, stale B rejection, restart, and cleanup. A separate native-only
`sdk-minimal-read-image` live case exercises the profile's default `read_image`
tool with a tiny local PNG. Image splitting remains blocked on attachment/blob
contracts and is not inferred from the text-read result.

The `sdk-minimal-tool-registry-native` split mounts only the original
allow-filtered root in A and disables that root in B. A dedicated synchronous
`dsh.tools.root.setRoot` contract keeps root/register/include/get/getAll and
disposers synchronous while tool execution stays asynchronous. B preserves
exact ToolDefinition identity through its native registrations view; tests
cover real model enumeration/execution, restart, forged references, and cleanup.

The `web-tool-fs` integration boots the official `--profile web`, whose two
bundles are `dsh-base` followed by `dsh-web-app`. Both native and split runs
remove only `tool-fs` from the generated standard-preset overlay so the
comparison uses the same root registration seam. The native baseline enables
the original read-only component in B; the split disables it in B and mounts
it only in A. The complete remaining Web host and preset stay native in B.
Assertions require `profile=web`, active `webApp`/`webServer`, the standard
preset, and other preset tools alongside exactly one `read` tool.

The `sdk-minimal-tool-fs-mutations` integration adds text write/edit/apply_patch
with official `fs-observation-policy` mounted on both sides. A dedicated
`dsh.fs.mutations` contract exposes the five mutation methods only to ToolFs;
reverse fs-local and other fs consumers keep their read-only contract
and denial tests. The synthetic `dsh.fs.events` seam forwards active
`ctx.emit`/`ctx.waterfall` operations without duplicating them, preserving
observed/intent ordering, original ToolExecution identity, stale-version and
patch-mismatch behavior, synchronous observer failures, and exact `undefined`
intent results when no policy applies. Add/update/delete/move, bare no-policy
writes and patch, disposer retry, reference baselines and process cleanup are
covered. Large streaming reads, images/attachments, sandbox escalation and
preset-scoped migration remain separate phases.

The `sdk-minimal-tool-fs-stream` integration adds `dsh.fs.stream` with explicit
open/next/close stream sessions. B pulls real decoded chunks from the native
iterator; A exposes a local async iterator rather than buffering the whole
file. Cross-chunk UTF-8, the default 10 MiB threshold, read windows/caps,
binary/absent errors, early `return`/`throw`, mid-stream cancellation,
provider unload, B stop/restart and mirror close/retry are covered. Stream
close works from tracked ids even after native fs withdrawal, and direct
signals live through the whole consumption period. Attachments and images
remain outside this phase.

The `sdk-minimal-tool-fs-image` integration completes `read_image`. Base64 is
used only at the adapter boundary: A receives a pure `Uint8Array`, while B's
native attachment store persists the real bytes and returns the actual
`ImageAttachmentRef`. `dsh.attachments.imageLimits` is a frozen synchronous
projection, `saveImage` converts back to bytes on B, and
`dsh.llm.resolveModelInfo` supplies `inputModalities` for the native route
gate. Tests cover PNG/JPEG/WebP/GIF magic and extension handling, caps,
missing files, non-image models, missing attachments, synchronous
`session.requestHeader`, duplicate reads, B store integrity, restart and
unmount. The real DeepSeek native and split/restarted cases are opt-in and were
not rerun during this PR extraction. Confining sandbox escalation and remote
execution hosts are not claimed.

Two known event boundaries are inherited from the reference lineage and kept
explicit: a missing fs actor crosses the wire as `null` (the codec's default
`undefined -> null`), so a B listener distinguishing `actor === undefined`
would diverge from native, and if the A side dies mid-stream, B keeps its open
iterators until the adapter lifecycle stops B; both cases are bounded and the
latter self-heals on mirror close.

The `web-tool-registry-native` integration splits only the unfiltered Web
root registry. Native B runs the official Web profile with the root row
enabled; split B disables only that root and A mounts the original
`tool-registry-native` with `allow` omitted. The standard preset remains
untouched, so `read`, `bash`, `web_fetch`, and the rest of the native catalog
stay visible. Tests cover config admission, out-of-contract and forged root
rejection, B restart and stale epochs, root withdrawal/remount, and real
DeepSeek execution. This does not claim preset-scoped root migration or other
filter combinations.

The `web-tool-bash` integration applies the same root-comparison discipline to
the original persistent Bash package from the **minimal** preset. Both sides
remove only the preset's persistent-bash row and install matching root
`pty`/`terminal-bash` backends; native keeps persistent-bash in B, while split
keeps it only in A. The default Linux behavior covers the upstream default
description and config validation, blank/missing-owner errors, terminal cards,
exit status and signal reset, fresh cwd/env, output clipping and multi-page
scrollback, configured timeout, real caller cancellation, per-owner
serialization, and independent Agents. Existing in-flight `startSend`
interruption, restart, explicit PTY kill, real DeepSeek calls and cleanup stay
in the suite. This does not conflate persistent-bash with standard preset's
separate `tool-bash` package, Windows pwsh, or preset-scoped relocation.

The `web-tool-schedule` integration adds a dedicated `dsh.schedule` contract
for `deliveryLimits/create/list/view/edit`. The default Web tool behavior is
covered: all four tools and guidance, `this_session/new_once/new` targets with
exact cwd/preset data, view/list filtering and pagination, title/prompt/rule/
target/active edits, optimistic-conflict handling, deletion, selector errors,
and declared `ScheduleInputError` mappings. A 34-step native/split matrix,
original in-flight list stop/restart case, and real create/list plus
create→view→edit→delete→not-found DeepSeek cases all passed. The Agent preset
service tag is bound to the same Agent/session and exact native Cordis Context;
direct counterexamples reject cross-Agent contexts, forged tags, wrong channel,
Promise presets, and unauthorized undefined tags. Automatic delivery and the
Schedule service implementation, browser UI, and preset-scoped relocation
remain separate concerns.

The `web-fetch-http` integration moves only the anonymous HTTP provider into
A. A single synchronous `dsh.web.registerFetchProvider` contract installs a
plain provider into B's native WebRuntime; `available` stays synchronous,
`fetch` stays asynchronous, and the caller fiber owns the disposer. B's
original `tool-web`, route readiness, and provider events remain native.
Native/split matrices cover provider metadata, URL policy, redirects and
budgets, content decoding and malformed UTF-8, byte/character limits, custom
User-Agent, timeout and real socket cleanup, cancellation, and connection
errors. Configured mounts replay on restart; values above 60 seconds are
rejected to preserve the 65-second callback boundary. Additional focused
transport-failure tests cover DNS, certificates, unreachable/interrupted
networks and aggregate error classification. Search, credentialed providers,
`tool-web` itself, browser UI, and longer timeout configurations are not
claimed.

The `web-tool-todo` integration adds `dsh.sessionProjections` lifecycle
methods. Registration returns a token whose ready/dispose paths preserve the
native callable-thenable contract and caller-fiber ownership. Per-method sync
rules allow Zod `parse`, `session.append`, the restricted `dsh.tools.lookup.get`, and projection
`stateOf` without changing other handle methods into synchronous calls;
projection schema `parse` callbacks are also explicitly synchronous. Tests
cover single/parallel policy, empty/latest-write/turn reset, validation,
counts and presentation, plus opt-in reminder thresholds, counter reset,
rejected/aborted steps, tool visibility, truncation, restart, and disposal
retry. Reminder messages use the real preStep waterfall with forwarded
`prepend`/`global` options and a payload-Agent scope carrier; they are not
injected by the test driver. Registration argument callbacks are normalized per registration and, with
ready-handle references, released on disposal (zero caller callback/remote
consumer references after unmount and drain; PR02's canonical ToolExecution
Agent handle remains for the Agent lifetime), and unchanged projection
apply/view results preserve native state identity so the isolated `todos`
change feed matches native. The reminder/change-feed overlay disables the two
unrelated ptc/cordis preset declarations so A's `todos` definition is
authoritative; other tests keep those eager preset registrations native to
verify unmount removes exactly A's projection references and listeners.

The `web-skill-filesystem` integration moves only the original filesystem
Skill provider. B keeps its native SkillRegistry and `tool-skill`; A does not
mount a second native `dsh-skill`. A dedicated `dsh.skills.provider` alias
exposes only synchronous `registerProvider`, while provider `list/get` stay
asynchronous and `control.invalidate`/disposal stay synchronous. The original
watcher, frontmatter parsing and `undefined` not-found behavior are preserved.
Explicit mount configuration is replayed on restart/remount, and selected
handle-call cleanup releases per-call signals and Agent-scope references.
Tests cover native/split Skill loading, watch invalidation, a genuine
in-flight provider read stopped with B, new-epoch recovery, unmount watcher
quiescence and real DeepSeek. A separate `watch:false` case proves B's native
`fs/observed` synchronously drives A's `observeHostMutation`, refreshes the
next snapshot and increments `skills/change`, while project-rank precedence
and listener disposal hold. This is the root provider seam, not scoped
preset-provider or remote-exec-host migration.

The `web-tool-skill` integration moves the original Skill loader and both
`agent/pre-step` listeners. B retains its native SkillRegistry, providers,
Agent loop and Session history. Async `dsh.skills.list/get/snapshot` preserve
scope identity and `undefined`; synchronous `workingDirectory.host` and
`session.eventAt` retain native reads. The dedicated preStep bridge preserves
listener order, the real `next` continuation, short-circuiting and native
repeated-next rejection, then releases continuation references without
replacing the decision. Tests cover Skill loading, catalog entries,
`/user-only` injection, errors, restart, exact reference baselines and real
DeepSeek. Configured mounts additionally prove exact description truncation,
excludedSkills disappearing from the model catalog/load/user gesture while
B's native registry still lists and loads the skill, safe-integer and
skill-name validation, and replay. Preset-scoped migration and remote
execution hosts are not claimed.

Web has no SDK stdio entry point, so a test-only B fixture drives the public
`ctx.agents.create` / `followup` / `whenIdle` API and returns native Session
events through a dedicated test contract. It is not a production transport or
an A-side support plugin. Offline coverage includes actual in-flight reads and
B termination, A's native `PENDING` state, restart with a new epoch, and
another successful call. Live cases repeat native, split, and post-restart
split turns with DeepSeek. Only the documented Web tool-fs, tool-root,
persistent Bash, Schedule, HTTP fetch-provider, todo, filesystem Skill-provider
and Skill loader paths are covered; see
[Web profile verification](docs/web-profile-verification.md).

`AIOS_DSH_TEST_STOP_BEFORE_READ`,
`AIOS_DSH_TEST_STOP_BEFORE_TERMINAL_SEND`,
`AIOS_DSH_TEST_STOP_BEFORE_SCHEDULE_LIST`,
`AIOS_DSH_TEST_STOP_BEFORE_SKILL_GET`,
`AIOS_DSH_TEST_CLOSE_ENDPOINT_FLAG`, and
`AIOS_DSH_TEST_DISPOSE_ERROR` are opt-in fault-injection file paths used only
by these scenarios. `AIOS_DSH_TEST_KILL_RECORD_FILE` is an opt-in test-only
JSONL path where B's mirror handler appends a record after a real
`terminals.kill` succeeds, letting tests verify PTY disposal after B has
stopped. All are inert when unset (or when their fault files are absent).

Additional lifecycle cases verify external `SIGKILL` of B without
`stop_provider` for both `DshHost` and `DirectToolHost` (automatic
`ServiceMirror` / Kernel target withdrawal, A pid/epoch preservation, DSH
native fiber PENDING, then restart and real tool recovery) and ordered
`DshHost::shutdown` (unmounts a live persistent Bash PTY through B before
stopping B, skips unmount when never mounted, and reports disposal failures
or an unhealthy or exited A instead of returning false success).

### Live DeepSeek and slow opt-in tests

Live tests are ignored by default and use the lowest-priced currently listed
`deepseek-flash` model with reasoning disabled and at most 512 output tokens.
The credential is read only from `DEEPSEEK_API_KEY`; it is never written to an
overlay or fixture. Native and split runs use the same prompt and tool config,
and assertions inspect actual `tool/call` and non-error `tool/result` events.

```sh
export DEEPSEEK_API_KEY='...'
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test sdk-minimal-tool-fs real_deepseek_native_and_split_read -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test sdk-minimal-tool-bash real_deepseek_native_and_split_bash -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test sdk-minimal-fs-local real_deepseek_native_and_reverse_split_fs_local_read -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test sdk-minimal-tool-registry-native real_deepseek_native_and_split_tool_root_read -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test sdk-minimal-read-image real_deepseek_native_read_image -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test sdk-minimal-read-image real_deepseek_native_split_and_restarted_read_image -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test sdk-minimal-tool-fs-mutations real_deepseek_native_split_and_restarted_text_mutations -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test sdk-minimal-tool-fs-stream real_deepseek_large_file_read_uses_stream_text -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test web-tool-fs real_deepseek_web_native_and_split_read -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test web-tool-bash real_deepseek_web_native_and_split_bash -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test web-tool-schedule real_deepseek_web_native_and_split_schedule -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test web-tool-schedule real_deepseek_web_native_and_split_schedule_crud -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test web-fetch-http real_deepseek_web_native_and_split_fetch -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test web-tool-todo real_deepseek_web_native_and_split_todo -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test web-tool-registry-native real_deepseek_web_native_and_split_tool_root -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test web-skill-filesystem real_deepseek_web_native_split_and_restarted_skill_filesystem -- --ignored
cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test web-tool-skill real_deepseek_web_native_split_and_restarted_tool_skill -- --ignored
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test correlation-id-generator real_deepseek_calls_original_openclaw_tool -- --ignored
cargo test --manifest-path adapter/ecosystems/claude-code/Cargo.toml \
  --test dice-tool real_deepseek_calls_original_claude_mod -- --ignored

cargo test --manifest-path adapter/ecosystems/dsh/Cargo.toml \
  --test sdk-minimal-tool-bash scripted_bash_callback_exceeds_thirty_seconds -- --ignored
```

The [live DeepSeek report](docs/live-deepseek-verification.md) lists every
executed external-model case. The
[sdk-minimal component matrix](docs/sdk-minimal-component-matrix.md)
inventories all 39 bundle entries and records each live result or exact
architectural boundary; it does not treat the other components as implicitly
compatible.

## Direct external tool pilots

Two independent pilots reuse `DirectToolHost` without changing the original
plugin sources. Core registration services are mounted before A loads its
plugin; B runs the complete native sdk-minimal application with no component
disabled. Successful SDK registrations form a catalog used for process-scoped
restoration and complete withdrawal, not a second plugin lifecycle manager.

- `ecosystems/openclaw`: original `correlation-id-generator`; synchronous
  `api.registerTool` reaches B's native `ctx.tools.register`, retaining the
  native four-argument execute and `content/details` projection.
- `ecosystems/claude-code`: original `dice-tool` Mod; awaited native DSH
  `agent/created` drives `session.start`, native `tools/execute` drives direct
  `tool.call`, and a dedicated continuation-token method implements the
  supported unchanged `next(e)` path. `{ result, isError }` is projected into
  DSH's canonical result. The `mcp__` prefix is only Claude Code's tool naming
  rule; there is no MCP server or transport.

See their local READMEs for contracts and fixture provenance. Run:

```sh
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --all-targets
cargo test --manifest-path adapter/ecosystems/claude-code/Cargo.toml --all-targets

/home/10361094/Desktop/hxli/code/aios/unified-plugin-layer/claude-code-release/node_modules/@anthropic-ai/claude-code-linux-x64/claude \
  plugin test adapter/ecosystems/claude-code/tests/fixtures/dice-tool
```

The integration includes native callback checks, model tool/result events,
invalid arguments, forged-callback rejection, B stop/restart, stale-reference
rejection, fail-once disposal retry, live-B transport-loss rejection, per-call
signal accounting, and cleanup. These are two direct-tool proofs, not general
OpenClaw or Claude Code plugin-system compatibility.

## M0 scope limit

The baseline supports the **sdk-minimal tool-fs text read, text mutations,
streamText large-file read, and read_image split paths plus the small generic
call/reference/process skeleton** described above. The selected
**persistent-bash**, reverse **fs-local read**, and allow-filtered
**tool-registry-native** extensions are additionally verified. The official
Web (`dsh-base` + `dsh-web-app`) profile also has native/split/restart evidence
for root-registered read-only **tool-fs**, **persistent-bash** under the
minimal preset, **tool-schedule** default CRUD behavior, the unfiltered
**tool-registry-native** root, the anonymous **web-fetch-http** provider, root
**tool-todo** with native projection/reminder behavior, the root
**skill-filesystem** provider, and **tool-skill** loading/catalog hooks. This
is not a claim that every sdk-minimal or Web component can already be split.
The implementation does not claim:

- every DSH service, sandbox escalation/execution-host confinement, general
  events, or all hook modes;
- Web browser RPC/UI compatibility, splitting `tool-web` itself, general preset
  relocation, or any Web component beyond the documented root-registered text
  `read`, persistent Bash, Schedule default CRUD, unfiltered tool-root, HTTP
  fetch-provider, todo, filesystem Skill-provider and Skill loader catalog
  cases;
- general OpenClaw or Claude Code compatibility beyond the two documented
  direct-tool pilots, including gateways, channels, skills, agents, general
  hooks, UI, or MCP support;
- replacement of the native B Agent Loop with a completed Rust core loop;
- arbitrary JavaScript Futures, generators, async iterables, or transparent
  behavior for every class instance;
- detection of every distributed or thread-pool deadlock.

The wait graph handles independent synchronous cycles. A nested reference
callback may return to the ancestor actively pumping it. Explicit release
removes one grant and destroys the owner's local object only after the last
grantee is gone (or after an owner-wide revocation). Owner-side signal aborts
are broadcast to current grantees.
