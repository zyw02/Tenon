# DSH Web 十组件原生 vs Rust 拆分测试对比报告

本报告基于实际执行的最终两套套件，不使用估算值或手工编造的成功输出。原生组与拆分组在真实模式下都调用 `deepseek-official / deepseek-flash`；mock 仅用于另一组明确标注的确定性工具链实验。

> 本文和配套图表保留原始实验结果。此后采样器增加了拆分装配确认、预热与正式采样交接，并剔除 PSS 不完整的样本。旧数据没有按新口径重测，启动耗时、内存峰值和分阶段资源统计不宜直接与新版结果比较。

## 1. 实验矩阵与总结

| 套件 | 原生运行 | 拆分运行 | 每侧预热/正式样本 | 有效正式样本 | 无效正式样本 |
|---|---:|---:|---:|---:|---:|
| 真实 DeepSeek | 10 | 10 | 1 / 3 | 60 | 0 |
| 确定性 scripted model + 真实工具 | 10 | 10 | 1 / 10 | 200 | 0 |
| **合计** | **20** | **20** | — | **260** | **0** |

两种真实拓扑为：

```text
原生：Python 测量器 → 直接启动官方 Node DSH Web（无 Rust、无 A、无 standin）
拆分：Python 测量器 → Rust DshHost → A 原版组件 worker + B 官方 DSH Web worker
```

原生组仅加载测试所需 benchmark driver（mock 模式另有 scripted model fixture）；生产适配层、mirror、standin 和 Rust 均不存在。拆分组资源统计覆盖 A、B 和 Rust，而不是只统计 B。

### 核心结论

- **功能等价性：**十个组件在两种架构下都完成了各自声明的代表工作负载。真实组 60/60、确定性组 200/200 正式样本有效，且所有进程和 socket 清理成功。
- **常驻内存：**真实组拆分方案的 idle PSS 平均增加 **70.67 MiB**，逐组件范围为 **59.32–82.91 MiB**，相对原生平均约 **21.6%**；确定性组平均增加 **68.86 MiB**。十个组件的拆分 PSS 全部更高。
- **工具段时延：**真实组“拆分减原生”的逐组件差值中位数为 **+32.50 ms**，9/10 组件为正；确定性组为 **+15.25 ms**，7/10 组件为正。它更接近跨进程适配成本，但不能视为固定每次调用税。
- **端到端时延：**真实组差值中位数为 **+42.13 ms**，但不同组件有正有负，模型/API 本身为秒级，不能据此声称拆分一定更快或一定更慢。
- **启动：**真实组拆分启动差值平均约 **+525 ms**，确定性组约 **+260 ms**。每个拓扑只有一个启动观测值，不能当成稳定的启动性能分布。

## 2. 真实 DeepSeek：内存与时延明细

PSS 单位为 MiB，时延单位为 ms；runMs 是 `followup → whenIdle`，toolMs 来自原生 `tool/call → tool/result`。

| 组件 | idle PSS 原生 | idle PSS 拆分 | PSS 增量 | toolMs 原生 | toolMs 拆分 | runMs 原生 | runMs 拆分 |
|---|---:|---:|---:|---:|---:|---:|---:|
| `tool-fs` | 325.97 | 393.32 | +67.35 | 28.00 | 69.00 | 2149.02 | 1792.15 |
| `persistent-bash` | 328.72 | 395.52 | +66.80 | 604.00 | 659.00 | 3483.52 | 4064.09 |
| `tool-schedule` | 328.97 | 411.89 | +82.91 | 69.00 | 137.00 | 3566.06 | 3816.98 |
| `web-fetch-http` | 324.79 | 394.21 | +69.42 | 13.00 | 25.00 | 1870.73 | 1841.42 |
| `tool-todo` | 329.72 | 400.13 | +70.40 | 26.00 | 18.00 | 2110.10 | 1888.80 |
| `tool-registry-native` | 325.15 | 396.89 | +71.74 | 8.00 | 24.00 | 1427.75 | 1826.36 |
| `skill-filesystem` | 329.96 | 401.22 | +71.26 | 13.00 | 64.00 | 1684.24 | 1797.81 |
| `tool-present` | 333.30 | 392.62 | +59.32 | 17.00 | 60.00 | 1749.77 | 1535.60 |
| `tool-ask-user` | 321.37 | 395.42 | +74.05 | 12.00 | 36.00 | 1463.71 | 1816.09 |
| `tool-skill` | 324.02 | 397.42 | +73.41 | 24.00 | 40.00 | 1989.00 | 1740.11 |

真实模型和网络时延占 runMs 的主要部分，因此 toolMs 与 runMs 必须分开解释。真实组每侧每组件只有 3 个正式样本，表中数值用于描述本次实验，不构成统计显著性结论。增量列按未取整原始值计算，所有显示值四舍五入到两位小数。

## 3. 确定性真实工具：时延明细

这一组不使用真实 API，但十个工具及其原生服务都真实执行，用于减少模型选择和输出长度波动。

| 组件 | toolMs 原生 | toolMs 拆分 | toolMs 增量 | runMs 原生 | runMs 拆分 |
|---|---:|---:|---:|---:|---:|
| `tool-fs` | 26.50 | 80.00 | +53.50 | 179.03 | 226.69 |
| `persistent-bash` | 432.50 | 481.50 | +49.00 | 576.81 | 633.61 |
| `tool-schedule` | 22.00 | 47.00 | +25.00 | 190.58 | 170.20 |
| `web-fetch-http` | 38.50 | 47.00 | +8.50 | 162.25 | 171.04 |
| `tool-todo` | 52.00 | 40.00 | -12.00 | 150.95 | 188.27 |
| `tool-registry-native` | 33.50 | 46.00 | +12.50 | 207.44 | 373.15 |
| `skill-filesystem` | 46.00 | 28.50 | -17.50 | 155.96 | 184.50 |
| `tool-present` | 55.50 | 78.00 | +22.50 | 146.91 | 178.01 |
| `tool-ask-user` | 45.00 | 63.00 | +18.00 | 154.66 | 153.12 |
| `tool-skill` | 53.00 | 38.00 | -15.00 | 140.20 | 225.89 |

mock 的 llmMs 是本地 scripted adapter 时间，不代表真实模型。完整 idle/peak RSS/PSS 与启动汇总见 `web-performance-evidence/summary.md`；逐轮原始值保存在原始套件各运行的 `run-result.json` 的 `analysis.jobs` 中。

## 4. 架构取舍

### 原生 DSH 更适合

- 追求最低常驻内存、最少进程和最简单部署；
- 对跨进程隔离、Rust 统一授权和组件独立装配没有需求；
- 希望尽量减少工具调用链上的进程跳转。

### Rust 拆分方案更适合

- 需要 A/B 故障隔离、独立组件装配和 Rust Kernel 的授权边界；
- 需要逐步把组件迁移到统一底座，而不是继续扩大单个原生进程；
- 能用本次测得的 59.32–82.91 MiB 额外 PSS 和一定工具段开销交换这些工程能力。

本实验没有测量故障恢复率或安全收益，不能把隔离与授权优势写成性能优势；它们属于架构能力和既有功能验证范围。

## 5. 真实输出与图表证据

- [内存对比图](web-performance-evidence/memory.svg)
- [时延对比图](web-performance-evidence/latency.svg)
- [完整方法、环境、逐架构汇总及原始日志 SHA-256](web-performance-evidence/summary.md)
- [结构化 comparison.json](web-performance-evidence/comparison.json)
- [表格 comparison.csv](web-performance-evidence/comparison.csv)

以下证据卡由真实 DeepSeek 的最后一个 assistant 回答、真实工具结果、进程计数和 bridge 计数生成，不是手工绘制的成功截图：

| 组件 | 真实输出证据卡 |
|---|---|
| `tool-fs` | [evidence-tool-fs.svg](web-performance-evidence/evidence-tool-fs.svg) |
| `persistent-bash` | [evidence-persistent-bash.svg](web-performance-evidence/evidence-persistent-bash.svg) |
| `tool-schedule` | [evidence-tool-schedule.svg](web-performance-evidence/evidence-tool-schedule.svg) |
| `web-fetch-http` | [evidence-web-fetch-http.svg](web-performance-evidence/evidence-web-fetch-http.svg) |
| `tool-todo` | [evidence-tool-todo.svg](web-performance-evidence/evidence-tool-todo.svg) |
| `tool-registry-native` | [evidence-tool-registry-native.svg](web-performance-evidence/evidence-tool-registry-native.svg) |
| `skill-filesystem` | [evidence-skill-filesystem.svg](web-performance-evidence/evidence-skill-filesystem.svg) |
| `tool-present` | [evidence-tool-present.svg](web-performance-evidence/evidence-tool-present.svg) |
| `tool-ask-user` | [evidence-tool-ask-user.svg](web-performance-evidence/evidence-tool-ask-user.svg) |
| `tool-skill` | [evidence-tool-skill.svg](web-performance-evidence/evidence-tool-skill.svg) |

## 6. 原始数据位置与复现

- 真实套件：`/tmp/unified-adapter-web-bench-real-full-1798471651`，runId `1bfe0e3c0dcf4860aeedb2a0e1970eaf`。
- 确定性套件：`/tmp/unified-adapter-web-bench-mock-final-1798472129`，runId `fcc889497aa14f33883fdbd846200b98`。
- 两套数据的 Git HEAD 均为 rebase 前的 `5eca5df74f33d923c48772ce0d2861662db00e5b`；DSH `0.3.0-rc.4`、Node `v24.22.3`、Rust `1.98.1`。迁移到最新 main 后未重新测量，因此这些数值是历史实验证据，不冒充新基线的性能复测。
- 为遵守 main 的组件命名规则，报告展示路径和对应原始目录统一使用 `unified-adapter-` 前缀；样本数值、runId 和业务输出含义未改变。
- 原始 stdout/stderr 只以权限 `0600` 保存；报告不复制 bearer URL，所有输出均做凭据/token 扫描。
- 复现命令与文件说明见 [`adapter/performance/README.md`](../performance/README.md)。

## 7. 适用范围与限制

- 十个组件是**逐组件单切片对照**，不是把十套双进程同时启动，也不是 preset-scoped 任意迁移。
- 真实组每侧每组件 3 个正式样本，确定性组 10 个；启动时间每侧仅一个观测值。
- PSS 跨进程按比例分摊共享页，更适合比较总 footprint；RSS 求和会重复计算共享页，因此额外 RSS 不能直接当成唯一物理内存成本。
- `/proc` 每 250 ms 采样，可能漏掉更短命的子进程；峰值只代表实际采样到的状态。
- `tool-ask-user` 使用原生服务驱动和自动回答器，不宣称浏览器问答 UI；其他浏览器 RPC/UI、完整 preset 迁移和未声明功能也不在本报告结论内。
- 正式真实套件使用用户明确授权沿用的真实 Key；Key 未进入源码、Git、报告或命令参数，临时凭据文件已删除。
