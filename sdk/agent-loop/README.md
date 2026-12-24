# 用 plugin-sdk 编写支持多会话并发的 Agent Loop 与 PTC 插件

**一个会话对应一份会话状态，一次任务对应一个 Future。** 同一进程装配一组插件，多个会话共用它们。PTC（Programmatic Tool Calling，程序化工具调用）决定同一段程序里的哪些工具可以一起执行。所有会话访问同一个文件插件时，底座在该插件的服务入口执行统一的并发限制。

本例通过 `plugin-sdk` 0.4.0 的公开接口注册服务、分发事件，并处理 waterfall 调度错误。运行路径可独立编译，不需要模型账号。代码与结果见[单次调用](src/main.rs)、[多会话压测入口](examples/load.rs)和[实测分析](../../research/concurrency/sdk-ptc.md)。

~~~mermaid
sequenceDiagram
    participant S as 会话
    participant A as Agent Loop
    participant M as 模型回放
    participant R as 工具注册插件与 PTC 运行时
    participant F as 共享文件服务
    participant P as 共享查价服务
    S->>A: 提交一轮请求
    A->>M: 请求模型流
    M-->>A: 返回 run_code
    A->>R: 执行脚本
    par 读取库存
        R->>F: 10 次读取
        F-->>R: 库存记录
    and 查询价格
        R->>P: 1 次查询
        P-->>R: 单价
    end
    R-->>A: 返回汇总结果
    A->>M: 携带工具结果请求模型流
    M-->>A: 最终答复
    A-->>S: 提交本轮记录
~~~

图中是一次混合查询。11 个子调用共用程序的并行窗口，默认最多 10 个在途。多个程序通过 ctx 调用同一个受管服务，底座就在该服务入口统一统计并限制总并发量。插件无需主动调用调度接口。

## 先运行一个回合

在仓库或离线示例包的根目录运行。验证环境为 Linux、Rust 1.98.1、C 编译器和 Python 3。首次构建需要编译 QuickJS。离线包附带锁定依赖，普通仓库首次构建需要 Cargo 能取得这些依赖。

~~~bash
export RUSTUP_TOOLCHAIN=1.98.1
sh sdk/agent-loop/check.sh /tmp/aios-ptc-demo
~~~

输出目录须为新目录。脚本会测试插件、编译示例、生成 1,000 份库存数据、运行单会话和千会话对照，再从逐请求记录重算结果。主要文件有 `turn.json`、`plugins.json` 和 `burst/results.csv`。如只看一个回合，执行以下命令。

~~~bash
cd sdk/agent-loop
python3 -B fixtures.py /tmp/aios-one --sessions 1
cargo run --locked --release -- /tmp/aios-one
cargo run --locked --release -- --manifest
~~~

第 0 号任务应返回 10 个库存数，合计 5,917 件，单价 806 分，总价 4,769,102 分。模型调用两次，先生成一条 `run_code`，再根据程序返回的数据作答。`attempts = 11` 表示这条程序发起了 10 次读取和 1 次查价。`peak = 10` 表示程序内最多有 10 个在途子调用，包含在底座等待名额的调用。

## 开发插件时看哪一段

| 要实现的功能 | 代码入口 | 设计要点 |
|---|---|---|
| 编写可重入的工具 | [stock.rs](src/stock.rs) | 共享只读价格表和目录配置，参数、路径和结果归本次调用所有 |
| 管理用户会话 | [session.rs](src/session.rs) | 每个会话独立持有历史，同一会话同时只允许一轮写入 |
| 驱动任务 | [agent_loop.rs](src/agent_loop.rs) | 通过 ctx 调用模型和工具，校验工具调用 ID、结果归属与步数 |
| 对接流式模型 | [model.rs](src/model.rs) | 等待参数分片完整，再解析并发起工具调用。演示使用本地回放 |
| 调度 PTC 子调用 | [registry.rs](src/registry.rs) | 分类、限制单程序在途量、按提交顺序交还结果 |
| 对接脚本引擎 | [engine.rs](src/engine.rs)、[program.js](program.js) | QuickJS 执行 Promise.all。脚本只接收本轮授权的调用结果 |
| 选择资源预算 | [product.rs](src/product.rs) | 产品统一配置服务容量、等待上限和宿主运行时 |
| 声明服务和事件 | [contracts.rs](src/contracts.rs) | 一份类型声明生成客户端、服务登记信息和清单 |

### 1. 让一份插件实例安全地服务多个请求

以查价插件为例。实现只读查询时，单价表可以放在实例上，当前商品编号由方法参数传入。服务通过 `ctx.provide` 注册。调用方声明依赖后使用 `ctx.prices().lookup(request).await?`。

~~~rust
pub struct Book(pub Arc<[u32]>);

impl Prices for Book {
    async fn lookup(&self, input: Price) -> Result<Value> {
        let cents = self.0.get(input.sku as usize).ok_or("unknown sku")?;
        Ok(json!({"cents": cents}))
    }
}
~~~

[清单生成代码](src/lib.rs)将这类实现声明为 `concurrency = unlimited`、`execution = async`、`replication = singleton`。这表示作者确认同一实例可重入，部署上限由宿主配置。在本例中，文件插件同样可重入，产品将其限制为 32 个在执行调用。只有确实能并发访问的实现才应作此声明。需要串行访问的设备或会话状态要保留各自的约束。

### 2. 让不同会话并行，同一会话按顺序提交

宿主通过 `AgentsService` 创建会话，再使用 `AgentLoopService` 提交请求。下例对应 [main.rs](src/main.rs)。

~~~rust
let handle = kernel.service::<AgentsService>("demo").ok_or("missing agents")?;
let session = AgentsService::bind(&handle).create()?;
let driver = kernel.service::<AgentLoopService>("demo").ok_or("missing agentLoop")?;
let turn = AgentLoopService::bind(&driver)
    .followup(session.clone(), Order { ticket: 0, parts: 10, price: true })
    .await?;
~~~

Agent Loop 通过 `ctx.agents().enter(session)` 取得本轮写入权。另一轮在同一会话尚未结束时进入，会收到 `SESSION_BUSY`。跨会话没有共用的写锁。只有成功的任务才写入历史。发生错误或调用被取消时，写入权随当前 Future 释放。

示例在内存里保留每个会话最近 16 轮记录，便于检查结果归属。单独停用并重新装配 Agent Loop 后，原会话仍能使用。重建负责会话的 agent 插件后，旧句柄失效。需要长期记忆、历史投影或进程重启恢复时，应另行接入持久化服务。

### 3. 区分一次 PTC 程序的并行度和整个产品的服务容量

[库存程序](program.js)把多个独立的读取请求交给 `Promise.all`，并在需要时并行查价。工具注册插件将这些请求纳入同一次程序调用，外层 `run_code` 和每个子调用都经过 `tools/execute` Hook。实际工具始终通过 ctx 调用。压测驱动没有为工具逐个创建线程、插件实例或独立任务池。

| 层次 | 本例配置 | 由谁负责 |
|---|---|---|
| 单个会话 | 一轮写入 | 会话插件维护会话状态与准入规则 |
| 单次 PTC | 最多 10 个子调用在途 | PTC 插件依据工具语义决定并行或独占 |
| 全部会话 | Agent Loop 同时 128 轮，脚本运行时同时 32 个程序，文件服务同时 32 次读取 | 宿主设置预算，底座在每个提供方入口执行 |
| 等待 | 每个受管通道最多 4,096 个、计费载荷 32 MiB，先触及的限制生效 | 底座排队、拒绝和回收。载荷计数不能当作进程 RSS |
| 宿主执行 | 2 个 Tokio 异步工作线程，最多 4 个阻塞工作线程 | 产品创建一套运行时。线程数和在途请求数分别计量 |

满负载下，32 个程序各可发出 10 个读请求，文件服务最多执行 32 个，剩下最多 288 个在服务入口等候。程序中的等待占用子调用窗口，不占用新的操作系统线程。`Load.peak_running` 和 [read 函数体计数器](src/stock.rs)可以分别验证底座准入和实际进入函数的数量，两者都不能解释为同时进行的物理磁盘操作数。

**部署前如何选窗口。** 对本例的千会话小文件负载，可以先测 4 路，再与默认 10 路对照。两者在 10 组配对测试中各有 5 组吞吐较高，10 路的共享文件服务排队峰值约为 4 路的三倍。可以通过 `product.policy.max_parallel_sub_calls = 4_usize.try_into()?` 调整单次程序的窗口。处理远程服务或较慢的文件时应重新测量。详细数据见[持续负载](../../research/concurrency/sdk-ptc.md)。

在 [product.rs](src/product.rs) 中，产品设置 `b.service_channel("tool-fs", limits(self.files)?)`。在 [registry.rs](src/registry.rs) 中，PTC 插件通过 `child.stock().read(arg).await` 调用该服务。文件插件只处理单个读取，不需要知道请求来自哪个会话、同时有几个程序执行。

实现并发工具时有四处容易出错。

- **只有经确认可并行的工具才放开并行。** 本例的工具注册插件只允许读库存和查价并行。未授权的函数会被拒绝。若扩展写操作，需要独立声明权限并明确互斥范围。单程序的独占顺序不能保证跨会话写入的一致性。
- **并行完成，按序交还。** `FuturesUnordered` 在子调用完成时释放窗口。即使第一个调用较慢，后面的空位也能继续使用。回复按序号暂存，只合并当前已经连续就绪的结果，不等待整批完成才唤醒脚本。对应[顺序反例](tests/ordered.rs)。
- **父调用和子调用都可能经过同一 Hook。** 本例中 `run_code` 尚未返回，子调用就会再次触发 `tools/execute`。只按外层回合数安排监听器的并发名额，可能使子调用无法进入。产品按外层回合数和脚本可能产生的子调用总数预留名额。具体计算见 [Product::mount](src/product.rs)。
- **把阻塞工作限制在必要范围。** 本例用宿主现有的阻塞池完成一次小文件的打开、检查和读取，避免在异步线程中同步读盘。传入阻塞任务的只有路径。取消时尝试撤销尚未开始的工作，已进入系统调用的读取仍可能完成。底座无法强制停止任意第三方线程或已经发生的外部副作用。

### 4. 明确过载、取消和调用分组

当 SDK 返回 `CallError::Scheduling(ScheduleError::QueueFull)` 时，调用方可以明确报告过载。本示例让 PTC 立即返回这类错误，释放其他待处理读取。原有的业务报错仍按工具失败处理。注意区分入口拒绝与下游拒绝，后一种情况下已有子调用可能完成，不能对包含写操作的整段程序盲目重试。

本次 SDK 修复了透明 waterfall Hook 将调度错误转换成普通文本的问题。同步和异步链路、单独取出的回调均有[反例验证](../tests/waterfall_control.rs)。原 0.4.0 离线包未包含这项修正。使用本示例包的 SDK 即可复现，ctx 信封和插件清单字段没有变化。

当交互请求和批量请求共享入口时，可信宿主可用 `CallOptions::with_flow` 将两者分组。子调用继承分组。内核只处理不透明的分组标识，业务身份和分类规则由上层决定。

~~~rust
let options = CallOptions::default().with_flow(group);
let client = AgentLoopService::bind_with(&handle, options);
let turn = client.followup(session, input).await?;
~~~

分组改变排队顺序。它不预留名额，不扩大队列，也不能抢占正在执行的调用。插件内部自行发起的网络访问和私有线程不经过 ctx，需在插件或隔离环境中单独治理。

### 5. 复用本例接入自己的工具

如果把本地查价改为异步访问业务服务，先保留 `Prices` 接口、`stock.price` 服务键和查价结果结构。实现新的 `Prices::lookup`，在 [product.rs](src/product.rs) 中将 `stock::Book` 换成自己的实现，继续通过 `ctx.provide::<PricesService>` 注册。PTC 和 Agent Loop 的代码可以保持不变。异步客户端可在实例内共享，用户参数、请求凭据和中间结果应由单次调用持有。

接入时先用一份已知的返回数据核对单轮答案，再跑多会话场景。如果后端只允许少量连接，在产品侧给 `price-book` 配置相应的服务容量，分别观察 `peak_running`、`peak_queued`、`rejected` 与用户 P95。队列持续增长时，先核对后端每秒能完成多少次查询，再决定是否需要扩大并行度。压测前应确认目标服务允许承受相应负载。

## 验证与复现

在新的输出目录运行 `sh sdk/agent-loop/check.sh /tmp/aios-ptc-full full`，可追加 2,000 和 5,000 会话、慢存储、晚到查询及持续负载。脚本使用一套固定的产品预算，未从机器核数推断生产配置。

如需重复运行并保留原始数据，在示例目录执行以下命令。若已设置 `CARGO_TARGET_DIR`，请将下方的 `target` 换成该目录。

~~~bash
cd sdk/agent-loop
cargo build --release --locked --examples --bins
python3 -B fixtures.py /tmp/ptc-data --sessions 5000
python3 -B benchmark.py /tmp/ptc-burst --bin target/release/examples/load \
    --data /tmp/ptc-data --suite full --reps 5
python3 -B steady.py /tmp/ptc-steady --bin target/release/examples/steady \
    --data /tmp/ptc-data --sessions 1 32 128 1000 2000 --seconds 8 --reps 3
python3 -B steady.py /tmp/ptc-zero --bin target/release/examples/steady \
    --data /tmp/ptc-data --sessions 1 32 128 1000 2000 --seconds 8 --reps 3 --model-ms 0
python3 -B benchmark.py /tmp/ptc-arrivals --bin target/release/examples/load \
    --data /tmp/ptc-data --suite arrival --reps 20
python3 -B steady.py /tmp/ptc-width --bin target/release/examples/steady \
    --data /tmp/ptc-data --sessions 1000 --widths 1 2 4 10 --seconds 8 --reps 3
python3 -B steady.py /tmp/ptc-window --bin target/release/examples/steady \
    --data /tmp/ptc-data --sessions 1000 --widths 4 10 --seconds 8 --reps 10
python3 -B benchmark.py /tmp/ptc-burst --verify
python3 -B benchmark.py /tmp/ptc-arrivals --verify
python3 -B steady.py /tmp/ptc-width --verify
python3 -B steady.py /tmp/ptc-window --verify
python3 -B steady.py /tmp/ptc-steady --verify
python3 -B steady.py /tmp/ptc-zero --verify
~~~

突发测试先创建会话，再用统一时钟放行任务，检查最后一项主请求的首次提交时间不晚于第一项成功响应。端到端时延包含入口排队、两次模型回放、工具执行和结果返回。持续测试让每个会话在上一轮完成后立即提交下一轮。结果按固定时间窗统计，尾部样本跟踪至结束。所有数据都是客户端和宿主同进程测量。

默认每次模型回放等待 25 ms。`--model-ms 0` 去掉定时等待，仍解析流式参数、执行真实 JavaScript、读文件、查价并生成最终回复。此时测到的是这套插件组合的处理能力。单独的消息通道、用户网络以及真实模型推理需要另外测量。

### 与原版 DSH 核对

[原版驱动](reference/dsh.mjs)固定 `@deepseek-ai/cordis` 4.2.1 和 DSH 0.3.0-rc.4。使用原版 agent、agent-loop、tool-registry-ptc、ptc-runtime-node、tool-fs、tool-call-timeout-policy 等插件，新增回放模型和查价工具。可选对照需要 Node.js 24.16.0、npm 和联网安装依赖的环境。

~~~bash
# 在 sdk/agent-loop 目录下，沿用上面的数据目录
npm ci --prefix reference --ignore-scripts --no-audit --no-fund
sh reference/run.sh /tmp/ptc-data /tmp/ptc-dsh
python3 -B benchmark.py /tmp/ptc-match --bin target/release/examples/load \
    --data /tmp/ptc-data --oracle /tmp/ptc-dsh
python3 -B benchmark.py /tmp/ptc-match --verify --oracle /tmp/ptc-dsh
~~~

| 原版接口或行为 | 本例对齐的范围 |
|---|---|
| ctx.agents.create、agent.followup、agent.whenIdle | 独立会话和回合驱动。Rust 侧 followup 返回本轮完成的 Future |
| ctx.llm.stream、ctx.tools.execute | 单块流式模型输出、工具参数组装、调用 ID 对应和结果回传 |
| run_code、ctx.ptcRuntime.run、tools/execute | 执行同一个 JavaScript 程序，检查外层及子调用计数 |
| maxParallelSubCalls、maxSubCallsPerMinute | 默认窗口 10、默认每分钟 1,024 次，按程序超时预算折算尝试次数上限 |
| read、price | 核对文件内容、读取顺序、单价、库存总量和金额 |

原版选择 `vm-script` 模式，压测驱动限制同时启动的程序数为 8。该限制保护测试机，未改动 DSH 包。Rust 示例在进程内使用 QuickJS，运行相同的受控脚本。两边的隔离方式和运行环境不同，原版用于核对行为，性能对照只在相同 Rust 宿主内进行。

本例只接受由已校验数字参数生成的固定脚本，不提供任意代码执行接口。QuickJS 上下文隔离不能替代进程沙箱。Rust 契约是进程内参考实现，未覆盖完整的 DSH 交互协议、任意工具注册、终端权限审批、模型推理质量、持久 REPL 或会话持久化。
