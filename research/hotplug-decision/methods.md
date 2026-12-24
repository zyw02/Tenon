# 实验方法与数据

[设计建议和结果](README.md) · [论文对照](paper.md) · [汇总数据](results/summary.json)

## 运行环境与测试边界

- Linux 6.8.0-124-generic，x86_64，glibc 2.39。AMD EPYC 9754，当前进程可用 4 个逻辑 CPU。Rust 1.98.1，Python 3.12.3，Node.js 24.22.1。Wasmi 2.0.6，Wasmtime 48.0.11。应用使用 Release 构建并剥离符号。
- 依赖本地已安装的 OpenClaw 2026.12.4 和 DSH 0.2.2-rc.5。Claude Code 使用真实 settings 格式及命令 Hook 适配器，未运行完整 Claude Code 客户端。调用本地回环地址的确定性模型模拟服务，无远程推理、下载、身份认证及外部 API 计费。测量期间使用新建临时目录。
- 测试针对当前工作区的源码。基线提交为 `66357a4`，还包含工作区已有的未提交文件。可按[源码摘要清单](results/sources.sha256)核对参与实验的实现。变更均在实验目录或独立构建副本里进行，未将 Wasm 试验后端、分配器设置或退出优化写入产品代码。
- 时间使用单调时钟。重启按旧进程退出时间与新进程到装配查询返回的时间之和统计。在线发布从提交更新命令计到同一宿主的装配查询返回。按升序第 `ceil(0.95 × n)` 个样本取 P95。就绪、首次任务完成、旧版本释放分别计量。就绪时间不直接等于服务不可用时间。
- 文件缓存经过预热，每组起始预热轮不计入性能汇总。启动重建宿主进程，未清空系统文件缓存。制品在计时前已经放置，编译开销另测。PSS 汇总宿主和直接子进程，按共享页的比例分摊内存。RSS、虚拟地址空间、磁盘字节和 PSS 分开记录。抽样值不能代替全程峰值。

## 实验与原始记录

| 问题 | 运行方式与核验 | 数据 |
| --- | --- | --- |
| DSH 中的实际重载行为 | [cordis.mjs](cordis.mjs) 在临时目录写入并变更真实的间接依赖，观察两个使用者、无关入口、导入异常及修复。以 `--expose-internals` 运行，主动开启源码监听。[parity.sh](parity.sh) 复用现有 Cordis 与 Rust 测试 | [测试输出摘要](results/parity.txt) |
| 重启对照 | [build_agent.py](build_agent.py) 构建现有宿主、静态对照和实验副本。退出副本只在最后一批回收完成后增加一次作用域检查。[restart.py](restart.py) 在每轮内打乱模式顺序，常规 41 轮，较重的组合和账本 23 轮 | [逐项原始数据](results/restart/)、[编译制品大小与摘要](results/builds.json) |
| 状态和故障 | 确定性模型暂停已接收请求，更新时释放 250 毫秒计时器。7 轮对比在线切换、等待退出、强制终止。另测文件锁、坏文件和运行时登记。强制终止只针对实验创建的临时宿主 | [任务记录](results/restart/gates.json)、[故障检查](results/restart/failures.json) |
| 服务是否能继续 | [serving.py](serving.py) 给模块导入增加 250 毫秒等待。比较串行控制命令和 50 毫秒轮询的独立文件监听，交替次序各 15 次 | [查询与服务时间](results/serving.json) |
| 实际工具的四种交付方式 | [build_guest.py](build_guest.py) 仅在临时副本重接插件导出和宿主加载，使用 [guest_entry.rs](guest_entry.rs)、[guest_runtime.rs](guest_runtime.rs)。[guest_compare.py](guest_compare.py) 验证坏候选被拒、旧调用延迟期间完成新调用、回退和撤下，另测 25 轮 | [逐次结果](results/guest.json) |
| 编译开销 | [build_cost.py](build_cost.py) 修改目标代码并核对 7 个不同摘要。复用已完成的依赖构建，直接调用优化的 rustc 和 Wasmtime 预编译工具。`/usr/bin/time` 的最大 RSS 单独记录，不将各进程的峰值加总 | [构建观测](results/source-build.json) |
| 执行引擎 | [engines.py](engines.py) 生成相同输入并独立计算期待结果。[引擎宿主](engines/src/main.rs) 以随机顺序执行 12 种配置各 31 轮。每项先预热 3 次，再自适应取 1 到 100 万次调用，目标一批约 12 毫秒。Rust 内计时，排除 Python 通信和读取输入文件 | [汇总与输入](results/engines.json)、[原始批次](results/engine-trials.json)、[功能限制](results/limits.json) |
| 多实例内存 | [scale.py](scale.py) 和 [scale.rs](scale.rs) 逐级启用 1、4、8、16 个独立实例并执行，随后释放。原生路径另外循环到 10 次并检查进程映射、文件描述符和线程。原生库在这组微基准中各用独立 Loader，不代表产品默认允许 16 个实例 | [实例数和 PSS](results/scale.json) |
| 并发对照 | [concurrent_load.py](concurrent_load.py) 和 [concurrent.rs](concurrent.rs) 使用独立调用线程，同步起跑，逐个核对结果。每个实例预热 6 次再执行 64 次，9 轮随机化组合。针对单个实例的串行调用上限保持不变 | [每轮吞吐、延迟和 PSS](results/concurrent.json) |

性能数据仅代表本机及所选工作负载。多进程微基准使用二进制管道调用精简可执行文件，没有完整生态宿主的加载和序列化成本。WIT 测试使用简单的字节数组输入和整数返回值。Wasm 试验不含完整 WASI 系统接口、真实外部网络和任意第三方 SDK。所有原生制品与 AOT 文件来自实验本身，摘要比对服务于试验完整性，不能替代生产发布签名。

## 安全性验证范围

| 层次 | 本次结果 | 对应证据 |
| --- | --- | --- |
| 源码和协议证明 | Verus 报告 106 项通过、0 项错误，53 个错误变体均被检测。包括[原生加载器三个决策函数](../../native/src/rules.rs)与[卸载协议的计数推理](../../verification/native_unload.rs) | [证明结果和反例](results/verification.txt) |
| 有限状态模型 | TLC 检查 25 个模型，分别计数合计 4,532,578 个不同状态，36 个模型错误变体得到预期反例。[换版模型](../../verification/CodeUpdate.tla)覆盖 3,522 个状态，[卸载模型](../../verification/NativeUnload.tla)覆盖 1,163 个状态 | [模型结果](results/verification.txt) |
| 运行时和集成 | 7 组 Rust 测试共 86 项通过，18 个运行时错误变体被测试发现，覆盖 11 项原则及联合回归。此外运行 9 项 Cordis 行为测试、真实源码监听和原生库联调 | [Rust 套件](results/tests.txt)、[生态联调](results/parity.txt)、[运行时反例](results/verification.txt) |

模型检查有规模限制。Verus 覆盖部分实际判断函数和抽象协议，未证明任意原生插件、动态链接器、所有非安全 Rust 操作或实验 Wasm 适配器的正确性。原生库仍须遵守 SDK 关于线程、回调和引用的限制。详见[项目形式化验证范围](../../docs/reliability.md)。

## 复核与复现

在当前目录执行以下命令可依据原始样本重新计算统计量，并核对源码摘要。该步骤不编译，也不联网。

```sh
bash reproduce.sh verify
```

完整重跑需要 GNU/Linux、可执行的 memfd、可读的 /proc、上文工具链及 `wasm32-unknown-unknown` 目标，另需 GNU time、三个 Cargo 工程及独立试验工程的依赖缓存。指定 Node 可执行文件、包含 node_modules 的 DSH 安装目录及 OpenClaw 的 `dist/plugin-sdk/agent-core.js` 绝对路径。

```sh
export AIOS_NODE=/path/to/node
export AIOS_DSH_ROOT=/path/to/dsh
export AIOS_OPENCLAW_CORE=/path/to/openclaw/dist/plugin-sdk/agent-core.js
bash reproduce.sh all
```

如需同时执行现有的三类形式化与反例检查，可设置 `HP_INCLUDE_PROOFS=1`，使用项目要求的 Verus、Java 和 TLC 版本。测试产生的文件位于仓库的 `target/hotplug-evidence/` 下，新统计在其中的 `verified/`，不覆盖本次归档。完整重跑会重新编译，建议预留至少 3 GiB 构建空间，未缓存的工具链与依赖另计。已有构建产物时可用 `bash reproduce.sh smoke` 快速检查关键流程。
