# sdk-minimal component verification matrix

This matrix covers the pinned `@deepseek-ai/dsh-sdk-minimal@0.3.0-rc.4` bundle,
not the larger DSH application. Its `cordis.patch.yml` has 39 distinct entries;
37 are enabled on Linux. `terminal-pwsh` and `persistent-pwsh` are Windows-only.
Tests use a fresh temporary `DSH_HOME`, so user patches cannot change this tree.

A clean default profile exposes `read_image` and `bash` to the model. The
existing text-`read` cases deliberately enable `read` and disable image/write/edit
operations through a test overlay. A text-read result is not evidence for
`read_image`, and a successful process start alone is not functional evidence.

Live cases use the external `deepseek-flash` provider with reasoning disabled.
The `/models` endpoint reports both `deepseek-flash` and `deepseek-v4-pro`; the
[official pricing](https://api-docs.deepseek.com/quick_start/pricing/) identifies
Flash as the cheaper tool-calling model. No live acceptance case inserts the
repository's scripted model.

| Profile id | Native package / role | Model-visible seam | Current evidence or precise boundary |
|---|---|---|---|
| `sdk-app-startup` | `dsh-sdk-app`; host startup | SDK host, not a tool | Not a leaf: SDK server and loader consume host startup state. |
| `sdk-jsonrpc-server` | `dsh-sdk-jsonrpc-server` | stdio JSON-RPC | Not independently split; moving it changes the B host/stdio boundary. |
| `deepseek-llm-api-extensions` | request-extension registry | Indirect request fields | Requires reverse service export; no standalone tool result. |
| `session-log-deepseek` | request/session logging | Indirect request fields | Requires extensions and Session contracts; no leaf model assertion. |
| `plugin-package-inventory-deepseek` | package inventory | Indirect | Requires loader, agents, and extension contracts. |
| `deepseek-auth` | DeepSeek credential provider | Every live request | Requires reverse credential service and an explicit secret boundary. |
| `llm-deepseek` | official DeepSeek adapter | Every live request | Blocked for faithful split by async streaming and credential ownership; not emulated. |
| `sandbox` | local sandbox provider | Indirect shell policy | `danger-full-access` makes a plain Bash turn weak evidence; needs an observable policy case. |
| `filesystem` | `dsh-fs-local` | Native `read` consumer | **Live native/reverse-split passed, including B restart**, in `real_deepseek_native_and_reverse_split_fs_local_read`; B's native tool-fs called A's original fs through Rust. |
| `attachment-local` | local attachment store | `read_image` | Native image path exercised by `real_deepseek_native_read_image`; reverse attachment/blob split remains uncovered. |
| `tool-fs` | `dsh-tool-fs` | Text `read`; default `read_image` | **Live text native/split passed, including B restart**, in `real_deepseek_native_and_split_read`; **live native image passed** in `real_deepseek_native_read_image`. Live-model image split and write/edit remain uncovered; offline native/split evidence exists in `sdk-minimal-tool-fs-mutations`, `-stream`, and `-image`. |
| `working-directory` | owner-scoped cwd service | Indirect tool cwd | Needs reverse service plus projection handles and exact Session identity. |
| `working-directory-context` | prompt context contribution | System prompt | Listens to `system-prompt/assemble`; requires ordered event forwarding. |
| `session-projection` | projection registry | Indirect | Core reverse service; schemas, projection handles, and events are not a simple method proxy. A separate Web `tool-todo` split path covers registration, schema sync `parse`, handle lifetime and change-feed identity; that is not an `sdk-minimal` profile result. |
| `token-meter` | token accounting | Compaction | Depends on projections/Session events; one ordinary turn is not split evidence. |
| `compaction-basic` | compaction engine | Summary requests | Requires LLM streaming plus agent/session event and interception semantics. |
| `image-offload` | image compaction/offload | Image error paths | Requires image fixtures, event forwarding, and attachment routing. |
| `sandbox-policy` | shell policy resolver | Indirect shell policy | Requires reverse service, projections, and prompt lifecycle. |
| `subprocess` | `dsh-subprocess-local` | PTY backend | Requires reverse process handles and faithful terminal `Readable` streaming. |
| `pty` | `dsh-terminal` | Persistent Bash | Requires reverse owner-scoped PTY service and backend registration semantics. |
| `terminal-bash` | native PTY backend | Indirect `bash` | Candidate after stream/handle contracts; requires `registerBackend`, sandbox, subprocess, and cwd. |
| `timer` | Cordis timer | None directly | Movable but a normal model turn is not meaningful independent evidence. |
| `llm` | model adapter registry | Every request | Requires reverse registry and async-stream response contracts. |
| `session` | `dsh-session-store` | Session core | Requires reverse store, events, and object lifetime; not a leaf tool. |
| `session-title` | title side effects | Session title | Requires Session/Agent/projections and event forwarding. |
| `system-prompt` | prompt assembly service | Every request | Requires reverse prompt service and ordered assemble events. |
| `tools` | tool registration/dispatch core | Every direct tool | Requires reverse core service, not merely moving registry configuration. |
| `tool-registry-native` | native root registry | Tool enumeration/dispatch | **Live native/split passed, including B restart**, in `real_deepseek_native_and_split_tool_root_read`; scoped to the allow-filter root. |
| `mcp-resources` | MCP resource tools | Conditional | No MCP provider is configured; no synthetic provider is used to claim coverage. |
| `agent` | Agent factory | SDK/agent-loop core | Requires reverse factory and exact Agent/Session lifetime. |
| `llm-retry` | model retry interceptor | Error recovery | Requires request-error events, projections, and genuine retryable failures. |
| `jobs` | local jobs service | No default control tool | No direct model entry in this profile. |
| `agent-loop` | native Agent Loop | Entire turn | Requires seven large service groups and streaming; B remains native in all current cases. |
| `persistent-bash` | `dsh-tool-bash-persistent` | `bash` | **Live native/split passed, including B restart**, in `real_deepseek_native_and_split_bash`; real PTY, marker, and explicit kill checked. |
| `sessions` | JSONL persistence | Session persistence | Requires reverse persistence/flush/event contracts. |
| `session-data-persisted` | Session data factory | Agent data core | Requires reverse data objects and checkpoint semantics. |
| `session-checkpoint-policy` | checkpoint interceptor | Request/tool checkpoints | Requires event/interceptor forwarding and multiple core services. |
| `terminal-pwsh` | Windows PTY backend | Windows only | Not applicable to this Linux run. |
| `persistent-pwsh` | Windows persistent shell | Windows only | Not applicable to this Linux run. |

## Evidence rules

- A split case must show the actual A mount and its native dependency list, not
  merely an intended target or an empty hard-coded array.
- Native and split comparisons use the same model, prompt, system prompt, tool
  configuration, and bounded output. Model text may vary; tool calls and results
  must satisfy independent semantic assertions.
- B stop/restart, stale references, authorization failures, and resource cleanup
  are separate deterministic counterexamples. They are not counted as live-model
  calls unless the live test actually repeats the turn after restart.
- Components requiring streams, ordered events, projections, or reverse core
  objects stay explicitly blocked until those semantics exist. Disabling a
  component while an unrelated model answer still succeeds is not acceptance.
