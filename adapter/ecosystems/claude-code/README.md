# Claude Code direct-Mod tool pilot

This crate adapts only `dice-tool`'s `roll` tool from
`BeLazy167/claude-mods-skill`, pinned at
`396f0d4dd66760e7efa04f0cda6f529d2f695056`.

**There is no MCP server or MCP transport.** Claude Code's full tool name is
`mcp__dice-tool__roll` because that is its native naming rule. Execution is the
Mod's own direct `tool.call` hook.

```text
A: original register.ts + on/register/next SDK surface
   on(session.start) + on(tool.call) + $.tool.register
       │ native hook dispatch / async { result, isError? }
       ▼
Rust DirectToolHost + Kernel + interop
       │ claudeCode.mod.directTool configure/register/unregister/continue
       ▼
B: full dsh --profile sdk-minimal + native tools registry/events + standin
   agent/created → session.start
   tools/execute → tool.call
```

A supports the two hooks used by this Mod and rejects unexpected APIs or
additional behavior. Hook registration returns a Registration with `.catch`.
The plugin name comes from its unchanged manifest, so the full
`mcp__<plugin>__<tool>` name is not hardcoded and implies no MCP transport.

B waits for native DSH `agent/created` listeners before the Agent is published
or its first prompt runs, and translates that point into `session.start`.
`$.tool.register` then registers the real DSH schema through Rust. Native
`tools/execute` drives the original `tool.call` middleware; a direct Hook answer
short-circuits the placeholder body, while an unchanged single `next(e)` uses a
random continuation token and the dedicated `continue` method. B caches the
first continuation outcome, so `.catch` receives `next.called/error` and replay
does not execute downstream twice. Delegated native results carry their
source value and presentation through DSH's canonical output projection,
preserving structured content/meta and `additionalContexts`. `next.signal` is
the current DSH execution signal. No temporary remote continuation callback is
retained.

B preserves the original input schema and maps a successful string `result` to
DSH's required canonical `{ text }` value, text content, and
`meta.claudeCodeMod.result`. A Mod `isError` becomes a failed DSH tool result
with the original error text. Dynamic registrations are withdrawn before A
retires its Hook references. Session-scoped tools are registered again by the
new B epoch's actual `agent/created`, not replayed as process-scoped tools.

The supported subset deliberately rejects event rewrites, ordinary repeated
`next`, late Hook registration, tool traits, non-string direct results, and
other `$` APIs. Catch replay uses the cached outcome rather than executing
`next` again. It does not reproduce Claude's complete permission ordering,
Hook budgets, per-session isolation, or reload semantics. The fixture exercises
one unchanged `session.start` delegation and one direct-answering `tool.call`.
An additional adapter-owned middleware fixture proves replay-safe catch and
native result/context preservation without modifying the upstream fixture.

The fixture, upstream license, commit, and hashes are under
`tests/fixtures/dice-tool/`. Native and split evidence:

```sh
cargo test --manifest-path adapter/ecosystems/claude-code/Cargo.toml --all-targets

/home/10361094/Desktop/hxli/code/aios/unified-plugin-layer/claude-code-release/node_modules/@anthropic-ai/claude-code-linux-x64/claude \
  plugin test adapter/ecosystems/claude-code/tests/fixtures/dice-tool

# Optional live DeepSeek evidence; no mock model is inserted.
DEEPSEEK_API_KEY=... cargo test \
  --manifest-path adapter/ecosystems/claude-code/Cargo.toml \
  --test dice-tool real_deepseek_calls_original_claude_mod \
  -- --ignored --nocapture
```

The live case uses `deepseek-flash`, reasoning off, and bounded output. It
requires one valid d6 call and one native-validation d1 call in either order,
checks their distinct results and final marker, then repeats both through a
fresh B epoch before checking process/socket cleanup. The deterministic suite
retains its stricter scripted ordering assertion.

The integration covers native valid/invalid Mod calls, `roll(6)` and `roll(1)`
through the SDK model loop, B stop/restart, stale-reference rejection, and
process/socket cleanup. A fail-once release is retried to `disposed`, and
local/remote signal counts return to zero after every call. The native Claude
plugin test is an independent baseline and requires no model service.
