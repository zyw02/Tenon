# Cordis bindings for Rust

Generate a Rust wire service and a corresponding Node grant from an installed Cordis package. Use an npm project with the plugin, Cordis, and TypeScript installed from its lockfile. The repository verification project pins all three for the TimerService example.

Select the Cordis `Context` service and the exact wire methods in `timer.json`.

~~~json
{
  "package": "@deepseek-ai/cordis-plugin-timer",
  "service": "timer",
  "key": "cordis.timer",
  "version": "1.0",
  "trait": "CordisTimer",
  "methods": [{ "name": "timeout", "arity": 1 }]
}
~~~

Run the generator with the npm project, selection file, and output directory.

~~~sh
node bridge/cordis/generate-bindings.mjs verification/concurrency/cordis-sdk timer.json "$OUT_DIR"
~~~

For a Cargo build, invoke that command from `build.rs` with `OUT_DIR` from the environment and fail the build if it exits unsuccessfully. Mark the generator, selection file, and npm lockfile as Cargo build inputs. Track the declaration files as additional inputs when the npm project uses editable packages.

Include the resulting `bindings.rs` in a Rust module with the `plugin-sdk` `wire` feature. The macro generates `CordisTimerService` and its normal Context client.

~~~rust
mod timer {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}
~~~

The Node host can load `grant.json` and explicitly include it in the approved plugin's `provide` list. In the example, `local` maps the wire key `cordis.timer` to `ctx.timer`. The existing Cordis plugin supplies that service. The host decides where to register and activate it.

The selected arity must identify one declaration overload. One argument selects `timeout(delay: number): Promise<void>`. The two-argument overload takes a callback and is rejected. An optional argument included in the selected arity uses its present value type. Select a shorter arity to omit a trailing argument.

Native `Promise<T>` signatures generate `async fn`. A synchronous Cordis method with a supported JSON type generates a synchronous Rust `fn` through the SDK wire contract. The Rust caller uses the existing Bridge synchronous invocation path and its runtime restrictions and timeout. The Cordis host continues to serve requests asynchronously. A nullish top-level return uses the existing JSON null representation.

Wire types include JSON primitives, fixed tuples, arrays, and records made of data fields. JavaScript numbers map to `f64` and JSON carries finite values. String literal unions generate Rust enums with the original wire strings. Transparent Rust newtypes preserve the identity of string and number brands declared with one readonly unique-symbol property whose type is a string literal. The wire carries the underlying scalar. Brand-specific runtime validation, such as checking an ID's format, belongs to the service.

| TypeScript field | Rust field | Wire representation |
| --- | --- | --- |
| `note: string \| null` | `Option<String>` | Required string or explicit null |
| `note?: string` | `Option<String>` | Omitted when absent and a string when present |
| `note?: string \| null` | `Option<Option<String>>` | Omitted for `None`, null for `Some(None)`, string for `Some(Some(value))` |

The generator rejects callbacks, active objects, recursive data, generic or ambiguous signatures, and unspecified shapes such as `unknown` or `any` before writing output. The grant lists exactly the selected methods and arities for a Cordis provider. The host explicitly installs that grant. Reverse services and runtime object or callback references require their own host-approved contracts.

Run the acceptance with `node --test bridge/verification/cordis-bindings.test.mjs`. It uses `verification/concurrency/cordis-sdk` by default. `AIOS_DSH_ROOT` selects another installed copy of the verification project. Set `PLUGIN_SDK_RLIB` to a matching SDK artifact with the `wire` feature to compile the contracts and run their Rust JSON assertions. On Unix, also set `BRIDGE_RLIB` and `TOKIO_RLIB` to artifacts from that build to run the generated synchronous Rust client over a real Bridge connection to the published Cordis LLM package.
