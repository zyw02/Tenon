# Live DeepSeek verification

## Model and isolation

The live runs query `https://api.deepseek.com/models`, which returned
`deepseek-flash` and `deepseek-v4-pro`. The
[official pricing table](https://api-docs.deepseek.com/quick_start/pricing/)
shows Flash as the cheaper tool-calling model, so every case uses
`deepseek-flash`, reasoning off, and at most 512 output tokens.

No live overlay inserts `mock-llm` or another scripted model. The credential is
read from `DEEPSEEK_API_KEY` and injected only into B's official provider or an
independent native baseline. Every A worker spec overrides the inherited value
with `unified-adapter-m0-not-a-credential`. Credentials are not written to overlays,
fixtures, source control, or this report.

## Executed live cases

The original seven ignored tests below were explicitly executed and passed.
Seven subsequent Web cases were also explicitly executed and passed on
`feat/unified-plugin-adapter-20261227`, bringing the executed total to fourteen.
Five additional PR04/PR05 cases in the table are carried as opt-in tests but
were not rerun during this PR extraction and are not included in that count.

| Test | Native evidence | Adapted evidence and restart |
|---|---|---|
| `real_deepseek_calls_original_openclaw_tool` | Original OpenClaw callback and native `content/details` | Real model calls `generate_correlation_id`; final response contains the same ID. Repeated after B restarts with a new epoch. |
| `real_deepseek_calls_original_claude_mod` | Upstream Claude `plugin test` also passes independently | Real model produces one d6 and one d1 call. Results are paired by call ID; valid text, native error, and metadata are checked. Repeated after B restart. |
| `real_deepseek_native_and_split_read` | Complete native sdk-minimal text read | A runs only original read-only tool-fs; real marker/result/final response checked. Repeated after B restart. |
| `real_deepseek_native_and_split_bash` | Complete native sdk-minimal persistent Bash | Real PTY output contains the command marker; explicit kill is observed. Repeated after B restart. |
| `real_deepseek_native_and_reverse_split_fs_local_read` | Native tool-fs over native fs-local | B keeps native tool-fs while A runs only original fs-local. Both sides record the real read; repeated after B restart. |
| `real_deepseek_native_and_split_tool_root_read` | Complete native root registry | A runs only the original allow-filtered native root. Real tool enumeration and execution preserve ToolDefinition identity; repeated after B restart. |
| `real_deepseek_native_read_image` | Native default `read_image` with a local 8×8 PNG | Native-only by design. The result must contain an image block with PNG media type, non-empty attachment ID, and 8×8 dimensions. No image-split claim is made. |
| `real_deepseek_native_split_and_restarted_read_image` | Native and split `read_image` with B's real attachment store | Opt-in case carried by PR04; not rerun in this PR extraction. A runs original tool-fs with readImage enabled; image block/attachment ID/dimensions and store bytes are asserted, then repeated after B restart. |
| `real_deepseek_native_split_and_restarted_text_mutations` | Native sdk-minimal with official `fs-observation-policy` | Opt-in case carried by PR04; not rerun in this PR extraction. A runs original tool-fs with read/write/edit/apply_patch enabled; write→read→edit→apply_patch content and final response are asserted, then repeated after B restart. |
| `real_deepseek_large_file_read_uses_stream_text` | Native sdk-minimal with a large text file and real incremental stream | Opt-in case carried by PR04; not rerun in this PR extraction. A runs original tool-fs with a forced small stream threshold; large-read result/final response and streamed chunks are asserted without readText fallback. |
| `real_deepseek_web_native_and_split_read` | Official `web` profile (`dsh-base` + `dsh-web-app`), standard preset, and root read-only tool-fs | A runs only original read-only tool-fs; B retains the other native Web components and `fs-sandbox`. Real call/result/marker/final response checked, then repeated after B restart. |
| `real_deepseek_web_native_and_split_tool_root` | Official `web` profile, standard preset, and the unfiltered unscoped native root | A runs only original `tool-registry-native` with `allow` omitted. Real read/result/final response and full catalog visibility checked, then repeated after B restart with a fresh root selection. |
| `real_deepseek_web_native_and_split_bash` | Official Web profile, minimal preset, and matching root PTY/backend | A runs only original persistent-bash; B retains the other Web components and native terminal backend. Real command marker/final response checked, then repeated after B restart. |
| `real_deepseek_web_native_and_split_schedule` | Official Web profile, standard preset, and native Host Schedule service | A runs only original tool-schedule; real `this_session` task creation checked. B restart requires genuine child-fiber/tool recovery before another create. The clarified multiline-RRULE case passed twice consecutively. |
| `real_deepseek_web_native_and_split_schedule_crud` | Official Web profile, standard preset, and the four original Schedule tools | Native/split/restarted create→view→title edit→view→delete→not-found sequence, exact results and service counts checked. The offline 34-step matrix additionally covers new targets, filters, pagination, pause/resume, conflicts and declared input errors. |
| `real_deepseek_web_native_and_split_fetch` | Official Web profile, standard preset, native tool-web, and a local HTTP endpoint | A runs only original web-fetch-http; B's native WebRuntime selects the mirrored provider. Real status/marker/final response checked, then repeated after B restart without duplicate provider registration. |
| `real_deepseek_web_native_and_split_todo` | Official Web profile, standard preset, and native Session Projection infrastructure | A runs only original tool-todo; real `todo_write` counts, trimmed items, projection, and final response checked. B restart requires fresh projection/tool registration without duplicates. |
| `real_deepseek_web_native_split_and_restarted_skill_filesystem` | Official Web profile, standard preset, native SkillRegistry and tool-skill | Opt-in case carried by PR05; not rerun in this PR extraction. A runs only original skill-filesystem. Real Skill load/body/final response checked, then repeated after B restart with the same provider config and no duplicate registration. |
| `real_deepseek_web_native_split_and_restarted_tool_skill` | Official Web profile, standard preset, native SkillRegistry and preStep waterfalls | Opt-in case carried by PR05; not rerun in this PR extraction. A runs only original tool-skill. Real skill call/body/final response checked, then repeated after B restart with canonical Agent identity and fresh continuation references. |

Commands are listed in `adapter/README.md`. They remain `#[ignore]` by default
so ordinary offline tests never require a credential or external network.

## Native service-synchronization evidence

`native_service_sync_gates_tool_fs_without_fake_providers` is a separate
model-free integration case. A test controller mounts and disposes the real
`dsh-fs-local` in B while A's original tool-fs follows native Cordis
`PENDING → ACTIVE → PENDING → ACTIVE`. Missing services never receive a
placeholder proxy; activation, withdrawal, and recovery are driven by the
actual providers' strict `ACTIVE` snapshots. Explicit disposal is distinguished
from dependency loss.

## Regression evidence after the live cases

- Adapter default Rust tests: **60 passed**; live/slow opt-in cases excluded.
- Node tests: **27 passed**, including root sync rules, non-duplicated
  endpoint reference accounting.
- Original Claude Code plugin test: **1 passed**.
- Kernel `extension_contract`: **21 passed**.
- The explicit 31-second persistent Bash callback test also passed; it was not
  cut off by the old 30-second callback timeout.
- Adapter Clippy with warnings denied, formatting, and kernel layout checks:
  passed.
- Independent focused reviews of the direct tools and new DSH splits found no
  remaining P0/P1 issue. Their credential, call-ID pairing, reference-count,
  and image-assertion notes were fixed and retested.

## SDK-translation follow-up

The subsequent SDK/event-translation refactor passed the 60 default Rust
tests, 27 Node tests, native Claude `plugin test`, kernel contract/layout
checks, and the 31-second callback case. New counterexamples verify withdrawal
of an unknown-outcome registration, replay-safe `.catch` with no duplicate
downstream execution, and preservation of native metadata plus
`additionalContexts` through delegation. All seven live cases above were then
rerun against the refactored implementation with `deepseek-flash` and passed,
including both external plugins and all five DSH cases. No live overlay used a
mock model.

## Web follow-up regression

The Web, PR04 filesystem and PR05 Skill slices passed the complete adapter
default Rust workspace run, the full Node fixture suite (including Schedule
reference authorization, preserve-undefined, scoped release policy, per-method
sync, projection lifecycle retry, callback signal cancellation, fetch transport
failure classification, fs mutation/event seams, cancellable stream sessions,
attachments/LLM image services, mock model metadata, the Skill provider
registration/disposer/invalidate lifecycle, subscribeObserved bridging, and
mock model prompt rules), Clippy with warnings denied, formatting, and the
focused offline native/split/in-flight/restart integrations. Earlier live Web
cases passed independently with no mock model; the carried PR04/PR05 opt-in
live cases in the table were not rerun during this PR extraction. The exact
comparison seam and the test-only native Agent driver are documented in
[Web profile verification](web-profile-verification.md). These results do not
change the historical scope of the earlier 60-test/7-live baseline recorded
above.

## Boundary

Four sdk-minimal components have offline single-component split evidence:
`tool-fs` (text read, text mutations, streamText large-file read, and
read_image), `persistent-bash`, `fs-local` (read path), and
`tool-registry-native` (allow-filter root). The carried live cases include the
additional mutation, large-stream, and split/restarted image scenarios; this
PR extraction did not rerun those opt-in live cases. This is not a claim that
all 37 Linux-enabled components are split or fully compatible. See
[the full component matrix](sdk-minimal-component-matrix.md) for every
component's status and its exact streaming, event, projection,
reverse-service, or platform boundary.

The official Web profile separately has seven live single-component split
proofs: root-registered read-only `tool-fs`, root-registered persistent Bash
under the minimal preset, root-registered `tool-schedule` create/list and full
CRUD, the unfiltered `tool-registry-native` root, the anonymous
`web-fetch-http` provider registered into B's native WebRuntime, and
root-registered `tool-todo` with native projection/reminder behavior. This
does not establish preset relocation, splitting `tool-web` itself, browser
RPC/UI compatibility, or compatibility for the many other base/Web rows. See
the [Web verification boundary](web-profile-verification.md#not-established-by-this-slice).
