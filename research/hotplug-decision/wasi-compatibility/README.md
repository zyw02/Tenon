# Rust 插件热替换选型与 WASI 接口验证

AIOS 的热替换以插件绑定为单位。无论插件以原生库还是 Wasm 交付，底座都要准备候选、检查依赖、切换绑定、等待旧调用结束，再释放资源。插件运行方式可以单独选择。

| 插件需求 | 建议路径 | 选择依据 |
| --- | --- | --- |
| 已审核的 Rust 插件，依赖现有 SDK 后台任务、原生库或系统接口，且可共担进程故障 | 在共享插件宿主中加载独立 `cdylib`，用版本化 C ABI 调用 | 可保留现有原生实现与依赖。共享进程内的插件没有独立的地址空间，必须满足卸载约束 |
| 接口清晰、适合限制系统访问的计算或策略插件，尤其是智能体生成的候选代码 | 优先评估 Wasm。一个引擎可承载多份插件实例，每个独立退役的实例使用独立 Store | 宿主显式提供权限，限制计算和内存，便于按实例回收。预编译制品必须来自可信构建端 |
| 必须使用原生能力，又不能安全共享进程的插件 | 独立受限宿主，按需启动或交接进程 | 进程负责限制故障范围，系统权限仍需显式约束 |

## 影响决定的是系统接口和信任范围

在相同 Rust 1.98.1 工具链下，使用本仓库现有 [SDK](../../../native/sdk/src/lib.rs#L44-L79) 和[同一段插件代码](probe.rs)。每次启动一个测试命令，调用 SDK 的 START 和 STOP。命令内分别验证排序、读取授权文件、通过 `Tasks::spawn` 申请后台任务，以及通过 `std::process::Command` 执行测试目录下的 echo。后台任务通过退出后读取标志确认任务完成。外部命令先确认文件可见，再验证命令的退出状态和输出。

| 编译目标与运行环境 | 排序 | 读取授权文件 | SDK 后台任务 | 启动外部命令 |
| --- | --- | --- | --- | --- |
| x86_64 GNU/Linux | 成功 | 成功 | 成功 | 成功 |
| wasm32-wasip2，Wasmtime 48.0.11 | 成功 | 成功 | Unsupported | Unsupported |
| wasm32-wasip2，Wasmtime 38.0.4 | 成功 | 成功 | Unsupported | Unsupported |
| wasm32-wasip1-threads，Wasmtime 38.0.4 开启线程扩展 | 成功 | 成功 | 成功 | Unsupported |

每一项重复 5 次，结果相同。[原始返回值与制品摘要](observations.json)保留了对照条件和错误信息。另做两项检查。

- Wasmtime 48.0.11 的 WASI 0.2 配置撤掉测试目录授权后，读取同一文件返回 NotFound。
- 对 [Rust 线程扩展目标](https://doc.rust-lang.org/rustc/platform-support/wasm32-wasip1-threads.html)，[Wasmtime 38.0.4](https://github.com/bytecodealliance/wasmtime/blob/v38.0.4/src/commands/run.rs#L873-L897)可启用 `-S threads=y`，而 [48.0.11 的命令行程序](https://github.com/bytecodealliance/wasmtime/blob/v48.0.11/src/commands/run.rs#L1072-L1081)已拒绝这个选项。这说明实际可用的能力与编译目标、运行时和宿主配置相关。

**导出接口也要适配。** 使用 [SDK 原生导出宏](../../../native/sdk/src/lib.rs#L232-L244)单独编译时，Linux 的 `cdylib` 成功。两个 Wasm 目标在本次默认编译配置下均被 SDK 要求的 `panic=unwind` 检查拒绝。上表使用命令入口在模块内部调用 SDK，避免把导出宏的限制误认为系统操作本身的限制。这里没有修改 SDK，也没有把命令程序当作热替换实现。

**改造路径。** 底座可将后台任务和外部命令封装为经过授权的宿主服务。插件提交请求并持有任务标识。宿主按插件实例管理权限、超时、取消与结果，卸载时先停止任务并释放句柄。对于所有生态本就需要统一管理的系统操作，这项投入可以复用。需要直接使用本机专有库或系统语义的插件，还要逐项适配。已经由宿主启动的进程和外部操作，无法单靠释放 Wasm 实例撤回。

## 热替换与功能测试的区别

[同一计数工具和执行前 Hook 的 25 轮换版对照](../README.md#L104)使用独立的 Wasm 适配器。预编译 Wasmtime 切换中位数 2.12 ms，原生库 2.63 ms，Wasmi 解释执行 3.00 ms，Wasmtime 加载时编译 126.82 ms。计时开始前已备好制品。该组实验的 Wasm 适配器只实现了所需同步调用，未复刻原生 SDK 的后台任务和完整取消逻辑。数据支持 Wasm 能快速换版，不能据此判定所有负载的胜负。

[中断对照](../results/limits.json)中，设置约 3 ms 后触发中断，计算循环在约 3.17 ms 停下，已进入的同步宿主函数仍执行约 40 ms。原生实现同样要处理阻塞与取消。选择 Wasm 的实际收益在于约束模块执行和访问范围。[Wasmtime 实例隔离](https://docs.wasmtime.dev/security.html)和 [Store 生命周期](https://docs.wasmtime.dev/api/wasmtime/struct.Store.html)可用于设计插件卸载边界。

## 复核

[检查程序](check.py)只运行自建探针，使用 Bubblewrap 隔离网络及临时文件。需要 x86_64 GNU/Linux、Rust 1.98.1、上述两份 Rust Wasm 目标及两个指定版本的 Wasmtime CLI。设置环境变量 WASMTIME48 和 WASMTIME38，分别指定两个可执行文件的路径。可选变量 WASI_SYSROOT 指定存放两份目标标准库的独立 Rust 系统目录。

从本目录执行 `python3 -B check.py`。程序检查构建和返回结果，输出 JSON，并清理自己创建的构建目录。旧版运行时仅用于核对接口差异。
