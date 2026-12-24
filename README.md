# AIOS Kernel

本仓库提供 Rust 插件运行时、插件 SDK、动态库加载器和可选的跨进程通信组件。启动底座只需运行一个 `plugin-host` 进程。插件通过 `apply` 注册服务、事件和 Hook，底座根据依赖关系装配、替换和卸载插件。

## 获取源码

[Tenon/kernel](https://git.xiling.dev/Tenon/kernel) 可直接克隆。构建宿主和 SDK 无需其他仓库。

```sh
git clone https://git.xiling.dev/Tenon/kernel.git
cd kernel
```

## 启动底座

底座进程 `plugin-host` 的入口是 [host/src/main.rs](host/src/main.rs)。在 GNU/Linux 上，从仓库根目录启动空底座。

```sh
cargo +1.98.1 run --locked --manifest-path host/Cargo.toml
```

进程在前台常驻，按 Ctrl+C 退出。无参数启动时不读取插件目录，不需要模型、网关或 Agent Loop。使用 profile 装配动态库和在线管理插件的方法见[底座进程入口](docs/ctx-sdk/handbook-host.md#底座进程入口)。

`cargo run` 会设置动态库搜索路径。若直接运行本机调试构建的 `plugin-host`，请同时指定配套的 `libplugin_abi.so` 和 Rust 标准库所在目录。

```sh
bin="${CARGO_TARGET_DIR:-host/target}/debug"
LD_LIBRARY_PATH="$bin:$(rustc +1.98.1 --print target-libdir)" "$bin/plugin-host"
```

| 源码 | 职责 |
|---|---|
| [host/src/main.rs](host/src/main.rs) | 启动底座进程。常驻模式和交互控制台共用该入口。 |
| [host/src/process.rs](host/src/process.rs) | 处理启动参数、运行环境与停止信号。 |
| [host/src/runtime.rs](host/src/runtime.rs) | 按 profile 装配插件，管理加载、替换、撤回和退出清理。 |
| [src/lib.rs](src/lib.rs) | 可嵌入应用的底座核心库。 |
| [native/dylib/](native/dylib/README.md) | 动态库加载器 `plugin-dylib-host`。它是宿主进程内的 Rust 库，无需单独启动。 |
| [sdk/](sdk/README.md) | 插件注册、契约声明和 ctx 接口。插件通过 `apply` 接入。 |

### 插件接入边界

`plugin-host` 通过 [动态库加载器](native/dylib/src/services.rs) 校验制品并加载插件。加载器按 SDK 和 ABI 约定处理插件声明、调用和资源回收。插件的业务契约由插件提供。Agent Loop、工具目录、会话管理等应用逻辑由上层实现。

已获授权的插件可以在运行时引入新契约。向宿主接入此前未知的服务时，只需构建相应的插件。随意编译的 `.so` 未必满足 ABI、入口和生命周期要求。详见[插件更新与卸载](docs/code-update.md)。

[项目设计准则](docs/architecture.md#项目设计准则) · [十一项准则的实现对照](docs/composability-status.md) · [架构方案与验收条件](docs/architecture.md)

[开发者文档（离线 HTML）](docs/ctx-sdk/developer.html) · [SDK 接口](docs/ctx-sdk/sdk.md) · [ctx 上下文](docs/ctx-sdk/ctx.md) · [插件开发与 profile 装配](docs/ctx-sdk/plugin-tutorial.md) · [动态库插件接口](docs/ctx-sdk/dylib-api.md) · [内置 Rust 插件接口](docs/ctx-sdk/release-api.md) · [JS/TS 宿主](sdk/cordis/README.md) · [Cordis 兼容范围](docs/ctx-sdk/compatibility.md) · [ctx 信封](docs/ctx-sdk/protocol.md) · [插件并发控制](docs/ctx-sdk/channels.md)

**Rust 插件统一使用 [plugin-sdk](docs/ctx-sdk/handbook-plugins.md)**。同一份 `apply` 和契约声明可内置或构建为 Rust dylib。新服务、事件和 Hook 的契约可随插件交付。[运行时发现示例](docs/ctx-sdk/handbook-runtime.md#已运行的插件如何调用新服务)演示宿主和调用方均不预编译业务契约时，如何只构建一个新插件并在线调用。装配、更新与验证见[示例宿主](sdk/interop/README.md)。

[跨进程与跨设备动态装配](bridge/README.md) · [aios-node 装配示例](bridge/examples/assembly.json) · [节点协议](docs/ctx-sdk/node-link.md) · [Rust 双向调用](bridge/examples/node.rs) · [DSH 设备端](bridge/verification/cordis-peer.mjs) · [可选外部协议适配器](bridge/compat5/README.md)

[插件并发机制](docs/concurrency-plan.md) · [Rust 原生服务](docs/ctx-sdk/native-guide.md#内置插件的并发调度) · [统一插件适配层的请求通道](docs/ctx-sdk/native-guide.md#统一插件适配层的请求通道)

[微内核可靠性方案与失效分析](docs/reliability.md) · [形式化验证范围](docs/reliability.md#形式化检查及范围)

## 发布验收

**十一项可组合性能力必须同时具备，安全性和活性必须有可复查的证据。** 生产代码与验证工具共用 [Rust 装配规则](src/rules.rs)。[Verus](verification/kernel_proof.rs) 检查源码契约和协议证明，TLC 检查并发变更的有限状态模型。另用公开接口检查实际装配、清理和调用结果。运行方式和验证边界见[十一项准则的实现与验收](docs/composability-status.md)。

持续装配使用 `Kernel::set_target` 或 `set_target_async`。宿主提交目标后，内核根据登记和可用性变化自动启停组件。通过 `target_report` 可以查看哪些组件在等待、哪些提供者处于备用状态，以及最近的装配或回收错误。

插件可以在宿主授权的范围内独立启停子功能。内核按父子关系回收资源，按实际调用方和声明的依赖合并服务配置。具体接口见[插件自主装配](docs/architecture.md#插件自主装配)，与论文和 DSH 实现的对应关系见[Cordis 核心机制对照](docs/cordis-parity.md#核心机制对照)。

## 本地检查

`verification/check_layout.py` 检查底座启动入口和依赖边界。SDK 与宿主的基础检查可以在公开仓库内独立运行。

```sh
python3 verification/check_layout.py
cargo +1.98.1 test --locked --all-features --all-targets
cargo +1.98.1 test --locked --manifest-path sdk/Cargo.toml --workspace --all-features
cargo +1.98.1 test --locked --manifest-path verification/native-composition/Cargo.toml --workspace --all-features
cargo +1.98.1 run --locked --example assembly_order -- --check
```

[跨包装配验收](verification/native-composition/tests/product_profiles.rs)覆盖不同配置下的服务切换、依赖恢复和资源回收。更多检查见 [CI 配置](.github/workflows/ci.yml)和[动态库联调](sdk/interop/README.md)。

## 在独立 Rust 项目中使用

下列示例固定到同一份底座源码。独立项目应提交 `Cargo.lock`，并确保动态库与宿主使用配套的 SDK 和工具链。

**插件开发**　使用 `plugin-sdk` 编译和测试插件。需要交付动态库时，按[插件构建与安装](docs/ctx-sdk/handbook-runtime.md#5-构建插件)使用配套的宿主与 SDK。

```toml
[dependencies]
plugin-sdk = { git = "https://git.xiling.dev/Tenon/kernel.git", rev = "625a86de4ce467bbb8664e2236a64feb58e65343", features = ["wire"] }
```

**嵌入底座**　自定义宿主直接使用内核时，在 `Cargo.toml` 中指定 `aios-kernel`。

```toml
[dependencies]
aios-kernel = { git = "https://git.xiling.dev/Tenon/kernel.git", rev = "625a86de4ce467bbb8664e2236a64feb58e65343" }
```

宿主用 `KernelBuilder` 创建内核，用 `ComponentBatch` 注册 Rust 组件，再按作用域提交装配目标。可参考[宿主、服务接口包及两个组件包](verification/native-composition)。[独立项目验证脚本](verification/check_git_consumer.py)从 Git 拉取指定提交，核对锁文件中的内核版本，并测试跨包切换与资源回收。
