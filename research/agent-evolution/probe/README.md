# 自进化与插件交付实验

独立 Cargo 工作区。使用仓库内的 Rust 微内核和可信动态库 SDK，不修改产品的默认构建。所有源代码均为固定测试样本或受限模板。没有接入真实模型、用户数据、网络服务或生产凭据。

## 复现方法

在 Linux x86_64 上使用 Rust 1.98.1、`wasm32-unknown-unknown` 目标、Python 3、Bash、GNU coreutils 及支持 PSS 的 `/proc`。从本目录执行。

```bash
export RUSTUP_TOOLCHAIN=1.98.1
rustup target add wasm32-unknown-unknown
bash run.sh
```

已安装目标且已缓存依赖时，直接执行 `CARGO_NET_OFFLINE=true bash run.sh`。脚本默认最多使用两个 Cargo 构建任务。生成文件放在仓库的 `target/evolution-evidence/`，不会覆盖 [归档数据](../results/)。编译器在实验机上运行，测试不提供隔离构建服务，勿以此脚本编译来源不明的项目或加载外部动态库。

可用下列命令清理实验目录中的编译产物，保留 JSON。

```bash
cargo clean --target-dir "$(cd ../../.. && pwd)/target/evolution-evidence/target"
```

## 各项实验

| 入口 | 核对内容 | 归档 |
| --- | --- | --- |
| `build.sh` | 分别编译四种宿主和测试制品。动态库使用本项目 SDK，编译宿主时固定两份制品的摘要 | [制品大小](../results/results.json) |
| `compare.py` | 正常换版、回退、独立范围、错误候选、Wasm 私有状态、调用校验、内存及耗时 | [原始轮次与中位数](../results/results.json) |
| `learn.py` | 使用独立随机种子的训练、评测和复查数据。生成新规则，独立比较两个业务，校验文件摘要和基础版本 | [规则选择](../results/learn.json) |
| `rolling.py` | 运行中实际编译 128 份不同的 Wasm 模块，逐版检查新旧调用、业务隔离与回退 | [连续切换](../results/rolling.json) |
| `soak.py` | 每轮装入 8 个实例再全部撤下，交替两个版本，共 1,024 轮。逐轮检查活动实例数、进程、线程和文件描述符 | [静态](../results/linked.json) · [常驻引擎](../results/global.json) · [每实例](../results/instance.json) · [每版本](../results/version.json) |

## 实现与测量边界

- 宿主由 `src/main.rs` 实现。通过 `KernelBuilder::register_configured` 创建服务，`ctx.publish` 发布，`ctx.defer` 登记清理。装配走 `prepare_configured` 和 `commit`，旧调用退出后用 `collect_retired` 检查清理。切换测试专设一条临时线程，在一次服务调用内两次读取，中间完成发布。
- `policy.rs` 为四个后端共用的 Rust 排序函数。四个候选分别占用两个字节，低字节表示质量，高字节表示预计耗时。输出 0 至 3，4 表示没有符合要求的候选。对照版本不限制耗时，预置改进版本上限为 64。学习实验生成的模块与两个预置版本摘要均不同。
- 静态宿主预链接两种实现。Wasm 使用 Wasmi 2.0.6，解释执行核心模块，每份文件上限 64 KiB，每个 Store 的线性内存上限 128 KiB，最多一个实例、一块内存、一张 32 项以内的表。初始化和每次调用分别给 10,000 单位执行预算，禁用全部导入。宿主还检查返回值。这些限额只用于本实验，不能视为整个宿主的内存上限。
- 原生动态库经过现有 AIOS 加载器的线程和消息通道。独立进程使用同一 Rust 可执行文件的多个进程和阻塞管道。所有宿主在服务内通过互斥锁管理实例。四种宿主按轮打乱顺序运行，调用时间在 Rust 中计量，不含控制脚本的通信和编译时间。
- `/proc/<pid>/smaps_rollup` 的 PSS 按共享比例分摊映射页。取宿主与其直接工作子进程之和，不计测试控制程序和外部编译器。表格各列分别取中位数，容量规划另需评估高峰内存、并发、编译及实际数据传输。
- `PROBE_WASMI_SCOPE` 只在实验中选择引擎持有方式。默认 `version` 逐字节比较仍存活的模块，共享代码且独立保存状态。常驻引擎对照每次都创建新 Module，未使用编译缓存。
- 控制命令由可信脚本串行发送。`promote` 核对当前范围的基础版本和实际装入的字节摘要，不能替代面向外部请求的鉴权、签名、隔离构建或正式发布系统。本实验没有修改底座的装配规则，也没有扩大形式化证明的范围。
