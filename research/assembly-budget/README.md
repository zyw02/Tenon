# 可组装底座的资源与时延复测

[架构图源文件](../../docs/diagrams/aios-composition.drawio)包含分层、协作和换版时序三页。以下记录用于核对轻量化目标及运行方式的选取。所有产物均来自独立的研究工作区，解释器及预编译引擎未加入微内核。

## 空载口径

在 GNU/Linux x86_64 上采用 Rust 1.98.1 的 release 构建，移除符号。每批各配置独立启动 51 次，轮内随机调整次序。纯底座运行[启动程序](src/kernel.rs)，创建微内核和作用域，提交空装配，读取注册表并执行回收。动态库配置执行相同操作，同时链接原生插件宿主、共享标准库和 SDK。两者均未装入业务插件、外部生态运行环境或模型。文件大小按未压缩字节数合计，操作系统公共库不计入交付物。内存从 /proc 的 smaps_rollup 读取，PSS 按共享比例分摊，表中采用第 95 百分位。

| 配置 | 所含文件 | 文件合计 | 就绪 PSS，首批 / 复测 | 建议交付体积 / 空闲 PSS 上限 |
| --- | --- | --- | --- | --- |
| 纯底座 | bare | 1,559,112 字节，1.49 MiB | 1.52 / 1.52 MiB | 2 / 2 MiB |
| 支持 Rust 动态库 | dynamic、libplugin_abi.so、libstd-*.so | 4,442,888 字节，4.24 MiB | 2.31 / 2.31 MiB | 5 / 3 MiB |

上限是本配置的设计预算。完整产品还需要单独核算实际插件、模型、组件状态与换版期间的占用。

## 同一工具的运行方式

[调用程序](src/routes.rs)使用同一微内核，执行 32 位 FNV-1a 校验，每次核对输出。Rust 与 Node.js 子进程使用相同管道协议，调用时保留进程。Rust 动态库通过[真实宿主](../../native/dylib/README.md)和执行线程调用。Wasm 的两种执行方式均开启指令预算，以专用线程运行作为主要对照，并保留直接在调用线程上执行的数据。Wasmtime 预编译在计时前完成，运行时只反序列化本次构建且摘要匹配的文件。

各数值为首批与复测的中位数。每轮先用 1 KiB 输入预热 256 次，再串行测量 1,024 次 1 KiB 及 128 次 64 KiB 请求。时延取每轮 P50 的中位数，含调用准入、调度、通信、计算和结果返回，排除准备输入、查找服务和核对答案的时间。进程启动从创建进程前至收到就绪消息，文件缓存已预热，不含编译。内存为预热后主进程与子进程的合计 PSS。

| 工具路径 | 启动至就绪 ms | PSS MiB | 1 KiB µs | 64 KiB µs |
| --- | --- | --- | --- | --- |
| Rust 子进程 | 1.73 / 1.71 | 2.10 / 2.11 | 20.02 / 20.02 | 132.69 / 131.25 |
| TypeScript 编译为 JavaScript，Node.js 子进程 | 22.85 / 22.32 | 49.80 / 49.95 | 25.26 / 25.99 | 376.38 / 379.76 |
| Rust 动态库 | 2.03 / 2.01 | 2.66 / 2.68 | 19.40 / 19.22 | 106.08 / 105.77 |
| Wasmi 解释执行，专用线程 | 1.58 / 1.61 | 2.97 / 2.97 | 26.15 / 25.53 | 472.02 / 468.37 |
| Wasmtime 预编译，专用线程 | 1.53 / 1.54 | 2.55 / 2.56 | 19.69 / 19.50 | 107.32 / 107.77 |

首批 Node.js 子进程本身的预热 PSS 中位数为 48.18 MiB。该成本可由多个插件分摊，不能按插件数量线性外推。Wasmtime 在调用线程直接执行时，1 KiB 时延为 1.88 µs，显示调度也会影响小请求。以上对比覆盖一个串行校验工具，不能推导完整 Agent 的时延、吞吐或任意语言的固有成本。

[WASI 功能对照](../hotplug-decision/wasi-compatibility/README.md)单独验证系统能力。按原工具链和运行时摘要重跑五轮，输出与[已有记录](../hotplug-decision/wasi-compatibility/observations.json)逐字节一致。Wasmtime 的 WASI 0.2 配置可读授权文件，原有 SDK 创建后台线程和标准库启动命令均返回不支持。启用特定线程扩展的另一配置可创建后台线程，仍无法直接启动命令。原生插件若依赖这些能力，需要选择兼容运行时或由宿主显式提供服务。

## 复测

[首批](results/summary.json)和[复测](results/repeat/summary.json)各有 510 条独立启动记录，均带同目录 trials.csv，包含三种空载配置和七种运行方式。构建文件的字节数、摘要和工具版本随摘要文件保存。每批以其对应制品为准。使用 Python 3.11 或以上版本从本目录执行，检查不需要编译。

```sh
python3 -B check.py
python3 -B check.py --export ../../target/AIOS-benchmark-1020.csv
```

导出命令要求目标文件尚不存在。检查程序从 CSV 重算每个字段的最小值、中位数、P95 和最大值，检查子进程数量、各轮完整性和内存取值。P95 使用有序样本中序号为向上取整的 0.95 × 样本数的值。

重新构建需要 Rust 1.98.1 和 wasm32-unknown-unknown 标准库、Node.js 22.16.0、TypeScript 6.0.3、@types/node 22.20.5、binutils 及 Python。将 AB_NODE 指向 Node 可执行文件，AB_TSC 指向 TypeScript 的 bin/tsc，AB_TYPE_ROOTS 指向包含 node 的 @types 目录，均使用绝对路径。Wasmi 2.0.6 和 Wasmtime 48.0.11 由 Cargo.lock 固定。不同运行方式分别编译，避免把未使用的运行库计入基线。

```sh
export RUSTUP_TOOLCHAIN=1.98.1
export AB_WORK="$(cd ../.. && pwd)/target/assembly-budget"
bash build.sh
python3 -B measure.py "$AB_WORK/budget" --trials 51
python3 -B check.py "$AB_WORK/budget"
```

构建和新测量只写入 AB_WORK。可在预先缓存依赖后设置 CARGO_NET_OFFLINE=true。脚本从动态库宿主的构建目录获取完全匹配的 SDK，并校验构建前后使用同一份 SDK。
