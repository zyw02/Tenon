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

All seven ignored tests below were explicitly executed and passed.

| Test | Native evidence | Adapted evidence and restart |
|---|---|---|
| `real_deepseek_calls_original_openclaw_tool` | Original OpenClaw callback and native `content/details` | Real model calls `generate_correlation_id`; final response contains the same ID. Repeated after B restarts with a new epoch. |
| `real_deepseek_calls_original_claude_mod` | Upstream Claude `plugin test` also passes independently | Real model produces one d6 and one d1 call. Results are paired by call ID; valid text, native error, and metadata are checked. Repeated after B restart. |
| `real_deepseek_native_and_split_read` | Complete native sdk-minimal text read | A runs only original read-only tool-fs; real marker/result/final response checked. Repeated after B restart. |
| `real_deepseek_native_and_split_bash` | Complete native sdk-minimal persistent Bash | Real PTY output contains the command marker; explicit kill is observed. Repeated after B restart. |
| `real_deepseek_native_and_reverse_split_fs_local_read` | Native tool-fs over native fs-local | B keeps native tool-fs while A runs only original fs-local. Both sides record the real read; repeated after B restart. |
| `real_deepseek_native_and_split_tool_root_read` | Complete native root registry | A runs only the original allow-filtered native root. Real tool enumeration and execution preserve ToolDefinition identity; repeated after B restart. |
| `real_deepseek_native_read_image` | Native default `read_image` with a local 8×8 PNG | Native-only by design. The result must contain an image block with PNG media type, non-empty attachment ID, and 8×8 dimensions. No image-split claim is made. |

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

## Boundary

Four sdk-minimal components have live single-component split evidence:
`tool-fs` (text read), `persistent-bash`, `fs-local` (read path), and
`tool-registry-native` (allow-filter root). The image case is native-only.
This is not a claim that all 37 Linux-enabled components are split or fully
compatible. See [the full component matrix](sdk-minimal-component-matrix.md)
for every component's status and its exact streaming, event, projection,
reverse-service, or platform boundary.
