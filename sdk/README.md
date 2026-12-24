# 插件 SDK 0.4.0

<!-- repository-only -->
Rust 插件统一从 `use plugin_sdk::prelude::*;` 开始。`#[plugin]`、`#[service]`、`#[event]` 和 `ctx` 在内置、动态库两种构建模式下沿用同一套写法。独立交付时，构建工具选择 dylib 模式，作者无需导入底层 ABI 库。

[编写插件](../docs/ctx-sdk/handbook-plugins.md) · [插件并发控制](../docs/ctx-sdk/channels.md) · [按名调用新增服务](../docs/ctx-sdk/handbook-runtime.md#已运行的插件如何调用新服务) · [动态库接口范围](../docs/ctx-sdk/dylib-api.md) · [示例宿主](interop/README.md)

开发多会话插件可直接运行 [Agent Loop 与 PTC 示例](agent-loop/README.md)。

<!-- /repository-only -->
SDK 使用 plugin.json 0.2、并发声明 0.1 和 ctx 信封 0.1。含异步入口的 SDK 插件默认自适应调节并发数。服务、事件和 Hook 共享实例额度。要求单实例串行时，使用 `#[plugin(name = "memory", provide(MemoryService), scheduling = Scheduling::SINGLE)]`。

本版减少 Rust 服务调用和事件派发中的锁竞争与无效唤醒，JS 宿主按需创建取消信号。已在传输层解析信封的 Rust 宿主可以使用 ReceivedEnvelope，避免端点重复解析同一帧。直接把字节交给端点的宿主可继续使用 receive、receive_callback 和 cancel。

## Rust 插件

提供方通过 `ctx.provide::<MemoryService>(Store)?` 登记服务。调用方使用 `ctx.memory()` 直接调用，或通过 `ctx.get(MemoryService)?` 查询可选依赖。服务名来自配置或请求时，使用 `ctx.get("memory")?`。内置模式使用可移植契约、清单、消息信封、Hook 声明或按名查询时启用 `wire` 特性。

解压后在根目录运行下列命令。准备 Rust 1.98.1 和本机链接器，离线包已附带 Cargo 依赖。

~~~bash
cargo +1.98.1 run --offline --locked --manifest-path sdk/consumer/Cargo.toml
cargo +1.98.1 run --offline --locked --manifest-path sdk/consumer/Cargo.toml -- --manifest
cargo +1.98.1 test --offline --locked --manifest-path sdk/Cargo.toml --workspace --all-features
~~~

第一条命令启动两个插件，输出编号为 r-1、结果为 1.0 的应答。第二条命令仅导出消费方清单。外部项目将下列路径改为相对自身 Cargo.toml 的路径。

~~~toml
[dependencies]
plugin-sdk = { path = "../runtime/sdk", features = ["wire"] }
~~~

Cargo 从命令执行位置读取配置。外部项目离线构建时，可从解压目录通过 --manifest-path 指向项目，或在项目中配置本包的 vendor 目录。宿主与插件须引用同一份内核和契约。独立动态库的工具链与 ABI 由加载宿主另行检查。

## 多插件并发示例

Linux 下，从解压目录运行。标题提取和正文检索两个插件共用一个文档服务。它们通过 `ctx.documents().read(...)` 调用服务，底座统一限制两者的在途调用总数。

~~~bash
sample=verification/concurrency/shared-services/Cargo.toml
cargo +1.98.1 run --offline --locked --manifest-path "$sample" -- file 1000 8 --queue-ingress
cargo +1.98.1 test --offline --locked --manifest-path "$sample" --test peer_cycle -- --nocapture
~~~

第一条 Cargo 命令验证 1,000 个请求、4,000 次文件读取共享 8 个执行名额。第二条验证三个插件占满名额后相互调用时，底座能拒绝导致循环等待的子调用，并继续受理后续请求。

## DSH 插件与适配层

原版插件继续使用 `ctx.memory.search(query)`。宿主从 @plugin-sdk/cordis 导入 createHost、routeServices 或 routeLocalServices，在装配时指定哪些服务通过底座转发。可在 sdk/cordis/README.md 查阅示例。离线包包含可安装的 plugin-sdk-cordis-0.4.0.tgz 和运行示例所需的 Node 依赖。

在同一解压目录使用 Node.js 24.16 运行以下命令，无需访问 npm。运行最后两条命令时，若已设置 CARGO_TARGET_DIR，请改用该目录下的 debug/examples。

~~~bash
node --test sdk/cordis/tests/*.test.mjs
cargo +1.98.1 build --offline --locked --manifest-path sdk/Cargo.toml --all-features --examples
node sdk/cordis/examples/roundtrip.mjs sdk/target/debug/examples/cordis_bridge
node sdk/cordis/examples/burst.mjs sdk/target/debug/examples/cordis_load
~~~

跨语言示例包含双向服务调用、Rust 服务、远端 JSON 调用、同宿主逐次准入和专用通道委托。通用源码包不含完整 DSH 应用、模型、动态库加载器和生产传输服务。带有 runtime 目录的单进程联调包另附 Rust 动态库宿主。

## 在独立 JS 工程中离线安装

下面的命令从解压目录启动，创建独立示例工程。使用包内锁定版本，适用于本机没有 npm 缓存的情况。已有 DSH 工程若已安装 Cordis 4.2.1，按 sdk/cordis/README.md 的说明安装宿主包即可。

~~~bash
bundle="$PWD"
mkdir -p ../aios-cordis-example
cd ../aios-cordis-example
npm init -y
npm install --offline --install-links --ignore-scripts --no-fund --no-audit \
  "$bundle/sdk/cordis/node_modules/@standard-schema/spec" \
  "$bundle/sdk/cordis/node_modules/@deepseek-ai/cosmokit" \
  "$bundle/sdk/cordis/node_modules/@deepseek-ai/cordis" \
  "$bundle/sdk/cordis/node_modules/@deepseek-ai/cordis-plugin-timer" \
  "$bundle/plugin-sdk-cordis-0.4.0.tgz"
node --input-type=module -e "import { createHost } from '@plugin-sdk/cordis'; const host = createHost(); await host.close()"
~~~

离线安装时保留解压目录，方便在重装依赖时找到本地来源。示例不会修改全局 npm 配置。
