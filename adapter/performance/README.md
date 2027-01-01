# DSH Web native/split performance harness

This directory compares the ten completed single-component Web slices against a
**direct native DSH Web** baseline. It is test tooling only: it adds no production
service, generic remote method, plugin lifecycle policy, or adapter runtime
component.

## Why a new Python entry point

Existing Rust integration tests start even their native baseline through
`Interop`. That is useful for protocol testing but does not satisfy this
benchmark's requirement that the native baseline contain **no Rust process and
no interop data plane**. Python 3.12 is therefore used only as the external
process launcher and `/proc` sampler:

- native: directly exec the official Node `dsh --profile web` CLI;
- split: exec the prebuilt `web-performance` Rust test runner, which starts A, B
  and `DshHost`;
- native and split: the same native `web-benchmark-driver.mjs` fixture executes
  the same Agent jobs and writes real Session events.

Python is outside both business call paths. It does not replace plugin
management or concurrency policy. The runner requires Python 3.12 and Linux;
the repository's default Python 3.6 is not supported.

## Files

- `web_workloads.py`: matched native/split overlays, fixtures and real/mock jobs.
- `web-benchmark-driver.mjs` (under DSH test fixtures): native Agent driver,
  monotonic timings and Session event capture; no interop import.
- `web-performance.rs` (under DSH integration tests): split-only process runner.
- `proc_sampler.py`: whole-process-tree RSS, PSS and CPU sampling.
- `run_web_benchmark.py`: startup, phase control, cleanup and raw evidence.
- `analyze_results.py`: strict functional evidence checks and latency folds.
- `render_report.py`: redacted Markdown/CSV/JSON and actual-output SVG cards.

## Build outside the measured interval

```sh
export RUSTUP_TOOLCHAIN=1.97.1
export CARGO_TARGET_DIR=/tmp/unified-adapter-target
export CARGO_INCREMENTAL=0
cargo test --manifest-path adapter/Cargo.toml -p unified-adapter-dsh \
  --test web-performance --no-run
```

The orchestrator locates the resulting `web_performance-*` test binary in
`CARGO_TARGET_DIR`; set `AIOS_BENCH_SPLIT_BINARY` to select one explicitly.
Cargo compilation is never part of startup latency. Startup ends at Web
readiness and, for split runs, the runner's assembly acknowledgement for that
same provider PID. Idle starts after both are ready even with zero idle delay.
With warmup enabled, the driver waits for the sampler to enter the measured
phase before launching the first measured job. CPU deltas are charged to the
phase at the end of each sampling interval. Incomplete tree PSS samples are
counted separately and omitted from PSS statistics. RSS remains available.

## Deterministic real-tool suite

The local scripted model removes remote model variance, but all ten tools and
services execute for real. Each component uses one warmup and ten measured jobs
in this example:

```sh
/usr/bin/python3.12.7 adapter/performance/run_web_benchmark.py \
  --components all --modes mock --architectures native split \
  --warmup 1 --iterations 10 --idle-seconds 2 \
  --output /tmp/unified-adapter-web-bench-mock
```

Every job uses a fresh Agent session to bound conversation growth. The real
persistent-Bash scenario uses two turns in one session to prove cwd/environment
persistence; its deterministic timing workload uses one idempotent command.
Schedule's deterministic workload is `schedule_list`, while the real workload
performs create → view → delete.

## Real DeepSeek suite

Use `deepseek-official / deepseek-flash`, reasoning off and at most 512 output
tokens. Provide the key through the environment or an owner-only file; never as
a command-line argument:

```sh
umask 077
read -rsp "DeepSeek API Key: " key; echo
printf '%s' "$key" > /tmp/unified-adapter-deepseek-benchmark.credential
unset key

AIOS_DEEPSEEK_CREDENTIAL_FILE=/tmp/unified-adapter-deepseek-benchmark.credential \
RUSTUP_TOOLCHAIN=1.97.1 CARGO_TARGET_DIR=/tmp/unified-adapter-target \
/usr/bin/python3.12.7 adapter/performance/run_web_benchmark.py \
  --components all --modes real --architectures native split \
  --warmup 1 --iterations 3 --idle-seconds 2 \
  --output /tmp/unified-adapter-web-bench-real
```

The key is used only by native B or split B. A always receives the dummy
credential. Remove the credential file after the run. Real model attempts are
not internally retried: wrong tool choices, malformed arguments, API failures
and invalid final answers remain in the evidence and make the suite fail.

## Render redacted evidence

```sh
/usr/bin/python3.12.7 adapter/performance/render_report.py \
  --mock-suite /tmp/unified-adapter-web-bench-mock \
  --real-suite /tmp/unified-adapter-web-bench-real \
  --output adapter/docs/web-performance-evidence
```

The raw suites contain complete results, per-run commands, PIDs, JSONL resource
samples and stdout/stderr. Local Web bearer URLs in raw stdout are owner-only
(`0600`). Reports hash but do not copy raw logs, and redact bearer tokens and
credentials. SVG evidence cards use actual final answers and tool results, not
handwritten success transcripts. For main's naming policy, emitted paths and
evidence text explicitly normalize the obsolete component prefix to
`unified-adapter-`; raw log bytes and their hashes are unchanged, and this
normalization is disclosed in `summary.md`.

## Metric boundaries

- `startupMs` covers the interval from process launch until the Web driver is
  ready and, for split runs, the same provider is assembled. It excludes Cargo
  build time.
- `createMs`, `runMs`, `disposeMs`: monotonic driver timings for Agent creation,
  `followup → whenIdle`, and disposal.
- `turnMs`: native Session `turn/start → turn/end` timestamps.
- `llmMs`: native `step/start → assistant/message`; in mock mode this is local
  scripted adapter time, not a remote model measurement.
- `toolMs`: native `tool/call → tool/result`, paired by callId. Parallel calls
  can overlap, so this is the canonical sum of tool spans, not necessarily wall
  time.
- Idle/peak memory covers the entire observed process tree. Split includes both
  Node workers and Rust; native includes only the direct Node tree. PSS is
  additive across processes; summed RSS can double-count shared pages.
- The 250 ms sampler can miss shorter-lived subprocesses. Real-model sample
  counts are small and include network/model variance. No browser UI claim is
  made for `tool-ask-user`.

## Offline tests

```sh
/usr/bin/python3.12.7 -m unittest discover -s adapter/performance -p 'test_*.py'
node --test adapter/ecosystems/dsh/tests/fixtures/web-benchmark-driver.test.mjs
```

Tests include malformed results, wrong tools/final answers, durable Todo and
Present evidence, PID reuse, process-group and cross-group cleanup, and real
SIGINT/SIGTERM cancellation of a detached native Web process.
