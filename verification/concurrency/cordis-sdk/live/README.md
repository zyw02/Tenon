# plugin-sdk 0.4.0 独立复测

适用于 Linux，使用 Node.js 24.16.0、npm、rustup 工具链 1.98.1、unzip 和 sha256sum。请准备可写的临时目录，至少预留 2 GiB 空间。脚本在临时目录内解压 SDK 和编译程序，结束后移除临时文件。会话数据写入当前目录中新建的 JSONL 文件。

## 单版本回归

在仓库根目录或验证材料解压后的根目录执行。将 SDK 压缩包和同名 .sha256 放在上一级目录。

~~~bash
bash verification/concurrency/cordis-sdk/live/verify-release.sh ../plugin-sdk-0.4.0.zip 5
~~~

最后一个参数为对照轮数，省略时各运行一轮。脚本会校验归档和目录内清单，运行 Rust SDK 全功能测试、TS 严格检查、原生导出和行为对照、三组 Rust 差分测试、信封与清单校验、双向回调、七种服务组合的突发与过载测试。随后用发布构建运行会话对照。Rust 依赖来自 SDK，未包含内核的全部集成测试、形式化工具及第三方业务适配器。

**首次复测需要另行安装测试依赖。** 默认利用两份 package-lock.json 在临时目录中执行 npm ci，安装固定版本的官方插件和校验工具，关闭安装脚本。已有完整依赖时，可以将下列两个环境变量分别指向已执行 npm ci 的目录，使用绝对路径。脚本将比对锁文件，直接读取已有 node_modules。SDK 本身的离线安装和示例运行方法见 SDK 包内 README.md。

~~~bash
export AIOS_VERIFICATION_DEPS="$PWD/verification/concurrency/cordis-sdk"
export AIOS_LIVE_DEPS="$PWD/verification/concurrency/experiment-one/dsh"
~~~

## 版本对比

使用 Python 3.11 以上版本。将 plugin-sdk-0.3.0.zip、plugin-sdk-0.4.0.zip 和各自的 .zip.sha256 放在上级目录。在验证材料根目录运行以下命令。准备校验过的 DSH 目录后，脚本运行期间不需要访问网络。

~~~bash
ds=verification/concurrency/experiment-one/dsh
npm ci --prefix "$ds" --ignore-scripts --no-audit --no-fund
python3 verification/concurrency/cordis-sdk/live/compare.py \
  ../plugin-sdk-0.3.0.zip ../plugin-sdk-0.4.0.zip results.jsonl \
  --rounds 12 --dsh "$ds"
~~~

如已有同一份锁文件对应的 node_modules，可直接通过 --dsh 指定安装目录，省略 npm ci。脚本检查压缩包与内部文件摘要，使用两个独立目录离线编译同一套驱动。0.3.0 使用原字节入口。0.4.0 使用新增的单次解码入口。两边使用相同的路由校验、并发预算和官方插件。驱动仍支持 0.2.0 与 0.3.0 的历史对照。

每轮分别创建 1 个和 1,000 个独立会话。每六轮轮换一次顺序，各路径在每个位置各出现一次，单会话和千会话的顺序相反。不要同时运行其他压测或编译。结果文件须使用尚不存在的路径。

| arm | 服务调用路径 | 作用域事件索引 |
|---|---|---|
| prior-kernel / kernel | 0.3.0 / 0.4.0，Rust 逐次准入 | 关 |
| prior-wire-index / wire-index | 0.3.0 / 0.4.0，Rust 逐次准入 | 开 |
| prior-indexed / indexed | 0.3.0 / 0.4.0，可信宿主独占通道 | 开 |

## 单独检验并发管控开销

固定使用 0.4.0 和同一个事件索引，分别运行无准入的直接调用（direct-index）、Rust 逐次准入（wire-index）、可信宿主独占计量（indexed）。六轮覆盖三种顺序的全部六种排列。direct-index 是加入 SDK 事件索引后的对照，不能代替未修改的 DSH 基线。两次实验分开统计。

~~~bash
python3 verification/concurrency/cordis-sdk/live/compare.py --indexed-control \
  ../plugin-sdk-0.4.0.zip control-run.jsonl --rounds 6 --dsh "$ds"
~~~

随附的 measured.jsonl 含跨版本实验的 144 组会话、24 组技能服务、48 组原生插件调用和 96 组 Rust 事件记录。control.jsonl 含固定索引的 36 组会话记录。burst.jsonl 含独立的 14 组通道容量验证，回收后的探测调用计入终态统计，不计入首批完成数。用以下命令核对逐轮计数和时延统计。

~~~bash
python3 verification/concurrency/cordis-sdk/live/summary.py measured.jsonl control.jsonl
~~~

## 会话数据

每个会话独立注册同名、内容不同的技能。DSH 0.3.0-rc.4 官方 Agent Loop 驱动 dsh-tool-skill 调用 dsh-skill。模型响应固定，第一步选择工具，第二步返回对应技能内容。逐会话校验工具调用标识、技能内容、最终答复和完成事件。受管通道的声明上限为 8，产品上限 16，队列容量 1,024，字节上限 1 MiB。JS 宿主和 Rust 端各使用一个事件循环。没有修改 DSH 源码或增加执行副本。

- sessions、completed、toolCalls、steps 分别为会话数、完成数、工具调用次数和 Agent Loop 步数。每个会话执行一次工具调用，触发四次技能服务调用。
- requests 和 callbacks 统计跨进程请求和对应回调。controlFrames 统计一次完整装配到释放的专用控制消息。逐次准入每个服务调用有请求、回调和两次应答。委托用一次授权和一次最终回执。counters.admitted 记录实际受理量，peak 衡量名额占用峰值。原生路径无底座计数。
- p50、p95、p99、last 为从统一提交时刻开始至各会话 whenIdle 返回的毫秒数，排除进程启动、建会话、装配和事后校验。按轮先取分位数，再对各轮取中位数。单会话采用同一任务在独立新进程中执行一次。
- nodePeakKiB 和 bridgePeakKiB 为任务结束时分别读取的 Linux VmHWM，包含该进程的初始化峰值。两个峰值不一定出现在同一时刻。nodeCPUms 只统计 Node 任务阶段的用户和系统 CPU 时间。wholeProcessCPUms 统计整轮子进程树的 CPU 时间，包括初始化、校验和退出。
- 本实验衡量固定响应下的本地框架开销。外部模型、真实网络、长时间运行、吞吐上限和生产环境容量需独立验证。

## 独立测量服务调用

- sessions.mjs 的 --service 模式将模型、Agent Loop 和工具编排移出计时。1,000 个调用方分别访问同一个 DSH 官方技能服务。每个调用方按顺序执行 snapshot、list、get、snapshot，共 4,000 次调用。逐个核对返回内容和 16,000 条控制帧对应的请求、回调及完成计数。使用相同的逐次准入路径和通道预算。
- native.rs 通过 Rust SDK 注册两个插件。每次查询先进入 reader，再通过 ctx.memory().search 调用 store。两个插件分别声明上限 4，产品配置同样为 4，无等待队列。固定 30 万次查询，逐个核对结果和两侧服务计数。1 或 4 个调用线程共用同一份实例，测试器不改动插件的线程或副本数。该项衡量本地短调用开销。
- 独立测量使用成对交错顺序。每轮交换新旧版本的先后次序。专项吞吐与完整会话耗时单独统计。

## 原生事件分发

events.rs 与会话测试独立运行。安装 1 或 1,000 个监听组件，其中一个订阅目标主题，其余订阅另一个主题。分别由 1 个和 4 个发布线程发送事件，两版本使用相同的处理函数和线程数，每组共 30 万次分发。每个事件必须恰好交付一次。firstNs 单列首次分发开销，eventsPerSecond 只统计后续批量分发。此场景衡量从大量无关订阅中定位目标主题的成本。所有组件同时订阅目标主题时，仍需实际执行每个监听函数。

## Node 主线程采样

另起进程，在临时目录的测试驱动副本中加入 V8 采样。会话数、服务调用与返回值仍由原驱动核对。采样覆盖提交任务至所有会话结束，每 500 微秒请求一次样本。每个样本只按最内层栈帧归类一次。host-samples.jsonl 单列原版 Cordis、DSH 插件、SDK、驱动、垃圾回收、空闲与其他代码的样本计数，保留空闲样本。结果只用于定位热点，不能当作各模块的端到端耗时或整个进程的 CPU 占用率。该项不参与时延、内存和吞吐比较。

~~~bash
python3 verification/concurrency/cordis-sdk/live/sample_host.py \
  ../plugin-sdk-0.4.0.zip host-samples-new.jsonl --dsh "$ds" --rounds 3
~~~

## 不配置产品并发上限的对照

完整 DSH 依赖准备好后，可以在仓库根目录运行以下两条路径。适配服务和产品均省略并发配置，由 SDK 根据纯异步契约确定调度方式。官方插件、执行器线程数和 DSH 接口保持不变。

~~~sh
dir=verification/concurrency/cordis-sdk/live
export CARGO_TARGET_DIR="$(pwd)/target/live"
cargo build --locked --release --bin aios-cordis-live --manifest-path "$dir/Cargo.toml"
node "$dir/sessions.mjs" 1000 "$CARGO_TARGET_DIR/release/aios-cordis-live" wire-index --auto
node "$dir/sessions.mjs" 1000 "$CARGO_TARGET_DIR/release/aios-cordis-live" indexed --auto
~~~

`wire-index` 逐次经 Rust 宿主调节名额。`indexed` 将起始额度一次性委托给同一 JS 环境内的受管代理，委托期间不自动扩张。两条路径都使用发送端等待，接收缓冲为零。`counters.base` 是排空后的起始额度，`peak` 是本轮同时占用名额的峰值，`peakBackpressured` 是等待发送的峰值。测试以逐项结果和终态计数为准，不要求峰值超过起始额度。

省略 `--auto` 时保留原来的固定上限，以便对照历史数据。8 个单实例名额和 16 个产品名额仅用于这组对照。

## 同一配置下的过载与取消

capacity.mjs 显式选择快速失败模式（`--strict-capacity`），通过 DSH 官方技能插件验证 2,000 个请求同时到达时的边界。为确定队列能够装满，测试端暂缓交付首批 8 个已获准的回调，直到 968 个超额请求都返回 queue_full。随后从 1,024 个排队请求中取消 16 个，收到取消确认后再提交 16 个，放行首批回调。逐个校验作用域对应的技能内容、取消阶段和执行次数，最后发出一次恢复探测。终态计数包含探测请求。

这项检查单列容量和回收结果，不将等待屏障造成的人为时延计入其他测试。单版本复测脚本会执行该检查。capacity.jsonl 分别记录两版结果。检查限于每次均由 Rust 准入的通道，不能由此推算云上可同时在线的用户数。

## 结果文件

checks.json 列出测试配置和各组通过数。checks 目录提供源码证明、时序模型、反例和公开接口回归的记录摘要。GateDrain.tla 及其配置描述本次优化涉及的撤回和回收条件。完整内核证明与故障注入需在源码仓库执行。验证材料未包含模型推理服务及任何用户数据。
