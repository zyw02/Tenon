# Unified plugin adapter: M0

This independent workspace separates runtime-neutral interoperability
(`interop/`) from ecosystem adapters (`ecosystems/`). It is outside the
kernel's default build and adds no host `main.rs`.

## Implemented topology

```text
Rust DshHost + Kernel + interop supervisor
       │ contract calls / references / cancellation / epochs
       ├── UDS control + sync ── A: native Cordis + original tool-fs + proxies
       └── UDS control + sync ── B: official dsh --profile sdk-minimal
                                   + native standin + scripted test model
```

- A mounts only the unmodified DSH 0.3.0-rc.4 `tool-fs` with read enabled and
  image/write/edit/apply-patch disabled. It does not mount native support
  plugins.
- B boots the official CLI/profile. Its overlay disables the native `tool-fs`
  row and adds only the adapter standin and deterministic test model.
- `fs`, `tools`, `systemPrompt`, and `workingDirectory` use separate versioned
  contracts. There is no arbitrary `remote.call(service, method, args)` slot.
- Calls enter dedicated `KernelInvoker` services, then use `call_remote` to the
  native provider. This avoids bypassing the kernel and avoids invoker
  recursion.
- B stdin/stdout remains native SDK JSON-RPC. Interop frames never use it.

The adapter leaf protocol is not `aios-bridge/1`, S3, or Rutis protocol 5. It
fills the existing Cordis bridge's documented JS object-reference and
synchronous-return gap. See `docs/interop-protocol.md` for exact semantics and
scope.

## Verification

Use Rust 1.98.1, Node 24.22.3, and the pinned DSH release. The default release
path is `../dsh-releases/0.3.0-rc.4` relative to the unified-plugin-layer
checkout. Override it with `AIOS_DSH_ROOT`; override Node with `AIOS_NODE`.

```sh
export RUSTUP_TOOLCHAIN=1.98.1
export AIOS_NODE=/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node

cargo clippy --manifest-path adapter/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path adapter/Cargo.toml --workspace --all-targets

/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node --test \
  adapter/interop/node/test/*.test.mjs \
  adapter/ecosystems/dsh/tests/fixtures/*.test.mjs

python3 verification/check_layout.py
```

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

`AIOS_DSH_TEST_STOP_BEFORE_READ` and `AIOS_DSH_TEST_DISPOSE_ERROR` are
opt-in fault-injection file paths used only by these scenarios. They are inert
when their exact files are absent.

## M0 scope limit

A passing M0 supports only the **sdk-minimal read-only tool-fs path and the
small generic call/reference/process skeleton** described above. It does not
claim:

- every DSH service, large streaming reads, images, mutation tools, general
  events, or all hook modes;
- OpenClaw or Claude Code compatibility;
- replacement of the native B Agent Loop with a completed Rust core loop;
- arbitrary JavaScript Futures, generators, async iterables, or transparent
  behavior for every class instance;
- detection of every distributed or thread-pool deadlock.

The wait graph handles independent synchronous cycles. A nested reference
callback may return to the ancestor actively pumping it. Explicit release
removes one grant and destroys the owner's local object only after the last
grantee is gone (or after an owner-wide revocation). Owner-side signal aborts
are broadcast to current grantees.
