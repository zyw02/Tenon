# 插件请求通道与并发测试复现

[技术方案](../../docs/concurrency-plan.md) · [实测结果](../../research/concurrency/README.md) · [Rust 接入指南](../../docs/ctx-sdk/native-guide.md#内置插件的并发调度)

## 多插件共享服务

[运行说明](shared-services/README.md) · [内核优化前后对照](../../research/concurrency/shared-services.md)

两个独立 Rust 插件通过 SDK 请求同一个文档服务，比较普通调用、保序路由和本地文件读取。同步提交与持续请求分开计时。另用受控请求检验过载、队列回收和恢复。

## 混合插件的端到端异步执行

[测量结果](../../research/concurrency/async-ecosystem.md) · [宿主配置](../../docs/ctx-sdk/scheduling-api.md#43-宿主执行配置) · [命令行联调](../../agent/tests/async_ecosystem.py)

使用 Linux、Python 3.11 以上、Node 24 和锁定版本的 Rust。模型仅使用回环地址的 HTTP 回放，无需 API Key。插件、子进程、服务调用、Hook、读文件和结果校验均实际执行。工作目录为仓库根目录。

```sh
out=$(mktemp -d)
export AIOS_NODE=$(command -v node)
export AIOS_DSH_ROOT="$out/dsh"
mkdir "$AIOS_DSH_ROOT"
cp verification/concurrency/experiment-one/dsh/package*.json "$AIOS_DSH_ROOT/"
npm ci --prefix "$AIOS_DSH_ROOT" --ignore-scripts --no-audit --no-fund
export CARGO_TARGET_DIR="$out/build"
cargo build --release --locked --features async-http --manifest-path agent/Cargo.toml
agent="$CARGO_TARGET_DIR/release/aios-agent"
python3 -B agent/tests/async_ecosystem.py "$agent" --drivers rust dsh --extra
cargo build --release --locked --features async-http --manifest-path verification/concurrency/Cargo.toml
probe="$CARGO_TARGET_DIR/release/aios-scheduling-probe"
bench=verification/concurrency/async_ecosystem.py
python3 -B "$bench" --after "$probe" --same-binary --sessions 1 1000 --rounds 2 --out "$out/local"
python3 -B "$bench" --verify --out "$out/local"
```

两版宿主均支持异步接入时，使用 `--both-async` 对照两版实现。该选项要求两个程序的 `io` 测试都实际使用异步执行路径，详见[多插件共享服务的复现步骤](shared-services/README.md)。

`--same-binary` 在本次实现上对照同步 4 路和异步路径。验证外部 Agent Loop 时加 `--driver dsh` 或 `--driver openclaw`。OpenClaw 需要设置 `AIOS_OPENCLAW_CORE`，指向已安装的 OpenClaw 2026.12.4 的 `dist/plugin-sdk/agent-core.js` 绝对路径。命令行功能测试使用 `--drivers openclaw --openclaw-core "$AIOS_OPENCLAW_CORE"`。DSH 旧版兼容性可用 `--drivers dsh --loop-root "$older"` 另选安装了 0.2.2-rc.5 的目录。

**新旧代码对照**　将 `before_dir` 设为本次修改前的独立代码副本。只向副本复制同一测试入口文件，原产品和适配器源码保持原样。使用验证包内补丁时，先在独立的本次代码副本中反向应用，再复制以下两个文件。所有输出子目录必须为空。

```sh
cp verification/concurrency/src/main.rs verification/concurrency/src/ecosystem.rs \
    "$before_dir/verification/concurrency/src/"
CARGO_TARGET_DIR="$out/old" cargo build --release --locked --features async-http \
    --manifest-path "$before_dir/verification/concurrency/Cargo.toml"
before="$out/old/release/aios-scheduling-probe"
python3 -B "$bench" --before "$before" --after "$probe" --controls --rounds 4 --out "$out/main"
python3 -B "$bench" --before "$before" --after "$probe" --durable --sessions 1000 --out "$out/store"
python3 -B "$bench" --before "$before" --after "$probe" --sessions 1000 --delays 0 --out "$out/fast"
python3 -B "$bench" --before "$before" --after "$probe" --sessions 2000 --out "$out/load"
python3 -B "$bench" --after "$probe" --after-only --sessions 5000 --out "$out/overload"
python3 -B "$bench" --verify --out "$out/main"
```

- 主对照采用完全相同的宿主配置。两个 Tokio 线程、四个按需启动的阻塞线程、4,096 条等待项和 32 MiB 载荷预算。原有 64 个作用域任务名额扣除两个常驻监测任务，可执行 62 项。外部 Agent Loop 增加一个常驻监测任务，可执行 61 项。同一文件插件最多同时运行 8 个处理器，连接和超时插件上限为 16。
- `--controls` 另测新版固定 4 项在途，以及两版扩大同步线程池后的拒绝情况。旧同步调用在目标已满时立即返回 `busy`。该对照中的失败全部计入交付率，成功样本的尾时延不代表全批效率。`--controls` 用于不超过 4,096 会话的 Rust Agent Loop 对照。
- `--verify` 根据每轮 `json.gz` 重算 CSV，检查程序和输入摘要、请求身份、事件次数、排队回收及结果归属。模型回放在运行期间逐次检查读文件结果与文本统计，原始采样保留阶段时间戳和最终答复，不保存完整 HTTP 报文。过载用例还会在同一实例上追加一项新任务。恢复探针在原批次结束及计数采集之后执行。
- 进程资源使用 Linux 的 `/proc` 和 `RUSAGE_CHILDREN`。`group_VmRSS` 为同一采样点 Rust 进程和直接 Node 子进程 RSS 之和的峰值。该数会重复计算共享页，不含短时命令子进程。`cpu_ms` 计入进程启动、回收及已等待的后代进程。`cpu_pct` 按单核满载为 100% 计算，回放服务器单独运行。

## 异步 Agent 与阻塞执行对照

[对照结果与适用范围](../../research/concurrency/async-runtime.md)。从仓库根目录运行。所有模式都经过服务通道，使用同一个二进制、同一批输入和同一套结果校验。`async_turns.py` 交替执行正序和反序，拒绝覆盖同名原始数据。每条输出包含输入与程序摘要。每轮的逐会话记录、HTTP 调用时间和进程采样另存为压缩 JSON。

| 模式 | 执行整项任务的方式 | 同时获准的任务数上限 |
|---|---|---:|
| sync4 | 同步 Agent Loop 与 ureq，最多 4 个阻塞线程 | 4 |
| io4 | 异步 Agent Loop 与 Hyper，共用调用方的 Tokio 线程 | 4 |
| sync64 | 同步 Agent Loop 与 ureq，最多 64 个阻塞线程 | 64 |
| io64 | 异步 Agent Loop 与 Hyper，共用调用方的 Tokio 线程 | 64 |

```sh
export CARGO_TARGET_DIR="$PWD/target/async-eval"
out=$(mktemp -d)
cargo build --locked --release --manifest-path verification/concurrency/Cargo.toml --features async-http
probe="$CARGO_TARGET_DIR/release/aios-scheduling-probe"
test=verification/concurrency/async_turns.py
python3 -B "$test" "$probe" "$out" --n 1 --delay 25 --rounds 8
python3 -B "$test" "$probe" "$out" --n 1000 --delay 25 --rounds 4
python3 -B "$test" "$probe" "$out" --n 2000 --delay 25 --rounds 4 --modes sync64 io64
python3 -B "$test" "$probe" "$out" --n 1000 --delay 250 --rounds 4 --modes sync64 io64
python3 -B "$test" "$probe" "$out" --n 1000 --delay 0 --rounds 4 --modes sync64 io64
python3 -B "$test" "$probe" "$out" --n 5000 --delay 25 --rounds 4 --modes sync64 io64 --expect-overload
TMPDIR=/dev/shm python3 -B "$test" "$probe" "$out" --n 1000 --delay 25 --rounds 4 --modes sync64 io64 --durable
for delay in 0 25; do
  python3 -B "$test" "$probe" "$out" --n 1000 --delay "$delay" --rounds 6 --modes io64 --workers 1 2 4 8
done
python3 -B "$test" --recheck "$out" > "$out/turns.csv"
```

每个会话请求三次本地 HTTP 模型回放服务，两次调用同一个原生文本工具。`--delay` 为每次回放加入的毫秒数。`--durable` 运行正式文件账本并逐项核对快照，内存盘只用于隔离存储设备的影响。过载组要求所有失败均为队列满，拒绝项不得调用模型。`sync4` 与 `io64` 的并发窗口不同，不能把这两组的时延差全部归因于执行器。

为核实真实调用量，程序在开始和结束时读取模型、工具执行器和工具插件的服务通道计数。每个成功会话应有三次模型调用、两次工具执行、一次工具目录查询。`model_channel_peak` 是模型服务同时持有的名额峰值，`model_peak` 是回放服务观测到的并行请求峰值。`tool_peak` 是工具执行器的并行调用峰值，`plugin_peak` 还包含同插件的目录查询。测量线程数时指定 `--workers`，程序会在共同起跑前核对主线程及 Tokio 工作线程的总数。未指定时沿用运行时默认值。

`--recheck` 只读取同一目录下的压缩记录，重算各轮时延分位数，并核对逐会话结果、时间顺序、请求数与通道统计。混入不同二进制、同一规模的输入摘要不同、重复数据、漏回包或残留任务均视为错误。实时测量与离线校验均需保留 Python 断言。

**Agent 文件大小和就绪内存。** 使用同一份源码分别构建原有功能和异步功能，保存不同文件名后采样。可通过 `--original` 补充来自改动前源码的同配置程序。Linux 下读取 `/proc`，只发出一次调度状态查询，不提交模型任务。

```sh
cargo build --locked --release --manifest-path agent/Cargo.toml --features provider-http
cp "$CARGO_TARGET_DIR/release/aios-agent" "$out/standard"
cargo build --locked --release --manifest-path agent/Cargo.toml --features async-http
cp "$CARGO_TARGET_DIR/release/aios-agent" "$out/cooperative"
python3 -B verification/concurrency/idle_agent.py "$out/standard" "$out/cooperative"
python3 -B agent/tests/async_http.py "$out/cooperative"
```

动态库的独立装卸与共享线程验证见[原生宿主复测](../../native/dylib/README.md#复测)。

## 副本分配与共享宿主调度

先复核[数学边界](theory/README.md)和实际出队顺序，再判断效率。测试分别检查副本选择、目标间调度和单一真实工具的争用。只有下文的完整会话测试会启动 Agent Loop。

```sh
export RUSTUP_TOOLCHAIN=1.98.1
python3 -B verification/concurrency/theory/check_bounds.py
cargo test --offline --locked --all-features --lib --test dispatch --test dispatch_refill --test replica_routing
# Node 24，AIOS_DSH_ROOT 指向安装 DSH 0.3.0-rc.4 的 npm 工程。
# 该工程使用 experiment-one/dsh 下的 package.json 和锁文件。
export AIOS_NODE="$(command -v node)"
cargo test --offline --locked --manifest-path agent/Cargo.toml --features scheduling \
  --test replica_channel --test s3_channel -- --include-ignored --nocapture
```

性能复测要求 Linux。关闭其他编译与压测。PRE 的 src 指向本次改造前保存的实际内核源码。下面的首个脚本生成 index.csv 与 public.csv，分别记录局部操作和公开服务入口的开销。省略 PRE 时仅生成前者。

```sh
LAB=$(mktemp -d)
export CARGO_TARGET_DIR="$LAB/build"
sh verification/concurrency/routing_cost.sh "$LAB/controls" "$PRE"
E=verification/concurrency/experiment-one
cargo build --release --offline --locked --manifest-path "$E/Cargo.toml" --example dispatch_trace
python3 -B "$E/paired_dispatch.py" "$CARGO_TARGET_DIR/release/examples/dispatch_trace" \
    "$LAB/trace.jsonl" --pairs 12
python3 -B "$E/paired_dispatch.py" --verify "$LAB/trace.jsonl" --pairs 12
python3 -B "$E/dispatch_bounds.py" "$LAB/trace.jsonl" > "$LAB/bounds.csv"
python3 -B "$E/paired_dispatch.py" "$CARGO_TARGET_DIR/release/examples/dispatch_trace" \
    "$LAB/refill.jsonl" --refill --pairs 12
python3 -B "$E/paired_dispatch.py" --verify "$LAB/refill.jsonl" --refill --pairs 12
```

工具对照需要同级目录 ../agentcore-instance-check 以及 ../../agentcore 下的本地 Rust 依赖。比较同一可执行文件中的原轮转、整批优先、折中调度，三种策略执行顺序的六种排列各测两遍。每次 1,000 项统计计算从入队前的统一时刻开始计时，核对每项结果。单目标的并发上限为 4。多目标由 16 个各自串行的处理对象共同使用 4 个执行名额，一个目标 250 项，其余各 50 项。具体输入、指标和适用范围见[调度与路由](../../docs/dispatch-routing.md)。

--refill 先提交同样的 1,000 项多目标任务，每完成一项立即补入一项，累计补 1,000 项后排空。每四次补入，一项去首个目标，其余三项按固定顺序轮流进入其他目标。补入时刻取决于实际完成进度。记录触发补入的请求编号及补入时间。p95_ms、other_p95_ms、initial_last_ms 分别统计首批、首批其余目标以及首批最后一项。last_ms 是全部 2,000 项的总耗时，all_p95_ms 逐项从各自提交时刻计时。dispatch_bounds.py 只适用于一次提交的原始组。

复核模式只读取保存的原始结果。检查每一轮的目标分布、执行区间、局部与整体并发峰值，并独立重算完成时间分位数、名额占用和空闲时间。CPU 和进程峰值 RSS 取原进程记录。每次压测要求新建输出文件，避免覆盖原始结果。

dispatch_bounds.py 以逐请求时间戳估算固定执行时长后可通过重排节约的时间上界。它先用独立枚举检查 5,600 组前缀分配，再计算每轮在无额外时延约束、保持其余目标合计 P95、保持其余目标各自 P95、保持其余每项完成时间四种条件下的上界。该程序只读数据，不重新执行工具。

## 原生服务与外部插件

`cargo test --locked --features transport --test transport` 检查底座的排队、计量和轮转。`cargo test --locked --manifest-path agent/Cargo.toml --lib adapter::channel` 检查共享连接的目标限额、超时、关闭和取消回收。

使用 Node 24、Python 3 和 DSH 0.2.2-rc.5 时，按[联调说明](../../docs/agent-composition-probe.md)设置 AIOS_NODE、AIOS_DSH_ROOT。无需访问外部模型。

```sh
"$AIOS_NODE" --test verification/concurrency/dsh-contract.test.mjs
cargo test --locked --manifest-path agent/Cargo.toml --lib adapter::process -- --include-ignored
cargo test --locked --manifest-path agent/Cargo.toml --test channel_composition -- --ignored
```

集成测试在同一个 Rust 底座装配 DSH 官方超时插件和 Claude Code 命令 Hook。两次调用使用同一插件实例，命令入口要求两项工作都已开始才放行，保持原有标准输入输出。随后两条调用分别携带不同的工具时限。短时限触发取消，另一条仍应返回经 Hook 修改的参数。该测试验证交付和隔离规则，不测量吞吐率。

在仓库根目录执行 `cargo test --locked --features scheduling --test scheduling` 检查通道准入、自动分组、晚注册和撤回。`cargo test --locked --manifest-path verification/concurrency/Cargo.toml --all-features --test sdk_manifest` 分别读取普通插件和多副本清单。另用 Node.js 18 以上版本和 Ajv 8 执行 `node --test verification/concurrency/manifest.test.mjs`，核对 0.1、0.2 和不兼容输入。这些用例只检查接口和调度语义，不能替代端到端的用户时延测量。

本目录是独立的验证工程。Tokio、serde 和 HTTP 客户端由测试工具或 Agent 引用，底座仍可单独编译。使用 Linux、Rust 1.98.1、Python 3.12、GNU strip。完整测试需在可读取本进程 /proc 信息的环境中运行。性能测试期间停止其他编译和压测。

## 构建和运行

在仓库根目录执行。PRE 指向改动前的工作区快照，需含根包、agent 和 native 目录。若工作区已有未提交改动，应保留这些改动作为基线。不能用历史提交代替当时实际运行的源码。

```sh
set -eu
: "${PRE:?set PRE to a copy of the pre-change source}"
export RUSTUP_TOOLCHAIN=1.98.1
export CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
LAB=$(mktemp -d)
export CARGO_TARGET_DIR="$LAB/build"
TRACE=../agentcore-instance-check/trace/sample.json
sha256sum "$TRACE"
bash verification/concurrency/build.sh "$PRE" "$LAB/binaries"
bash verification/concurrency/suite.sh "$LAB/binaries" "$TRACE" "$LAB/measurements"
bash verification/concurrency/confirm.sh "$LAB/binaries" "$TRACE" "$LAB/measurements"
bash verification/concurrency/ledger-budget.sh "$LAB/binaries" "$LAB/measurements"
```

输入 trace 长 1,450,279 字节，SHA-256 为 `0839cadbd46e7adb8c4b737712c186f135c39dd35b943a9e3f92c7d076cd3232`。服务端只监听本机临时端口，不需要模型凭据。所有文件存储实验在 /dev/shm 临时目录内独立运行。原版逐段写入整个快照较慢，文件存储场景的单批外部看门狗设为 1,220 秒，内存场景为 200 秒，三个构建使用相同的上限。看门狗仅在实验卡住时停止进程，不改业务超时、调用配额或排队策略。

build.sh 将两版源代码复制到独立目录，使用同一份测量代码和锁文件。旧包没有 scheduling 特性，因此只在旧副本的测试工程中去掉该特性的 Cargo 转发。pre 为改动前二进制，off 为新版关闭特性，on 为新版编入调度。预处理、编译和命令行就绪测量均在请求计时之外。

## 请求与对照

每批使用一个新进程、一个装配作用域、一个工具提供方。N 个独立任务分别使用不同的会话和请求键。等所有任务就绪后统一发令，所有时延均从发令开始计算，包含入口等待、调度、执行和读取结果的时间。Tokio 采用机器的默认可用并行度，测试工具清除 TOKIO_WORKER_THREADS。原有作用域的后台任务上限保持为 64，程序在每次装配后核对。

| 模式 | 构建与行为 |
|---|---|
| before | pre 直接提交，沿用原有的按任务创建线程和轮询 |
| window、window4 | pre 由测试调用方控制在途数为 64 或 4，拿到结果后放行下一项。等待也计入端到端时间。此模式单列为补充对照 |
| passive | off 或 on，不配置执行池，保留原入口提交方式 |
| off | 文件存储对照，使用关闭调度特性的新版，单独观察写入方式改变后的影响 |
| off_window、off_window4 | 关闭调度特性的新版，使用和 window、window4 相同的调用方限额，保留相同的快照写入优化 |
| pool、pool4 | on 启用 64 或 4 个工作线程的上限，仍轮询 |
| notify、notify4 | on 在同样的执行池内等待完成通知，再用原有接口读取结果 |

执行池最多等待 4,096 项，声明载荷总额最多 32 MiB。CPU 任务的轮询间隔为 1 ms，HTTP 任务为 20 ms。轮询发生在调用方。通知模式只对新请求等待回执。CPU 对照用相同的四路执行预算，HTTP 对照用相同的 64 路预算。额外测试 64 路 CPU 预算，考察增加线程对吞吐和内存的影响。不同模式的测试顺序按轮次轮换。

confirm.sh 单独复测 CPU 的 window4 和 notify4，在 1,000 和 2,000 两种规模各做 20 轮配对。单数轮先运行旧版，双数轮先运行新版。事先确定整批最晚完成时间为主要指标，双方都应全部正确完成。报告每组改善轮数、配对改善幅度及双侧符号检验结果。两项检验的单项阈值取 0.025。所有轮次保留，独立于原有七轮多模式测试。单台机器的连续批次可能存在相关性，检验仅用于评估本机上的方向一致性。

- CPU 任务用仓库内的 Rust Agent Loop 和测试模型，进入同一个 trace_stats 工具。每次从同一份只读字节重新解析 JSON，按请求编号核对 1,000 条记录、4,043 个步骤、5,604 次工具调用和其中 239 条失败记录。最后两个数字是输入文件统计值。每个成功请求只执行一次该工具。
- HTTP 任务使用仓库的 Rust Agent Loop、HTTP 提供方及命令行中的文本工具。每次发出三次模型请求、两次工具调用。回放端检查每次输入和工具结果，按固定延迟返回响应。完成后核对所有请求的答案、唯一票据、请求编号、模型交互次数和队列清空。启用文件存储时再逐一核对最终快照中的会话、票据和答案。
- scale 比较同一个服务按单实例串行、运行中扩为多个无状态实例、单实例可并发三种策略处理 512 条 JSON 记录的表现。预置相同积压，计入入队和扩容时间，缩容单独计时。实例上限取可用并行度和 4 的较小值。
- mechanics 的 jobs 部分在相同的调用方四路限制下，对比每项创建线程与复用工作线程，均用相同的完成信号。每次通过依赖读取 64 条 JSON 记录并同步通知一个监听器。fair 部分先将大组请求全部提交，最后提交另一组 16 项，统一放行。每次等待 2 ms 再同步通知。比较八路先进先出和八路分组轮转。这里的起点是放行时刻。
- dispatch 单独测量已取得句柄时一次服务调用、一次依赖访问和一次同步事件的合计成本。先预热 2,000 次，再执行 100,000 次。仅依赖服务可配置并发检查。单线程和四线程分别计量，四线程报告合计吞吐。每请求摊销时间取总时长除以请求数。
- footprint 交错启动三个构建各 33 次，检查真实就绪响应后读取 smaps_rollup。idle 在同一命令行进程内连续提交三批各 32 个任务，每批结束 1.4 秒后检查工作线程退出与计数归零。

## 结果和校验

ledger-budget.sh 在文件存储下比较 1,000 个会话。两个构建均启用相同的快照写缓冲。在调用方控制 4 路或 64 路，分别与共享执行池的 4 路或 64 路比较。四轮交替顺序，记录峰值 RSS、全部用户的等待时间和完成率。主实验直接突发提交的结果单独保留。

raw 目录保留每轮 CSV 和压缩的逐请求记录。summary 提供轮次中位数、最小值和最大值。paired.csv 在同一输入规模、同一轮次内配对，只有两边全部成功的批次才进入耗时比较。完整率和失败原因仍保留在原表。每组吞吐取正确完成数除以本批最后一个请求进入终态的耗时。用户时延按成功样本的最近秩分位数统计，再对轮次取中位数。峰值 RSS 使用 VmHWM，线程数约每 5 ms 采样一次，可能漏掉瞬时峰值。CPU 按子进程用户态与内核态用时除以进程墙钟时间统计，100% 代表一个逻辑 CPU。包含进程内负载生成和输出工作，不含 Python 回放端。

```sh
B="$LAB/binaries"
M="$LAB/measurements"
(cd "$B" && sha256sum -c binaries.sha256)
python3 -B verification/concurrency/summarize.py --out "$M/rechecked" \
  --binaries "$B/binaries.sha256" "$M/raw/footprint.csv" "$M"/raw/*/*.csv
python3 -B verification/concurrency/paired.py "$M/raw" "$M/paired-check.csv"
diff -r "$M/summary" "$M/rechecked"
cmp "$M/paired.csv" "$M/paired-check.csv"
```

如需追溯原版失败原因，可在正式性能测试结束后执行下列命令。diagnose.py 仅在旧版的临时副本中给 Agent 调用方补加三项错误计数，逐文件确认底座源码一致。该二进制的时间与资源数据不进入性能对比。

```sh
python3 -B verification/concurrency/diagnose.py "$B" "$TRACE" "$M/attribution.csv"
cargo test --locked --features scheduling --test scheduling
cargo test --locked --manifest-path verification/concurrency/Cargo.toml --all-features --test sdk_manifest
cargo clean --target-dir "$CARGO_TARGET_DIR"
```

## 独立异步服务实验

```sh
bash verification/concurrency/async-service/compare.sh \
  "$LAB/binaries" "$LAB/io-build" "$LAB/measurements/async-service"
```

这个独立测试只使用底座和原生异步插件，进程内只有一份查询服务。调用插件通过 ctx 访问服务，服务通过 TCP 向本机另一个进程发送请求编号并等待唯一响应。每个请求都建立真实连接。对端从收到请求到回应等待 250 ms，核对编号没有重复、没有遗漏。两端分别统计同时处理或等待的峰值。系统需允许每个进程同时使用至少 2,100 个文件描述符。

同一组输入下，旧版由调用方用 Tokio 信号量控制在途数，新版由服务本身声明并发上限，调用方无须额外限流。两版使用同一异步实现、同一默认并行度，分别比较 64、256 和 1,000 个在途请求的档位。2,000 项测试另有 2,000 路。只改变允许同时等待的请求数，保持执行器线程数不变。

该实验用于区分服务的并发准入和线程池的执行上限。它不经过 Agent Loop，不代表完整 Agent 的处理能力。测试工程独立锁定 Tokio 网络依赖，不改变底座依赖或主实验的二进制。

## 在登记会话前控制并发

```sh
F=verification/concurrency/entry-policy
cargo clippy --locked --manifest-path "$F/Cargo.toml" --all-targets -- -D warnings
cargo build --locked --release --manifest-path "$F/Cargo.toml"
TMPDIR=/dev/shm python3 -B "$F/compare.py" \
  "$CARGO_TARGET_DIR/release/aios-entry-policy" "$LAB/measurements/entry-policy"
```

这里通过真实命令行的装配代码启动 Agent，在同一底座的子作用域注册一个入口插件。插件依赖父级的 Agent 入口，先通过底座的服务队列获得执行名额，再登记请求。等待完成通知并读取结果后释放入口名额。尚未获得名额的调用没有生成会话票据。

四种配置均使用同一个二进制和 64 个工作线程的上限，唯一切换项是入口服务的并发限制，分别为不设限、64、32 和 16。每轮同时提交 1,000 个独立会话，执行同样的 HTTP 回放和文件持久化。四轮改变配置出场顺序。主实验仍保留原有装配，两组数据分别比较。

## 固定负载下的资源回收

异步任务使用四个 Tokio 工作线程，最多 64 个在途任务，等待队列最多 936 条。每轮提交 1,000 项任务，另一次提交必须立即收到队列满。先取消每五项中的一项，再放行其余任务。每轮核对结果、执行上限、取消与拒绝计数，任务、排队字节和阻塞线程均应归零。该测试只测底座内的任务生命周期。

```sh
AIOS_ASYNC_WAVES=1000 cargo test --release --locked --manifest-path verification/concurrency/Cargo.toml \
  --features async-http --test residency async_queue_recovers -- --nocapture
```

在同一个进程中重复 1,000 批，底座只装配一个无状态插件，不积累会话历史。每批先提交 1,000 个阻塞任务，四个工作线程就绪后确认剩余 996 个在排队。再提交 1,000 个异步服务请求，先保留一个处理对象和 999 个等待项，在线扩至四个处理对象，全部完成后缩回一个。每项携带 1 KiB 数据（64 位目标）。两部分依次执行，分别校验返回结果、额度归还和处理对象析构。每隔 100 批停止发起请求 1.5 秒，检查工作线程全部退出。

```sh
unset TOKIO_WORKER_THREADS
for run in 1 2 3 4 5; do
  timeout 180s cargo test --locked --release --manifest-path verification/concurrency/Cargo.toml \
    --test residency --features scheduled -- --ignored --nocapture > "$LAB/resident-$run.log"
done
```

每行 sample 依次给出阶段、批序号、进程 RSS（KiB）和共享池工作线程数。RSS 来自 /proc/self/smaps_rollup。drained 表示两组队列已排空且副本已缩回，idle 表示再等待 1.5 秒，closed 表示已关闭作用域并回收插件。用五轮相同阶段的中位数观察内存随批次的变化。该实验只观察短期资源留存，不设绝对 RSS 通过阈值。

## 多实例联合调度对照

在 aios-kernel 根目录执行。相邻目录 agentcore-instance-check 提供原统计工具和输入文件。对照程序逐项校验结果，在同一个 release 二进制中选择原服务路由或联合准入。输入校验、汇总和容量计算不需要额外的 Python 包。请保留 Python 断言。

```sh
set -eu
LAB=$(mktemp -d)
export RUSTUP_TOOLCHAIN=1.98.1 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
export CARGO_TARGET_DIR="$LAB/build"
D=verification/concurrency/experiment-one
cargo build --locked --offline --release --manifest-path "$D/Cargo.toml" \
  --features joint-scheduling --example joint_trace
python3 -B "$D/paired_joint.py" "$LAB/paired.jsonl" \
  --binary "$LAB/build/release/examples/joint_trace" --pairs 6 \
  --cases spare:1000 fixed:1000 single:1000 flex:1000 even:1000 concentrated:1000 fixed:2000
```

已有逐项数据时，只需要把 LAB 指到归档目录，执行以下命令即可复核，不产生负载。

```sh
D=verification/concurrency/experiment-one
python3 -B "$D/paired_joint.py" "$LAB/paired.jsonl"
python3 -B "$D/joint_bounds.py" "$LAB/paired.jsonl" > "$LAB/recomputed.csv"
```

- single 仅有一个服务。flex 允许所有服务分别选择四条路径。fixed 仅将最繁忙的服务固定到第一条路径。even、spare、concentrated 允许最繁忙的服务选择四条路径，其余服务分别固定分布在四条、三条、两条路径中。每条路径各有一个原有工作线程。各布局内保持相同容量。
- times 每行按请求编号排列，字段为提交、发往工作线程、开始执行、执行完成、结果交付、目标编号和工作线程编号。时间单位为相对起点的纳秒。首批 1,000 项共用起点，后续每返回一项补入一项。worker_cpu_ns 逐项记录执行和校验消耗的线程 CPU 时间。
- 汇总中的变化率按同组差值除以原值计算。CPU 时间按整个进程统计，利用率以一个逻辑 CPU 为 100%。每个服务的 P95 分别计算后再比较。容量计算固定新模式下单项的实测耗时，允许固定路径上的其他请求独占原路径并按耗时升序执行。该上界不保证改变并行程度后原耗时仍可复现。
- DSH 联调使用 Node 24 和本目录 experiment-one/dsh 中锁定的依赖。设置 AIOS_NODE 为 Node 可执行文件的路径，AIOS_DSH_ROOT 为安装这些依赖的目录。运行以下命令验证共享本地额度、Worker 调用及回收，计时不纳入 Rust 工具的性能结果。

```sh
cargo test --locked --offline --manifest-path agent/Cargo.toml \
  --features joint-scheduling --test replica_channel --test s3_channel \
  --test channel_composition -- --include-ignored
```

对照结论见[联合调度对照](../../docs/joint-scheduling-evaluation.md)。
