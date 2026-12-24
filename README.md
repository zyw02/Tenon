# AIOS Kernel

AIOS 的纯 Rust 组件运行时。它支持运行中登记组件、解析依赖、装配、替换和撤回服务，并向订阅者报告已经生效的装配变更。各版 AIOS 使用同一套接口选择各自需要的组件。

## 获取源码

[Tenon/kernel](https://git.xiling.dev/Tenon/kernel) 是私有仓库。请使用有读取权限的 Gitea 账号配置 Git 凭据。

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
| [sdk/](sdk/README.md) | 插件注册、契约声明和 ctx 接口。插件通过 `apply` 接入。 |

[智能体命令行示例](agent/examples/cli/agent.rs)、节点工具与验证程序独立构建。启动底座无需运行这些程序。

[项目设计准则](docs/architecture.md#项目设计准则) · [十一项准则的实现对照](docs/composability-status.md) · [架构方案与验收条件](docs/architecture.md)

[开发者文档（离线 HTML）](docs/ctx-sdk/developer.html) · [SDK 接口](docs/ctx-sdk/sdk.md) · [ctx 上下文](docs/ctx-sdk/ctx.md) · [插件开发与 profile 装配](docs/ctx-sdk/plugin-tutorial.md) · [动态库插件接口](docs/ctx-sdk/dylib-api.md) · [内置 Rust 插件接口](docs/ctx-sdk/release-api.md) · [JS/TS 宿主](sdk/cordis/README.md) · [Cordis 兼容范围](docs/ctx-sdk/compatibility.md) · [ctx 信封](docs/ctx-sdk/protocol.md) · [插件并发控制](docs/ctx-sdk/channels.md)

**Rust 插件统一使用 [plugin-sdk](docs/ctx-sdk/handbook-plugins.md)**。同一份 `apply` 和契约声明可内置或构建为 Rust dylib。新服务、事件和 Hook 的契约可随插件交付。[运行时发现示例](docs/ctx-sdk/handbook-runtime.md#已运行的插件如何调用新服务)演示宿主和调用方均不预编译业务契约时，如何只构建一个新插件并在线调用。装配、更新与验证见[示例宿主](sdk/interop/README.md)。

[跨进程与跨设备动态装配](bridge/README.md) · [aios-node 装配示例](bridge/examples/assembly.json) · [节点协议](docs/ctx-sdk/node-link.md) · [Rust 双向调用](bridge/examples/node.rs) · [DSH 设备端](bridge/verification/cordis-peer.mjs) · [可选外部协议适配器](bridge/compat5/README.md)

[插件并发机制](docs/concurrency-plan.md) · [Rust 原生服务](docs/ctx-sdk/native-guide.md#内置插件的并发调度) · [统一插件适配层的请求通道](docs/ctx-sdk/native-guide.md#统一插件适配层的请求通道) · [并发与资源实测](research/concurrency/README.md) · [多插件共享服务实测](research/concurrency/shared-services.md)

[AIOS Agent 契约与多生态穿刺](docs/agent-contract-and-compatibility.md) · [早期装配实验](docs/agent-composition-probe.md)

[微内核可靠性方案与失效分析](docs/reliability.md) · [形式化验证范围](docs/reliability.md#形式化检查及范围)

## 发布验收

**十一项可组合性能力必须同时具备，安全性和活性必须有可复查的证据。** 生产代码与验证工具共用 [Rust 装配规则](src/rules.rs)。[Verus](verification/kernel_proof.rs) 检查源码契约和协议证明，TLC 检查并发变更的有限状态模型。另用公开接口检查实际装配、清理和调用结果。运行方式和验证边界见[十一项准则的实现与验收](docs/composability-status.md)。

持续装配使用 `Kernel::set_target` 或 `set_target_async`。宿主提交目标后，内核根据登记和可用性变化自动启停组件。通过 `target_report` 可以查看哪些组件在等待、哪些提供者处于备用状态，以及最近的装配或回收错误。

插件可以在宿主授权的范围内独立启停子功能。内核按父子关系回收资源，按实际调用方和声明的依赖合并服务配置。具体接口见[插件自主装配](docs/architecture.md#插件自主装配)，与论文和 DSH 实现的对应关系见[Cordis 核心机制对照](docs/cordis-parity.md#核心机制对照)。

运行中的 Agent 可在同一插件 ID 下更新 Rust 动态库、独立程序或插件包。GNU/Linux 宿主可选用 [Rust 动态库加载器](docs/code-update.md#可信-rust-动态库)，让多个可信插件共享进程。只有装配选中的库才加载，旧调用结束后逐库回收并核对内存映射。默认微内核不依赖加载器。

## GitHub Actions 验证

[查看仓库中的 Rust CI 配置](.github/workflows/ci.yml)

CI 在 Linux x64 和 arm64 上配置了格式检查、Clippy、Rust 测试、两个原生配置的运行验证和动态库装卸测试。两份示例使用同一份 Rust 内核和服务接口，启动时传入类型化配置。完整示例额外编入一个服务实现并在线切换。独立的 CI 任务运行 `sh verification/prove.sh --mutations` 和 `sh verification/check.sh --mutations`，检查源码与协议证明、反例和 TLA+ 模型。`python3 verification/runtime_mutations.py` 在临时副本中分别破坏十一项能力，指定的运行时测试必须检出相应错误。Linux x64 还执行 Agent 装配、工作进程热更新和 `sh bridge/verification/check.sh --dsh` 的双进程验证。

SDK 单独执行默认配置、完整配置及外部消费方测试。Linux x64 另外运行原版 Cordis 行为、跨语言差分、JSON Schema 和离线包校验。复跑方法见 [SDK 对照基线](docs/cordis-parity.md)。

参考程序打包任务依赖双架构 Rust 检查和形式化验证。两组检查全部通过后，CI 才会构建参考程序、复测资源占用并上传对应的压缩包。

[跨包装配验收](verification/native-composition/tests/product_profiles.rs) 让标准版、增强版和精简版的参考配置在同一个内核中运行。组件以独立 Rust 包提供，宿主运行时登记并装配。测试验证正常切换期间旧调用能完成，以及增强版故障撤回、等待异步替代组件、提交和卸载期间，另两版持续提供原有服务。

## 在独立 Rust 项目中使用

通过 Git 引用私有仓库时，可设置 `CARGO_NET_GIT_FETCH_WITH_CLI=true`，让 Cargo 使用已配置的 Git 凭据。下列示例固定到同一份代码，应用项目应提交 `Cargo.lock`。

**插件开发**　使用 `plugin-sdk` 编译和测试插件。需要交付动态库时，按[插件构建与安装](docs/ctx-sdk/handbook-runtime.md#5-构建插件)使用配套的宿主与 SDK。

```toml
[dependencies]
plugin-sdk = { git = "https://git.xiling.dev/Tenon/kernel.git", rev = "7bd72a23ab5e664b866028353be75f2b3e9a0c8a", features = ["wire"] }
```

**嵌入底座**　自定义宿主直接使用内核时，在 `Cargo.toml` 中指定 `aios-kernel`。

```toml
[dependencies]
aios-kernel = { git = "https://git.xiling.dev/Tenon/kernel.git", rev = "7bd72a23ab5e664b866028353be75f2b3e9a0c8a" }
```

宿主用 `KernelBuilder` 创建内核，用 `ComponentBatch` 注册 Rust 组件，再按作用域提交装配目标。可参考[宿主、服务接口包及两个组件包](verification/native-composition)。[独立项目验证脚本](verification/check_git_consumer.py)从 Git 拉取指定提交，核对锁文件中的内核版本，并测试跨包切换与资源回收。

## 在 Linux 设备复测

成功的 CI 运行提供 `aios-reference-x86_64` 和 `aios-reference-aarch64` 下载，保留 14 天。每个压缩包包含三份静态链接的参考程序、源码提交号、文件校验值和 Linux 复测脚本。解压到独立目录后运行相应程序。

```sh
sha256sum --check SHA256SUMS
./compact
./standard
./enhanced
python3 profile_sample.py --reference-profiles .
```

CI 对解压后的同一批文件运行上述资源测试。精简参考程序的文件大小和启动到就绪期间的峰值 RSS 必须各低于 10 MB，每项的上限为 10,000,000 字节。目标设备复测需要 Python 3 及可读取进程内存的 Linux `/proc`。实际产品仍需用自己的组件和设备验收。

## 运行时装配

参考宿主读取 UTF-8 配置。文件中的 `source` 选择报告组件的数据来源，`text` 是该来源的启动配置。精简版支持 `primary`，标准版增加 `expanded`，增强版再增加异步启动的 `recovered`。以下命令在同一进程中切换标准版的数据来源。

```sh
printf 'source=primary\ntext=local report\n' > initial.conf
printf 'source=expanded\ntext=expanded report\n' > updated.conf
printf 'apply updated.conf\nread\nquit\n' | ./standard --config initial.conf --interactive
```

`apply` 先校验配置和装配计划，再准备并发布候选。配置无误且内容发生变化才推进修订。失败时可以用 `read` 继续读取当前服务。省略 `--interactive` 时，程序装配并读取一次后退出。
