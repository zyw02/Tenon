# 底座与插件选型数据

本目录保留 AIOS 设计文档中两个表格的测试程序和数据。用 Python 3.11 或以上版本执行 `python3 -B check.py`，即可从两批 CSV 重算表格并核对已存结果，无需编译。另从已有原生插件换版实验读取重启和局部更新的就绪时延。

## 两个决策使用不同的口径

- **底座独立部署。** 在 Linux x86_64 上分别启动能接收装配的空载进程，均无业务插件、模型及网络调用。AIOS 采用 [Rust 底座启动程序](../src/kernel.rs)，创建作用域、提交空装配并查询注册表。主要对照组计入动态库加载器、宿主 SDK 和匹配的动态标准库。[Cordis 启动程序](cordis.mjs)创建根上下文与子作用域，确认注册表就绪且测试服务尚未登记。它使用公开发行的 @deepseek-ai/cordis 4.1.0 和 @deepseek-ai/cosmokit 1.9.0。运行文件仅保留两个包的 JS 入口、包清单、启动脚本和 Node.js 22.16.0 可执行文件。对 Node 的独立副本剥离符号，Rust 发布版本也移除符号。两端均不计操作系统公共库，不含编译和开发工具。按未压缩文件字节数累加。产品已内置相同 Node.js 时，额外交付量只需计算其余 83,784 字节。另测不含加载器的 Rust 空底座及仅启动 Node.js 的对照组，便于区分运行环境与框架开销。
- **已具备运行环境时添加一个工具。** 同一 AIOS 微内核运行相同的 32 位 FNV-1a 校验。分别交付 [Rust 动态库](../src/plugin.rs)、[Rust 独立程序](../src/child.rs)、[TypeScript 编译后的脚本](../src/child.ts)。统计插件或独立工具文件的字节数，宿主和共用运行环境不重复计入。两个子进程共用同一套管道协议和 Rust 调用路径，动态库使用真实加载器和专用执行线程。脚本会复用 Node 内置模块，独立程序包含其静态链接代码。结果的差异包含部署方式和编译选项的影响。

[首批](results/batch-1/summary.json)和[复测](results/batch-2/summary.json)分别保留文件清单、SHA-256、编译器版本及样本摘要。每批每种配置独立启动 51 次，随机调整顺序，共 714 次计入统计。每项先试运行一次预热文件缓存。启动计时涵盖进程创建至收到就绪通知。两批合并计算启动中位数和就绪时 PSS、RSS 各自的第 95 百分位值。PSS 按各进程的共享比例分摊物理页，RSS 计入进程驻留的所有物理页，启动数据不含冷盘读取和编译。

每个工具进程先执行 256 次预热，再分别对 1 KiB 和 64 KiB 的 ASCII 输入执行 1,024 和 128 次串行调用。每次均核对结果。计时包含服务调用、线程或进程通信、计算和结果返回，不含准备输入和校验结果。合并两批内每轮单次调用的 P50，再取其中位数。该小工具主要用于对比两条部署路径，不能按插件数量外推完整产品的内存或吞吐。

## 空载内存和 CPU

AIOS 空载 PSS 与 RSS 的 P95 分别为 2.31 MiB、3.96 MiB。Cordis 空载时分别为 44.45 MiB、47.32 MiB。两项内存指标来自相同的每种配置 102 次启动，分别取百分位。PSS 对共享页按比例分摊，RSS 按每个进程实际驻留的页面计数。跨进程相加时，RSS 会重复计算共享页。

[空闲 CPU 测量](idle_cpu.py)在相同的空载启动程序上独立执行。测量前后均核对可执行文件及运行库与原始记录的 SHA-256。每种配置独立启动 3 次，就绪 0.5 秒后开始，每次等待 10 秒，不提交插件请求。累计进程 CPU 时间除以实际计时窗口的总时长，按一个逻辑核满载为 100% 计算。[六个采样窗口](results/idle-cpu.json)的进程 CPU 时钟均无可分辨的增量，表中以低于 0.01% 表示。该指标不包含启动，不用于推断有请求时的占用。

[官方插件对照](../official-tools/README.md)在每秒 100 次调用的固定负载下复测，另列挂载插件后的新增 PSS、RSS、每百次 CPU 时间及平均占用率。

## 直接重启

[纯 Rust 组合](../../hotplug-decision/results/restart/native.json)与[跨生态组合](../../hotplug-decision/results/restart/mixed.json)分别有 41、23 轮对照。比较相同条件下 `fast`（优化退出后的宿主重启）与 `live`（只更新原生插件）的 `ready_ms` 中位数。制品在计时前已就绪。数据来自现有宿主的 C ABI 动态库实验，度量的是整体重建和局部换版的影响范围，不作为新 Rust ABI 原型的发布延迟。详见[重启对照方法](../../hotplug-decision/methods.md)与[在途任务记录](../../hotplug-decision/results/restart/gates.json)。

语言选择与重启逻辑取自 [Cordis 论文第 6.4 节](https://arxiv.org/pdf/2608.25512#page=73)及[第 1.2.2、1.2.3 节](https://arxiv.org/pdf/2608.25512#page=5)。论文讨论依赖解析、代码装卸、状态恢复和故障影响范围。文档中的量化数据均来自项目本地对照。

## 重新运行

工作目录为本目录。准备 Rust 1.98.1、GNU binutils、Python 3.11+、Node.js 22.16.0、上述两份 JavaScript 包、TypeScript 6.0.3 和 @types/node 22.20.5。设置绝对路径 AB_NODE（Node 可执行文件）、AB_PACKAGES（含两个包的 node_modules）、AB_TSC（TypeScript 的 bin/tsc）、AB_TYPE_ROOTS（包含 node 的 @types 目录）。每次使用独立的临时目录，避免覆盖已保存数据。

```sh
export AB_WORK="$(mktemp -d "$(cd ../../.. && pwd)/target/selection-XXXXXXXX")"
export RUSTUP_TOOLCHAIN=1.98.1
bash build.sh
python3 -B evaluate.py "$AB_WORK"
python3 -B check.py "$AB_WORK"
python3 -B idle_cpu.py --run "$AB_WORK/dist" --file "$AB_WORK/idle-cpu.json"
```

完整重新运行需要 Cargo.lock 中该构建配置的依赖。可在已缓存时设置 CARGO_NET_OFFLINE=true。检查后可清理本次临时目录。
