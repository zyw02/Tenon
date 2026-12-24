# AIOS Kernel

一个用 Rust 实现的插件运行时。插件声明自己提供和依赖的服务，底座依据 profile 装配插件。运行中可以加入新的服务、事件和 Hook，也可以替换已经上线的实现。

[开发手册](docs/ctx-sdk/handbook-plugins.md) · [离线 HTML](docs/ctx-sdk/developer.html) · [插件示例](examples/README.md) · [SDK 接口](docs/ctx-sdk/sdk.md) · [ctx 方法](docs/ctx-sdk/ctx.md) · [验证指南](verification/README.md)

## 快速开始

在 64 位 GNU/Linux 上安装 Rustup 和系统链接器。仓库用 [rust-toolchain.toml](rust-toolchain.toml) 选择 Rust 1.98.1。

```sh
git clone https://git.xiling.dev/Tenon/kernel.git
cd kernel
cargo run --locked
```

看到 `started` 表示空底座已启动。按 Ctrl+C 停机，资源回收完成后输出 `stopped`。默认启动只有一个 `plugin-host` 进程，不扫描插件目录，不加载示例或智能体应用。

## 编写插件与动态装配

插件只依赖 `plugin-sdk`，入口为 `apply`。两个示例共用同一份 Rust 插件源码，均从仓库根目录运行。

| 目标 | 运行命令 | 验证内容 |
|---|---|---|
| [编写服务插件](examples/greeting-plugin/README.md) | `cargo test --locked -p greeting-plugin` | 声明契约、注册服务、发起调用和撤回服务 |
| [动态装配与热替换](examples/dynamic-assembly/README.md) | `cargo fetch --locked` 后执行 `python3 -B examples/dynamic-assembly/run.py` | 在同一个宿主中装入依赖，切换服务实现，撤下并恢复插件 |

[独立交付插件](docs/ctx-sdk/handbook-runtime.md#不同单位独立构建)时，开发机与目标机可从同一版本的源码分别构建 SDK，用 `python3 sdk/interop/lab.py sdk-id` 比对兼容标识。每个版本只交付 `<构建名>.so` 和 `plugin.json`。目标机按 profile 审核安装。动态库运行在宿主进程内，只能加载满足[信任与 ABI 要求](native/dylib/README.md)的插件。

## 运行方式

| 使用方式 | 接入点 |
|---|---|
| 独立运行 | [plugin-host](host/src/main.rs) 负责进程启动、控制台和退出信号，支持[按 profile 启动](docs/ctx-sdk/handbook-host.md#使用-profile-启动)。 |
| 嵌入现有应用 | [plugin_host::Host](host/src/lib.rs) 在应用提供的 Tokio 运行时中装配插件，使用与命令行相同的加载和清理逻辑。见[嵌入示例](docs/ctx-sdk/handbook-host.md#在应用中嵌入宿主)。 |
| 仅使用内核 | [aios-kernel](src/lib.rs) 提供依赖解析、生命周期、事件、服务和资源管理。可通过 `cargo build --locked -p aios-kernel` 独立构建，无第三方运行依赖。 |

## 仓库结构

| 目录 | 职责 |
|---|---|
| [src/](src/) | 内核与运行上下文 ctx |
| [host/](host/src/) | 宿主程序与可嵌入的宿主库，共用[装配逻辑](host/src/runtime.rs) |
| [sdk/](sdk/README.md) | Rust 插件 SDK、[声明宏](sdk/macros/)和[动态库联调样例](sdk/interop/README.md) |
| [native/dylib/](native/dylib/README.md) | 进程内 Rust 动态库加载器和私有 ABI |
| [native/](native/src/lib.rs) | cdylib 加载器，两种加载器共用[卸载条件](native/shared/unload.rs) |
| [bridge/](bridge/README.md) | 可选的跨进程与跨设备通信 |
| [examples/](examples/README.md) | 按需运行的插件与装配示例 |
| [tests/](tests/) · [verification/](verification/README.md) | 接口回归、跨包集成、形式化检查与发布验收 |

根工作区统一管理内核、宿主、SDK、声明宏和示例插件。示例插件不参与默认构建。两种原生加载器保留独立的链接配置与锁文件，Bridge 可单独构建。

## 进一步阅读

- [插件注册、服务和 Hook](docs/ctx-sdk/handbook-plugins.md) · [插件并发控制](docs/ctx-sdk/channels.md) · [ctx 信封](docs/ctx-sdk/protocol.md)
- [运行中新增契约](docs/ctx-sdk/handbook-runtime.md#已运行的插件如何调用新服务) · [插件更新与卸载](docs/code-update.md) · [跨进程装配](docs/ctx-sdk/node-link.md)
- [设计准则](docs/architecture.md#项目设计准则) · [十一项准则的验收记录](docs/composability-status.md) · [可靠性与证明范围](docs/reliability.md#形式化检查及范围)
