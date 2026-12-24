# Rust 插件 SDK 快速入门

两种 Rust 构建模式统一使用 `plugin-sdk`。本页演示内置模式下共享契约的强类型调用。独立交付请看[插件构建与安装](developer.html#handbook-runtime)，接入未知服务请看[运行时发现示例](developer.html#handbook-runtime--已运行的插件如何调用新服务)。已有的 Cordis 插件通过 [Cordis 宿主](../../sdk/cordis/README.md)接入。

以下命令在 SDK 根目录执行。依赖已经缓存或随包提供时可使用 `--offline`，首次获取依赖时移除该选项。

```bash
cargo +1.98.1 run --offline --locked --manifest-path sdk/Cargo.toml --example memory
cargo +1.98.1 run --offline --locked --manifest-path sdk/consumer/Cargo.toml
cargo +1.98.1 run --offline --locked --manifest-path sdk/consumer/Cargo.toml -- --manifest
```

[memory 示例](../../sdk/examples/memory.rs)注册 provider 和调用方，输出查询结果 `1.0`。[独立调用方](../../sdk/consumer/src/request_example.rs)只依赖 `plugin-sdk`，读取一条上下文请求，通过 `lookup` 服务调用 `memory`，再返回 `requestId` 为 `r-1`、结果为 `1.0` 的应答。最后一条命令只导出插件清单，不运行请求。

## 1. 定义契约并实现服务

在共享契约包中声明接口。provider 和调用方引用同一个包，各自作为独立插件编译。下例定义主版本为 1、次版本为 0 的 `memory` 服务：

```rust
use plugin_sdk::prelude::*;

#[service(key = "memory", version = "1.0", accessor = "memory")]
pub trait Memory {
    fn search(&self, query: &str) -> Result<String>;
}
```

`#[service]` 生成 `MemoryService`、`MemoryClient` 和 `MemoryExt`。provider 实现 `Memory`，并在启动时调用 `ctx.provide::<MemoryService>(Store)` 登记实现。调用方导入 `MemoryService` 和 `MemoryExt`，通过 `ctx.memory().search(query)?` 调用服务。

服务方法需要访问其他服务时，可以在 `&self` 后声明 `ctx: &Ctx<'_, Call>` 参数。调用方仍只传业务参数，`ctx` 由宿主在调用时传入。

## 2. 选择依赖的生效范围

插件可以按以下方式声明或使用服务依赖：

| 需求 | 声明与调用方式 | 行为 |
|---|---|---|
| 整个插件依赖服务 | 在 `Manifest` 中使用 `inject::<MemoryService>(0)` | 服务可用时才启动插件；撤回后暂停，恢复后重新启动。 |
| 只查询一次 | 在处理函数中调用 `ctx.get(MemoryService)?` | 返回 `Some(client)` 或 `None`。查询不占用执行名额；未获授权或调用失败时返回错误。 |
| 仅一项功能依赖服务 | 使用 `ctx.inject::<MemoryService>(handler)` 登记局部功能 | 服务可用时启用 `handler`，撤回时清理该部分功能，恢复后重新启用。 |

使用 `ctx.get` 或 `ctx.inject` 时，可以通过 `Manifest::uses_optional` 声明访问范围，也可以由宿主在注册后通过 `builder.allow_lookup::<MemoryService>("reader")` 授权，而不必将该服务列入顶层 `inject`。

```rust
if let Some(memory) = ctx.get(MemoryService)? {
    let result = memory.search(query)?;
}
```

下例中的局部功能监听 `Indexed` 事件。该事件需要在事件契约中声明，监听插件的清单也需要包含 `observes::<Indexed>()`。记忆服务撤回后，这次局部登记和监听会一并清理；服务恢复后不需要重启父插件。调用 `fiber.dispose()?` 可永久撤销这次登记。

```rust
let fiber = ctx.inject::<MemoryService>(|local| {
    local.on_with_ctx::<Indexed>(|ctx, text| {
        let result = ctx.memory().search(text)?;
        println!("{result}");
        Ok(())
    })?;
    Ok(())
})?;
```

## 3. 隔离同名服务

`ctx.isolate` 为指定服务创建独立视图。父级和其他服务保持原有绑定，只有通过返回视图访问的目标服务使用新的隔离域。

```rust
let label = ScopeLabel::new();
{
    let mut private = ctx.isolate::<MemoryService>(Some(label));
    assert!(private.get(MemoryService)?.is_none());
    private.provide::<MemoryService>(Store)?;
}
let view = ctx.isolate::<MemoryService>(Some(label));
let result = view.memory().search(query)?;
```

传入 `None` 时，每次创建一个新标签。传入同一个标签可以在同一次装配中共享隔离视图，但不会获得跨产品作用域的访问权限。`Target::isolate` 用于宿主限制父级服务的继承关系，作用范围与插件内部的 `ctx.isolate` 不同。

## 4. 控制服务并发

本页的内置插件只提供同步方法，默认串行。若增加异步服务方法或异步监听器，省略 `scheduling` 即可由宿主根据资源和负载调整并发度。需要串行处理的异步插件在 `#[plugin(...)]` 中指定 `scheduling = Scheduling::SINGLE`。名额用尽时，受管异步调用默认等待。详见[插件并发控制](channels.md)。

运行并发示例：

```bash
cargo +1.98.1 run --offline --locked --manifest-path sdk/Cargo.toml --features wire --example channel
```

完整接口见[内置 Rust 插件接口](release-api.md)，跨进程消息格式见[跨进程服务调用](protocol.md)。

## 5. 与 Cordis 插件协作

Cordis 插件继续使用原生 `ctx`。宿主按调用场景选择路由方式：

| 场景 | 宿主接口 | 数据边界 |
|---|---|---|
| 同一 JS 环境中的异步服务 | `routeLocalServices`，传入 `inject` 和 `send` | 原始对象和异常留在 JS 中，Rust 批准每次调用。 |
| 同一 JS 环境中的独占通道 | `routeLocalServices`，传入 `grant`、`signal` 和 `release` | 执行和计数留在 JS，退出时向 Rust 归还额度。 |
| 跨进程或 Rust provider | `routeServices` | 通过契约约定的 JSON 参数和结果通信。 |

宿主在 `route.ctx` 下挂载调用方，插件按原有服务契约发起调用。路由配置见 [JS 宿主接入](../../sdk/cordis/README.md)。

在 SDK 根目录构建 Rust 端点，然后通过 Node.js 启动 Cordis 示例。两个进程通过双向管道交换消息：

```bash
cargo +1.98.1 build --offline --locked --manifest-path sdk/Cargo.toml --features wire --examples
node sdk/cordis/examples/roundtrip.mjs sdk/target/debug/examples/cordis_bridge
node sdk/cordis/examples/burst.mjs sdk/target/debug/examples/cordis_load
```

若 Cargo 输出目录已修改，将命令中的 `sdk/target` 替换为实际路径。接口约束见[兼容范围](compatibility.md)和[跨进程服务调用](protocol.md)。
