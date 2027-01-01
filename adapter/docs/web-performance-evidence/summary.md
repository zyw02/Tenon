# DSH Web Native vs Split Comparison Report

Generated offline by `adapter/performance/render_report.py` using only the Python standard library. The renderer did not re-run benchmarks, launch processes, or contact APIs; any real-mode measurements below come from the previously executed live suite supplied as input.

## Methodology

- Inputs: each suite's `suite.json` and `environment.json`, plus every run's per-run `run-result.json` and `metadata.json` under its `runDir`. `stdout.log` and `stderr.log` are hashed (SHA-256) and sized only; raw log content and raw session event streams are **never copied** into this report.
- Valid measured job: `analysis.jobs[]` entry with `phase == "measured"` and `valid == true` (functional checks and driver `ok` combined by `analyze_results.py`). Latency medians (`totalRunMs`, `totalToolMs`, `totalLlmMs`) pool valid measured jobs across matching runs. Warmup jobs are never mixed into measured latency.
- Memory metrics: for runs with at least one valid measured job, idle median PSS MiB is the median across runs of `resources.phases.idle.pss_kib.median / 1024`; peak measured PSS/RSS is the maximum across those runs of `resources.phases.measured.pss_kib.max / 1024` and `rss_kib.max / 1024`. KiB are Linux kB units.
- Missing real data: when a mode/component/architecture has zero valid measured jobs, status is `insufficient`, JSON/CSV metric values are null/empty, and charts draw `INSUFFICIENT` labels rather than zero bars.
- Per-component evidence cards (`evidence-<component>.svg`) prefer the first valid measured **real** job from an orchestration-clean run (otherwise the first real run with a valid measured job, in suite order), and fall back to a **mock** valid measured job with an explicit `fallback` badge when real data is unavailable/invalid. Both `NATIVE DIRECT NODE` and `SPLIT A+B+RUST` cards are rendered side by side.
- Topology labels: `NATIVE DIRECT NODE` = official DSH Node CLI launched directly; `SPLIT A+B+RUST` = Rust `DshHost` runner orchestrating separate A plugin worker and B provider worker Node processes bridged through Rust. `providerCalls` shows host-recorded bridge method counters for split and `null` where no bridge counter exists (native).
- Redaction: URL bearer query values, DeepSeek-looking keys, Bearer tokens and credential assignments are redacted in every emitted file. Long text blocks are explicitly marked where truncated for layout.
- Generated artifacts: `comparison.json`, `comparison.csv`, `summary.md`, `memory.svg`, `latency.svg`, and `evidence-<component>.svg` per observed component. See also `memory.svg` and `latency.svg` in this directory.

## Environment

### mock suite

- `runId`: `fcc889497aa14f33883fdbd846200b98`
- `gitHead`: `5eca5df74f33d923c48772ce0d2861662db00e5b`
- `gitStatus`: `[" M adapter/performance/render_report.py", "?? adapter/docs/web-performance-comparison.md", "?? adapter/docs/web-performance-evidence/", "?? adapter/performance/__pycache__/"]`
- `dshVersion`: `0.3.0-rc.4`
- `nodeVersion`: `v24.22.3`
- `pythonVersion`: `3.12.7`
- `platform`: `Linux-4.19.112-2.el8.x86_64-x86_64-with-glibc2.28`
- `cpu`: `Intel Xeon Processor (Icelake)`
- `meminfo`: `MemTotal:       16411840 kB`
- `rustToolchain`: `1.98.1`
- `requested`: `{"architectures": ["native", "split"], "components": ["tool-fs", "persistent-bash", "tool-schedule", "web-fetch-http", "tool-todo", "tool-registry-native", "skill-filesystem", "tool-present", "tool-ask-user", "tool-skill"], "idleSeconds": 2.0, "iterations": 10, "modes": ["mock"], "warmup": 1}`

### real suite

- `runId`: `1bfe0e3c0dcf4860aeedb2a0e1970eaf`
- `gitHead`: `5eca5df74f33d923c48772ce0d2861662db00e5b`
- `gitStatus`: `["?? adapter/performance/__pycache__/"]`
- `dshVersion`: `0.3.0-rc.4`
- `nodeVersion`: `v24.22.3`
- `pythonVersion`: `3.12.7`
- `platform`: `Linux-4.19.112-2.el8.x86_64-x86_64-with-glibc2.28`
- `cpu`: `Intel Xeon Processor (Icelake)`
- `meminfo`: `MemTotal:       16411840 kB`
- `rustToolchain`: `1.98.1`
- `requested`: `{"architectures": ["native", "split"], "components": ["tool-fs", "persistent-bash", "tool-schedule", "web-fetch-http", "tool-todo", "tool-registry-native", "skill-filesystem", "tool-present", "tool-ask-user", "tool-skill"], "idleSeconds": 2.0, "iterations": 3, "modes": ["real"], "warmup": 1}`

## Raw suite paths and SHA-256 integrity hashes

Raw paths and emitted evidence text use the renderer's explicit legacy component-prefix normalization (obsolete component prefix → `unified-adapter-`) for main's naming policy, in addition to credential redaction. Raw log bytes are not rewritten; hashes are computed over their exact file bytes.

### mock suite files

- Raw suite directory: `/tmp/unified-adapter-web-bench-mock-final-1798472129`
- Raw `suite.json` path: `/tmp/unified-adapter-web-bench-mock-final-1798472129/suite.json`
- `suite.json` SHA-256: `b24238d0a0ccf34058ea7ad29a20ec3fa42f06ae23bb36cfb07cb7fa97a31b49`
- `environment.json` path: `/tmp/unified-adapter-web-bench-mock-final-1798472129/environment.json` (SHA-256 `e60d41e11764a16a37f731cb09df3c944abcd38740ec6fce9bc88edd3b3d9260`)
- Suite-level `stdout.log` SHA-256: `absent`
- Suite-level `stderr.log` SHA-256: `absent`

| Mode | Component | Arch | Run directory (raw path) | stdout.log SHA-256 (bytes) | stderr.log SHA-256 (bytes) |
|---|---|---|---|---|---|
| mock | tool-fs | native | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-fs/native | b4ad1ecf3663830ef5f330f4431810826b2cee98dc86627f6d3327ef914b7d24 (83 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-fs | split | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-fs/split | 3f1a5f64abfd741708f6bc5cea423002e45dbf355b844b1b1806bb86e40d4ffc (241 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | persistent-bash | split | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/persistent-bash/split | 945350d77fe64b54cffb56bd39f5e394573fc62d783343bf2531ee944ee2e758 (242 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | persistent-bash | native | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/persistent-bash/native | ef954e72c5d0bd89d680e9b92d207e1cfe43f9096703b14bfde22346c19569f4 (83 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-schedule | native | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-schedule/native | 06e9f682aedeaef7d9fdef0ed2bfd0ae60ce36bdf2a89089b8861c22f06457d1 (83 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-schedule | split | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-schedule/split | b73c7ab2654adafc81efd0f9d61877a507ac4b61dbd37050b91f9b7ed5bfc4c9 (241 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | web-fetch-http | split | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/web-fetch-http/split | 93d532f73397c0c257d5bb492684e000c0bd40b9826f6b02dc3520d429d7face (241 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | web-fetch-http | native | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/web-fetch-http/native | 4061c21782555ebf52511f3e6ef45a3442e35650f1b6c9b9df1c56dbbc92594f (83 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-todo | native | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-todo/native | f7f88d3d9e63dcf279355de74087f181ac4d4b94d42e7ee6b33a83b96f55dd00 (83 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-todo | split | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-todo/split | 9035bafb5bd45abb37bd58738033725118bfd5e169e889cfcfa22308a1246e9e (241 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-registry-native | split | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-registry-native/split | f58683d7fb03261f5c2e4430c919299d710833c0720a01616cb43cb9892d2a82 (242 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-registry-native | native | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-registry-native/native | 283e9ab99f779a9cb65582d0db35fb08d2c8a81bd22c5fb9f7b679fb387af4e2 (83 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | skill-filesystem | native | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/skill-filesystem/native | 1097271f4c1d288c808b5a5400ee5da8801cf6303bbfba3fc4ccfa0a400ea2ab (83 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | skill-filesystem | split | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/skill-filesystem/split | 08c353e1f55a22258431ddbe1c7b4a4d6adc8a8081e8cd026da18e5ed18cb430 (241 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-present | split | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-present/split | 9a6cc38e865db34d8da43c4fee9638ec043fbc4c36fb35b08f30f5577dd9cc88 (241 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-present | native | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-present/native | db2fdc737360bd50bb2d5ffbdab605da739f51e1ff341c97fa447cc6f0bf02ca (83 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-ask-user | native | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-ask-user/native | 1041c80878a4c838863bc9818eac0c7beb1f287897898b061a1c50b0b026e780 (83 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-ask-user | split | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-ask-user/split | 3f3493e134fe1afa802544c247e5415ac2e662b8874d524aab8f72eae289245d (241 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-skill | split | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-skill/split | 20fd1e89b7887cb5869d9646393d93ad8ebbb197342165aec57f86fa9373a10c (241 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |
| mock | tool-skill | native | /tmp/unified-adapter-web-bench-mock-final-1798472129/mock/tool-skill/native | ed969b53ec7ca64a31b24ee9a1e22d052743c0745608b4f3bccfc23f2885424c (83 B) | 627cd03238a384dae9e278b0b7f0f423e8ea05c0dc8134c8ba49bf957004b228 (145 B) |

### real suite files

- Raw suite directory: `/tmp/unified-adapter-web-bench-real-full-1798471651`
- Raw `suite.json` path: `/tmp/unified-adapter-web-bench-real-full-1798471651/suite.json`
- `suite.json` SHA-256: `f0306c4bc2eb2d17fe79f5eaf1f76c48a66db0fa2b4e81f5d4f2975a16593f74`
- `environment.json` path: `/tmp/unified-adapter-web-bench-real-full-1798471651/environment.json` (SHA-256 `dde412d8535a56e1f7f8f8ca9b57b889d460433281077f12c8a866f207e6d582`)
- Suite-level `stdout.log` SHA-256: `absent`
- Suite-level `stderr.log` SHA-256: `absent`

| Mode | Component | Arch | Run directory (raw path) | stdout.log SHA-256 (bytes) | stderr.log SHA-256 (bytes) |
|---|---|---|---|---|---|
| real | tool-fs | native | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-fs/native | a7bb80f348f78292a89e860c9776b6ce2f231b2e9a1a4903f4997482c82d6948 (83 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-fs | split | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-fs/split | 024c6f60b58224f487fdae5f6e8afe1ec45553a46a35c75cef08a0584ac0b272 (242 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | persistent-bash | split | /tmp/unified-adapter-web-bench-real-full-1798471651/real/persistent-bash/split | 60b53ed7dfe8da6a870e80403047cbfe834c0f3736601599b8651140f244395c (242 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | persistent-bash | native | /tmp/unified-adapter-web-bench-real-full-1798471651/real/persistent-bash/native | 67f3bf5ac794d63427c2db979052d8f3240d6d30f7cfbea8fb948e8cab65cb36 (83 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-schedule | native | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-schedule/native | 7c164d66faf2121e7307322de564792edfbc671602c85be25e6979c38907683b (83 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-schedule | split | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-schedule/split | ff70a88c560d2eaec0a7ca0482237f0ecdff8e23fdf1b2a52d0e16b8e378702d (242 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | web-fetch-http | split | /tmp/unified-adapter-web-bench-real-full-1798471651/real/web-fetch-http/split | 553f80ef18c51eb523d941fd93e20bb6ce16e76d40578f5c4694776c5fb1acd7 (242 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | web-fetch-http | native | /tmp/unified-adapter-web-bench-real-full-1798471651/real/web-fetch-http/native | 792e93eff918d75b69d183278644448ac13affd533ec14154ea658296a1d6275 (83 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-todo | native | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-todo/native | c34e778dcc508a58b6d54519b6cf83ff08698dc6fc7a86223eab0c4c6b007be7 (83 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-todo | split | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-todo/split | 4732019972a9cd1c25f98e43cd3efda68bcbb040d9c9fa1d904c6e8e59eca445 (242 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-registry-native | split | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-registry-native/split | cd0e1065826ee060cbf9615623a7a1d1cb8e54d821fa87bb08ed4961e225a206 (242 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-registry-native | native | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-registry-native/native | 09d365bdcf6688792b6c606f9e638aaf0221710ed3a3ff79cee0a798358333e0 (83 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | skill-filesystem | native | /tmp/unified-adapter-web-bench-real-full-1798471651/real/skill-filesystem/native | d81a3db062d2c5267b3110c13d005540018904847016867aecb51a7f5c8faae3 (83 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | skill-filesystem | split | /tmp/unified-adapter-web-bench-real-full-1798471651/real/skill-filesystem/split | ddb401c06b502d5372ec88412f6b7cc723434dacb405ef7ecd8f250c9c0bfef1 (242 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-present | split | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-present/split | 2053b9c04ebdffb1d53082b23306a2038c1e10c0bdea63c4943d97c69fe0c906 (242 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-present | native | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-present/native | ea3647e8d90afa83d371b0f86ad80eaaded4f025b284b38b4c354ddf58c6ad81 (83 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-ask-user | native | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-ask-user/native | 5f91732489f77cebc0ed0a541fdf732163a84e29883f9aaf38f18724e9152185 (83 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-ask-user | split | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-ask-user/split | db43b8811d3dbafc2e16987f0a2c6cdc266234d2a76741e363a7ac4f52215c24 (242 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-skill | split | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-skill/split | 8a612152c37799da022a3bd4739fe8a4526c13adbe9040aa9a2555b871e7a690 (242 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |
| real | tool-skill | native | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-skill/native | d00b959de0700cbf339158c39889ed61d903198ad84bb235298c1fa513f1804b (83 B) | 11fe6ed6fa66e34b79d48e4ea54982422865c6da9606224b8678035cb225fdff (255 B) |

## Comparison tables by mode

### Mode: `mock`

Totals: runs=20, orchestration failures=0, valid measured jobs=200, invalid measured jobs=0, invalid jobs across all phases=0.

| Component | Architecture | Runs (ok/fail/total) | Measured valid/invalid/total | All-job invalid | Idle PSS med (MiB) | Peak PSS (MiB) | Peak RSS (MiB) | Med runMs | Med toolMs | Med llmMs | Med startup ms |
|---|---|---|---|---|---|---|---|---|---|---|---|
| tool-fs | NATIVE DIRECT NODE (`native`) | 1/0/1 | 10/0/10 | 0 | 330.11 | 358.18 | 398.93 | 179.03 | 26.50 | 41.50 | 3526.63 |
| tool-fs | SPLIT A+B+RUST (`split`) | 1/0/1 | 10/0/10 | 0 | 396.38 | 427.65 | 536.05 | 226.69 | 80.00 | 44.00 | 4076.56 |
| persistent-bash | NATIVE DIRECT NODE (`native`) | 1/0/1 | 10/0/10 | 0 | 332.47 | 361.79 | 415.50 | 576.81 | 432.50 | 40.00 | 3583.17 |
| persistent-bash | SPLIT A+B+RUST (`split`) | 1/0/1 | 10/0/10 | 0 | 397.57 | 430.11 | 544.00 | 633.61 | 481.50 | 45.50 | 3817.36 |
| tool-schedule | NATIVE DIRECT NODE (`native`) | 1/0/1 | 10/0/10 | 0 | 324.97 | 352.78 | 395.73 | 190.58 | 22.00 | 57.00 | 3471.88 |
| tool-schedule | SPLIT A+B+RUST (`split`) | 1/0/1 | 10/0/10 | 0 | 404.02 | 444.99 | 553.11 | 170.20 | 47.00 | 43.50 | 3785.50 |
| web-fetch-http | NATIVE DIRECT NODE (`native`) | 1/0/1 | 10/0/10 | 0 | 329.41 | 377.95 | 421.57 | 162.25 | 38.50 | 41.50 | 3236.45 |
| web-fetch-http | SPLIT A+B+RUST (`split`) | 1/0/1 | 10/0/10 | 0 | 393.19 | 447.14 | 558.68 | 171.04 | 47.00 | 39.00 | 3540.48 |
| tool-todo | NATIVE DIRECT NODE (`native`) | 1/0/1 | 10/0/10 | 0 | 324.71 | 347.96 | 381.00 | 150.95 | 52.00 | 41.00 | 3277.76 |
| tool-todo | SPLIT A+B+RUST (`split`) | 1/0/1 | 10/0/10 | 0 | 395.03 | 425.14 | 533.71 | 188.27 | 40.00 | 52.00 | 3687.36 |
| tool-registry-native | NATIVE DIRECT NODE (`native`) | 1/0/1 | 10/0/10 | 0 | 324.14 | 349.64 | 394.05 | 207.44 | 33.50 | 51.50 | 3635.08 |
| tool-registry-native | SPLIT A+B+RUST (`split`) | 1/0/1 | 10/0/10 | 0 | 394.02 | 439.89 | 506.48 | 373.15 | 46.00 | 53.50 | 3794.09 |
| skill-filesystem | NATIVE DIRECT NODE (`native`) | 1/0/1 | 10/0/10 | 0 | 323.58 | 351.86 | 393.57 | 155.96 | 46.00 | 33.50 | 3365.93 |
| skill-filesystem | SPLIT A+B+RUST (`split`) | 1/0/1 | 10/0/10 | 0 | 392.68 | 433.50 | 539.09 | 184.50 | 28.50 | 37.00 | 3333.32 |
| tool-present | NATIVE DIRECT NODE (`native`) | 1/0/1 | 10/0/10 | 0 | 325.12 | 360.41 | 405.24 | 146.91 | 55.50 | 34.50 | 3077.00 |
| tool-present | SPLIT A+B+RUST (`split`) | 1/0/1 | 10/0/10 | 0 | 391.44 | 427.52 | 533.70 | 178.01 | 78.00 | 34.00 | 3448.41 |
| tool-ask-user | NATIVE DIRECT NODE (`native`) | 1/0/1 | 10/0/10 | 0 | 321.83 | 353.62 | 393.05 | 154.66 | 45.00 | 38.00 | 3186.88 |
| tool-ask-user | SPLIT A+B+RUST (`split`) | 1/0/1 | 10/0/10 | 0 | 392.60 | 430.59 | 539.14 | 153.12 | 63.00 | 32.00 | 3325.03 |
| tool-skill | NATIVE DIRECT NODE (`native`) | 1/0/1 | 10/0/10 | 0 | 324.13 | 352.77 | 395.09 | 140.20 | 53.00 | 29.00 | 3191.46 |
| tool-skill | SPLIT A+B+RUST (`split`) | 1/0/1 | 10/0/10 | 0 | 392.10 | 426.83 | 514.27 | 225.89 | 38.00 | 34.00 | 3342.70 |

### Mode: `real`

Totals: runs=20, orchestration failures=0, valid measured jobs=60, invalid measured jobs=0, invalid jobs across all phases=0.

| Component | Architecture | Runs (ok/fail/total) | Measured valid/invalid/total | All-job invalid | Idle PSS med (MiB) | Peak PSS (MiB) | Peak RSS (MiB) | Med runMs | Med toolMs | Med llmMs | Med startup ms |
|---|---|---|---|---|---|---|---|---|---|---|---|
| tool-fs | NATIVE DIRECT NODE (`native`) | 1/0/1 | 3/0/3 | 0 | 325.97 | 359.82 | 404.23 | 2149.02 | 28.00 | 1878.00 | 3472.55 |
| tool-fs | SPLIT A+B+RUST (`split`) | 1/0/1 | 3/0/3 | 0 | 393.32 | 425.46 | 522.77 | 1792.15 | 69.00 | 1659.00 | 3701.36 |
| persistent-bash | NATIVE DIRECT NODE (`native`) | 1/0/1 | 3/0/3 | 0 | 328.72 | 366.65 | 413.20 | 3483.52 | 604.00 | 2744.00 | 3572.35 |
| persistent-bash | SPLIT A+B+RUST (`split`) | 1/0/1 | 3/0/3 | 0 | 395.52 | 433.33 | 546.81 | 4064.09 | 659.00 | 3267.00 | 3544.34 |
| tool-schedule | NATIVE DIRECT NODE (`native`) | 1/0/1 | 3/0/3 | 0 | 328.97 | 361.98 | 388.79 | 3566.06 | 69.00 | 3297.00 | 3273.88 |
| tool-schedule | SPLIT A+B+RUST (`split`) | 1/0/1 | 3/0/3 | 0 | 411.89 | 445.16 | 551.83 | 3816.98 | 137.00 | 3539.00 | 3823.45 |
| web-fetch-http | NATIVE DIRECT NODE (`native`) | 1/0/1 | 3/0/3 | 0 | 324.79 | 362.13 | 405.54 | 1870.73 | 13.00 | 1752.00 | 3697.10 |
| web-fetch-http | SPLIT A+B+RUST (`split`) | 1/0/1 | 3/0/3 | 0 | 394.21 | 444.94 | 515.16 | 1841.42 | 25.00 | 1644.00 | 4733.90 |
| tool-todo | NATIVE DIRECT NODE (`native`) | 1/0/1 | 3/0/3 | 0 | 329.72 | 366.33 | 410.55 | 2110.10 | 26.00 | 1938.00 | 3741.13 |
| tool-todo | SPLIT A+B+RUST (`split`) | 1/0/1 | 3/0/3 | 0 | 400.13 | 436.83 | 545.17 | 1888.80 | 18.00 | 1676.00 | 4239.45 |
| tool-registry-native | NATIVE DIRECT NODE (`native`) | 1/0/1 | 3/0/3 | 0 | 325.15 | 351.51 | 381.95 | 1427.75 | 8.00 | 1331.00 | 3533.68 |
| tool-registry-native | SPLIT A+B+RUST (`split`) | 1/0/1 | 3/0/3 | 0 | 396.89 | 443.84 | 537.38 | 1826.36 | 24.00 | 1566.00 | 3787.09 |
| skill-filesystem | NATIVE DIRECT NODE (`native`) | 1/0/1 | 3/0/3 | 0 | 329.96 | 368.70 | 414.52 | 1684.24 | 13.00 | 1559.00 | 3289.83 |
| skill-filesystem | SPLIT A+B+RUST (`split`) | 1/0/1 | 3/0/3 | 0 | 401.22 | 431.51 | 524.40 | 1797.81 | 64.00 | 1458.00 | 4092.62 |
| tool-present | NATIVE DIRECT NODE (`native`) | 1/0/1 | 3/0/3 | 0 | 333.30 | 364.46 | 393.33 | 1749.77 | 17.00 | 1626.00 | 3517.34 |
| tool-present | SPLIT A+B+RUST (`split`) | 1/0/1 | 3/0/3 | 0 | 392.62 | 430.41 | 537.22 | 1535.60 | 60.00 | 1392.00 | 3968.37 |
| tool-ask-user | NATIVE DIRECT NODE (`native`) | 1/0/1 | 3/0/3 | 0 | 321.37 | 349.23 | 353.43 | 1463.71 | 12.00 | 1280.00 | 3455.26 |
| tool-ask-user | SPLIT A+B+RUST (`split`) | 1/0/1 | 3/0/3 | 0 | 395.42 | 428.18 | 532.52 | 1816.09 | 36.00 | 1660.00 | 4356.62 |
| tool-skill | NATIVE DIRECT NODE (`native`) | 1/0/1 | 3/0/3 | 0 | 324.02 | 356.05 | 393.41 | 1989.00 | 24.00 | 1836.00 | 3588.61 |
| tool-skill | SPLIT A+B+RUST (`split`) | 1/0/1 | 3/0/3 | 0 | 397.42 | 432.00 | 498.91 | 1740.11 | 40.00 | 1290.00 | 4148.09 |

## Preserved failures, invalid attempts, and warnings

No orchestration failures, invalid jobs, or run-level errors were recorded in any loaded run.

## Per-component evidence card selections

| Component | Architecture card | Evidence mode | Fallback? | Run directory | Selected job id |
|---|---|---|---|---|---|
| tool-fs | NATIVE DIRECT NODE | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-fs/native | bench-tool-fs-iter-0-2cfa47c360be |
| tool-fs | SPLIT A+B+RUST | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-fs/split | bench-tool-fs-iter-0-092595252678 |
| persistent-bash | NATIVE DIRECT NODE | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/persistent-bash/native | bench-persistent-bash-iter-0-0924bfc7e322 |
| persistent-bash | SPLIT A+B+RUST | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/persistent-bash/split | bench-persistent-bash-iter-0-84750496b54d |
| tool-schedule | NATIVE DIRECT NODE | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-schedule/native | bench-tool-schedule-iter-0-6595fb06138c |
| tool-schedule | SPLIT A+B+RUST | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-schedule/split | bench-tool-schedule-iter-0-9f9c0fabb4b1 |
| web-fetch-http | NATIVE DIRECT NODE | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/web-fetch-http/native | bench-web-fetch-http-iter-0-ed9ebcb6e471 |
| web-fetch-http | SPLIT A+B+RUST | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/web-fetch-http/split | bench-web-fetch-http-iter-0-b4160b321476 |
| tool-todo | NATIVE DIRECT NODE | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-todo/native | bench-tool-todo-iter-0-43adec39a104 |
| tool-todo | SPLIT A+B+RUST | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-todo/split | bench-tool-todo-iter-0-a2fedc023ec2 |
| tool-registry-native | NATIVE DIRECT NODE | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-registry-native/native | bench-tool-registry-native-iter-0-b91b6f87600f |
| tool-registry-native | SPLIT A+B+RUST | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-registry-native/split | bench-tool-registry-native-iter-0-ef783e6d1b09 |
| skill-filesystem | NATIVE DIRECT NODE | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/skill-filesystem/native | bench-skill-filesystem-iter-0-ad72306ea153 |
| skill-filesystem | SPLIT A+B+RUST | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/skill-filesystem/split | bench-skill-filesystem-iter-0-5ae25171865b |
| tool-present | NATIVE DIRECT NODE | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-present/native | bench-tool-present-iter-0-ea71366be344 |
| tool-present | SPLIT A+B+RUST | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-present/split | bench-tool-present-iter-0-a1b63e439f6f |
| tool-ask-user | NATIVE DIRECT NODE | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-ask-user/native | bench-tool-ask-user-iter-0-7966d3d0c9fc |
| tool-ask-user | SPLIT A+B+RUST | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-ask-user/split | bench-tool-ask-user-iter-0-8e28ff687303 |
| tool-skill | NATIVE DIRECT NODE | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-skill/native | bench-tool-skill-iter-0-babb5333166d |
| tool-skill | SPLIT A+B+RUST | real | False | /tmp/unified-adapter-web-bench-real-full-1798471651/real/tool-skill/split | bench-tool-skill-iter-0-c7e9a74d93ec |

## Caveats

- PSS additive vs RSS shared: per-process PSS (proportional set size) shares pages proportionally and is additive across a process tree, whereas RSS sums resident pages per process and double-counts shared libraries/tmpfs pages. Peak RSS can therefore overstate unique tree memory; PSS and RSS are never merged.
- Polling misses short-lived processes: /proc sampling runs on a fixed wall-clock interval (default 250 ms). Children that spawn and exit between polls are not observed, so process counts and memory peaks cover observed sample instants only.
- Real n is small: real-model runs have small measured iteration counts. Reported medians and peaks are descriptive of these specific runs only, with exact valid and invalid counts shown alongside every aggregate.
- Model network noise: real mode calls a remote model endpoint, so totalRunMs and totalLlmMs include network/API variance and model output non-determinism; any attempts failing functional checks are retained and reported as invalid. Mock mode uses a scripted local model to isolate runtime/tool topology behavior.
- No browser UI claim for ask-user: tool-ask-user evidence comes from headless driver execution, ask_user_question tool results and final assistant text. This report makes no claim that a browser UI dialog was rendered or clicked.
