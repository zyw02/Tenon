# Kernel

一个用 Rust 实现的插件运行时。插件通过 `ctx` 注册服务、查询依赖和监听事件。宿主可以在运行中装入、替换和撤回动态库。

[开发手册](docs/ctx-sdk/handbook-plugins.md) · [离线 HTML](docs/ctx-sdk/developer.html) · [插件示例](examples/README.md) · [SDK 接口](docs/ctx-sdk/sdk.md) · [ctx 方法](docs/ctx-sdk/ctx.md) · [验证指南](verification/README.md)

## 快速开始

用动态库写一个问候服务。首次从源码构建时，先[准备运行目录](#准备运行目录)。让两个终端都能通过 PATH 找到同一份 `kernel`，再进入同一个空目录。

在第一个终端创建插件并启动开发宿主。

```sh
kernel new greeting
kernel dev greeting
```

等首次构建和加载完成，在第二个终端调用 `greeting` 服务的 `greet` 方法。

```sh
kernel call greeting greet '"Ada"' --dev
```

预期返回 `Hello, Ada!`。打开 `plugins/greeting/src/lib.rs`，改一下问候语并保存。等 `kernel dev` 重新加载后，再次调用就能看到新结果。按 Ctrl+C 停止开发宿主。

插件在 `apply` 里用 `ctx.provide` 注册服务。引入同一契约的调用方可以用 `ctx.get(GreetingService)?` 查询当前作用域内可见的服务。参见[第一个动态库插件](examples/greeting-plugin/README.md)。

独立插件仓库可用 `kernel new NAME --dir DIR` 创建项目。部署机用 `kernel export-runtime DIR` 导出的配套运行包接收制品，无需源码和编译器。见[独立构建与交付](docs/ctx-sdk/handbook-runtime.md#独立插件仓库与运行包)和[预检与条件换版](docs/ctx-sdk/handbook-runtime.md#预检并按条件换版)。

## 准备运行目录

在 64 位 GNU/Linux 上安装 Rustup 和系统链接器。仓库使用 [Rust 1.97.1](rust-toolchain.toml)。在源码根目录执行一次以下命令。

```sh
cargo fetch --locked
cargo run --locked --bin kernel -- prepare
export PATH="$PWD/target/kernel:$PATH"
kernel --help
```

新终端也要在源码根目录执行一次上面的 `export PATH`，再切换到自己的插件项目目录。

`kernel` 是底座的唯一可执行程序。直接运行 `kernel` 可启动空底座，按 Ctrl+C 停机。要在运行期间管理已安装的插件，先用 `kernel serve` 启动常驻进程，再在另一终端执行 `kernel status` 和 `kernel stop`。两个终端使用同一运行目录和 profile。

需要跨节点发现和定向调用时，仍以 `kernel serve --profile NAME` 启动。标准宿主从[对象形式的 Profile](docs/ctx-sdk/distributed-routing.md#用标准宿主按-profile-启动)配置 Bridge 内置的节点发现、双向 TLS、服务池和可选的实例绑定。本地数组配置保持兼容。见[单机多进程与虚拟机复测](verification/distributed-profile/README.md)。

## 本地验证与源码同步

验证入口需要 Bash 和 Python 3.11+。执行 `./verify build` 可在上述构建前检查源码目录和依赖边界。

开发者可按需在本地运行形式化验证。用 `./verify formal --quick` 快速核对规则和联合回归，用 `./verify formal --affected --plan` 预览当前改动涉及的检查，去掉 `--plan` 执行。完整复验仍用 `./verify formal`。

提 PR 时照常核对工作区、SDK、相关宿主和跨端行为，无需先跑形式化验证。合入前仍须完成[十一项验收](docs/composability-status.md)，底座发布遵循[验收约定](docs/architecture.md#验收约定)。

运行 `./verify test` 检查工作区和装配顺序，`./verify dylib` 验证插件热替换。运行 `./verify distributed` 在一台 Linux 机器上用正式宿主验证[跨进程发现、路由、会话亲和和独立扩缩容](verification/distributed-profile/README.md)。运行 `./verify source` 可从当前提交导出含示例与验证用例的源码包。完整验收、所需工具和离线步骤见[验证指南](verification/README.md)。

## 编写插件与动态装配

插件只依赖 `plugin-sdk`，入口为 `apply`。下面的命令在源码根目录执行，使用仓库随附的 [greeting 插件](examples/greeting-plugin/README.md)。按[动态装配示例](examples/dynamic-assembly/README.md)可在同一进程内完成换版与回退。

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
| 跨节点调用 | 宿主用 [bridge](bridge/README.md) 装配服务池，可订阅[普通插件提供的节点清单](docs/ctx-sdk/distributed-routing.md#用普通插件发现节点)。常驻与动态库 Rust 插件使用相同的 [ctx 接口](docs/ctx-sdk/distributed-routing.md)发现实例、按需等待变化并定向调用。可在[标准宿主的 Profile](docs/ctx-sdk/distributed-routing.md#用标准宿主按-profile-启动) 中配置身份和亲和能力。 |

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
