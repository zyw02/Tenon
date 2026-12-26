# Claude Code direct-Mod tool pilot

This crate adapts only `dice-tool`'s `roll` tool from
`BeLazy167/claude-mods-skill`, pinned at
`396f0d4dd66760e7efa04f0cda6f529d2f695056`.

**There is no MCP server or MCP transport.** Claude Code's full tool name is
`mcp__dice-tool__roll` because that is its native naming rule. Execution is the
Mod's own direct `tool.call` hook.

```text
A: original register.ts
   on(session.start) + on(tool.call) + $.tool.register capture
       │ async { result, isError? }
       ▼
Rust DirectToolHost + Kernel + interop
       │ claudeCode.mod.directTool register/unregister
       ▼
B: full dsh --profile sdk-minimal + native tools registry + standin
```

A supports only the two hooks used by this Mod and rejects unexpected APIs or
additional behavior. B preserves the original input schema and maps a
successful string `result` to DSH text and `meta.claudeCodeMod.result`. A Mod
`isError` becomes a failed DSH tool result with the original error text.
B unregisters first; A then retires the execute reference.

The fixture, upstream license, commit, and hashes are under
`tests/fixtures/dice-tool/`. Native and split evidence:

```sh
cargo test --manifest-path adapter/ecosystems/claude-code/Cargo.toml --all-targets

/home/10361094/Desktop/hxli/code/aios/unified-plugin-layer/claude-code-release/node_modules/@anthropic-ai/claude-code-linux-x64/claude \
  plugin test adapter/ecosystems/claude-code/tests/fixtures/dice-tool
```

The integration covers native valid/invalid Mod calls, `roll(6)` and `roll(1)`
through the SDK model loop, B stop/restart, stale-reference rejection, and
process/socket cleanup. A fail-once release is retried to `disposed`, and
local/remote signal counts return to zero after every call. The native Claude
plugin test is an independent baseline and requires no model service.
