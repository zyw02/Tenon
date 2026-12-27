# Kernel

一个用 Rust 实现的插件运行时。插件声明自己提供和依赖的服务，底座依据 profile 装配插件。运行中可以加入新的服务、事件和 Hook，也可以替换已经上线的实现。

[开发手册](docs/ctx-sdk/handbook-plugins.md) · [离线 HTML](docs/ctx-sdk/developer.html) · [插件示例](examples/README.md) · [SDK 接口](docs/ctx-sdk/sdk.md) · [ctx 方法](docs/ctx-sdk/ctx.md) · [验证指南](verification/README.md)

## 快速开始

在 64 位 GNU/Linux 上安装 Rustup 和系统链接器。仓库使用 [Rust 1.98.1](rust-toolchain.toml)。在源码根目录执行一次以下命令。

```sh
cargo fetch --locked
cargo run --locked --bin kernel -- prepare
export PATH="$PWD/target/kernel:$PATH"
kernel --help
```

`kernel` 是底座的唯一可执行程序。直接运行 `kernel` 可启动空底座，按 Ctrl+C 停机。要在运行期间管理插件，先用 `kernel serve` 启动常驻进程，再在另一终端执行 `kernel status` 和 `kernel stop`。两个终端使用同一运行目录和 profile。

## 本地验证与源码同步

验证入口需要 Bash 和 Python 3.11+。执行 `./verify build` 可在上述构建前检查源码目录和依赖边界。

开发中先跑相关测试，随时可以提交 PR。用 `./verify pr` 检查核心规则、调度约束和十一项联合回归。用 `./verify merge --plan` 查看这次合并还需要哪些检查，在已包含最新基线的干净提交上执行 `./verify merge`。完整形式化复验仍用 `./verify formal`。

运行 `./verify test` 检查工作区和装配顺序，`./verify dylib` 验证插件热替换。运行 `./verify source` 可从当前提交导出含示例与验证用例的源码包。完整验收、所需工具和离线步骤见[验证指南](verification/README.md)。

## 编写插件与动态装配

插件只依赖 `plugin-sdk`，入口为 `apply`。使用 [greeting 插件](examples/greeting-plugin/README.md)练习服务注册与调用，再按[动态装配示例](examples/dynamic-assembly/README.md)在同一进程内完成换版与回退。

| 操作 | 命令 |
|---|---|
| 准备插件 | `kernel build greeting-v1 --src examples/greeting-plugin/src/lib.rs` |
| 导入运行配置 | `kernel profile demo --file examples/dynamic-assembly/profile.json` |
| 安装审核通过的版本 | `kernel install greeting-v1 --profile demo --sha256 "$APPROVED_SHA256"` |
| 启动指定组合 | `kernel serve --profile demo` |
| 在线装入 | `kernel load greeting-v1 --profile demo` |
| 调用服务 | `kernel call greeting greet '"Ada"' --profile demo` |
| 撤下服务提供方 | `kernel remove greeting --profile demo` |
| 停止底座 | `kernel stop --profile demo` |

[独立交付插件](docs/ctx-sdk/handbook-runtime.md#不同单位独立构建)时，两端使用 `kernel sdk-id` 比对兼容标识。每个版本只交付 `<构建名>.so` 和 `plugin.json`。安装摘要取自独立审核记录。动态库与底座同进程运行，只能加载满足[信任与 ABI 要求](native/dylib/README.md)的插件。

## 运行方式

| 使用方式 | 接入点 |
|---|---|
| 独立运行 | [kernel](host/src/main.rs) 负责进程启动、控制台和退出信号，支持[按 profile 启动](docs/ctx-sdk/handbook-host.md#使用-profile-启动)。 |
| 嵌入现有应用 | [plugin_host::Host](host/src/lib.rs) 在应用提供的 Tokio 运行时中装配插件，使用与命令行相同的加载和清理逻辑。见[嵌入示例](docs/ctx-sdk/handbook-host.md#在应用中嵌入宿主)。 |
| 仅嵌入内核 | 使用 `cargo build --locked -p kernel --lib` 单独构建内核库。应用通过 [kernel::KernelBuilder](docs/ctx-sdk/native-guide.md#1-内置组件) 注册和装配组件。 |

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
