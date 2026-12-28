# 动态库构建与接口边界

Rust 插件统一使用 `plugin-sdk`。`kernel build` 生成一个交付目录，包含 `.so` 和 `plugin.json`。底层 ABI 由构建工具和装载器管理。本页优先展示 `kernel build` 和 `kernel dev` 支持的动态库简写。若同一份源码还要用于[内置构建](release-api.md)，请使用两端共有的完整声明和接口。

| 查阅内容 | 入口 |
|---|---|
| 部署流程与 profile 字段 | [构建与安装插件](handbook-runtime.md#6-配置并安装插件) |
| 清单生成及制品格式 | [构建插件](handbook-runtime.md#5-构建插件) |
| 运行预算和副本授权 | [插件并发控制](channels.md) |
| 按需使用服务、子插件和资源回收 | [局部挂载与清理](#局部挂载与清理) |
| 跨进程服务调用、超时与重试 | [跨进程服务调用与错误处理](protocol.md) |

## 1. 插件入口与声明

`use plugin_sdk::prelude::*;` 导入常用宏和上下文类型。用 `#[plugin]` 标注 `fn apply(ctx: _)`。启动时需要等待服务结果，可以写 `async fn apply(ctx: _)`。完整签名为 `pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult`，其中 `StartResult` 等价于 `Result<()>`，错误类型为 `String`。

`ctx.get` 由 SDK 的 `Get` 扩展 trait 提供。使用 `prelude::*` 时可直接调用。按需导入时加上 `use plugin_sdk::Get;`。例如，`ctx.get(MemoryService)?` 返回可选的强类型客户端，`ctx.get("memory")?` 按服务名查找可选的动态客户端。两种查询都遵守作用域和授权规则。

| 阶段 | 插件可以执行的操作 |
|---|---|
| `Setup` 启动 | 读取配置、调用已装配的服务、提供服务、登记监听和清理操作。异步装配完成前，新实例不接收外部请求。 |
| `Call` 运行 | 调用服务、发布事件、触发 Hook、挂载子插件、调整局部配置、查询请求状态和管理子任务。 |
| `Cleanup` 清理 | 用 `ctx.defer` 登记退出回调。可以查询原实例绑定的依赖，需要等待服务返回时传入异步回调。 |

### 动态库简写

先写操作，再传服务或事件契约。下面把[可热加载的问候插件](handbook-runtime.md#本地开发与热加载)的两个回调拆成函数。第一个请求到达时记一次日志，每次问候前用异步 Hook 整理名字。

```rust
use plugin_sdk::prelude::*;

#[event("greet/request", payload = String)]
pub struct Request;

#[event("greet/format", dispatch = "serial", payload = String, result = String)]
pub struct Format;

#[service("greeter")]
pub trait Greeter {
    async fn greet(&self, ctx: &Ctx<'_, Call>, name: String) -> Result<String>;
}

#[config]
struct Config {
    prefix: Option<String>,
}

#[plugin]
mod greeter {
    use super::*;
    struct Greeting(String);

    fn apply(ctx: _, config: Config) {
        let prefix = config.prefix.unwrap_or_else(|| "Hello".into());
        ctx.provide(GreeterService, Greeting(prefix))?;
        ctx.once(Request, log_first)?;
        ctx.on(Format, normalize)?;
    }

    fn log_first(ctx: &Ctx<'_, Call>, name: &String) -> StartResult {
        ctx.logger("greeter").info(format!("First request from {name}"));
        Ok(())
    }

    async fn normalize(name: &String) -> Result<Option<String>> {
        Ok(Some(name.trim().to_owned()))
    }

    impl Greeter for Greeting {
        async fn greet(&self, ctx: &Ctx<'_, Call>, name: String) -> Result<String> {
            ctx.emit(Request, name)?;
            let name = ctx.serial(Format, name).await?.unwrap_or(name);
            Ok(format!("{}, {name}!", self.0))
        }
    }
}
```

- 服务键和事件主题写在第一个字符串里，改动 Rust 类型名不会改变它们。两种契约的默认版本都是 `"1.0"`。需要其他版本时显式指定，例如 `#[service("greeter", version = "2.0")]`。事件默认使用 `dispatch = "emit"` 和 `payload = ()`。
- `kernel build NAME` 和 `kernel dev NAME` 使用 NAME 作为默认插件 ID。若同一插件有多个构建名，请显式指定稳定的 `name`。
- `ctx: _` 由宏补全为启动上下文。配置参数可省略。省略返回类型时，入口可以用带分号的语句、`for`、`while` 或没有 `else` 的 `if` 结尾，宏会补上 `Ok(())`。在普通代码块、`#[cfg]` 代码块或 `if/else` 的各分支中也可以这样写。其他尾表达式须返回 `StartResult`，其中的错误会交给宿主处理。
- 宏从入口上下文直接调用的 `provide(S, value)` 推导公开服务，从 `on`、`once` 等推导监听。根据事件的分发模式区分通知和 Hook。显式阶段保留，重复使用同一契约只生成一条对应方向的声明。隔离视图或子插件中的私有提供不会变成公开导出。
- 交换两个独立的 `ctx.provide` 调用不会改变推导出的服务清单。代码仍按书写顺序执行，手写声明保留原来的顺序。

### 拆出回调与辅助函数

`ctx.on` 和 `ctx.once` 可以直接接收函数路径。若把 `normalize` 移到同级的 `handlers.rs`，在插件文件顶层声明 `mod handlers;`，让该函数对父模块可见，然后在入口写 `ctx.on(Format, handlers::normalize)?`。登记位置仍在 `#[plugin]` 内，SDK 会根据事件契约和函数签名处理参数和异步返回值，无需再写 `hooks(Format)`。

**函数体内能否用简写，取决于它是否在宏的范围内。** 上例中 `#[plugin]` 标注整个内联模块，因此 `greet` 里的 `ctx.emit(Request, name)?` 也能推导出发布声明。若把这个方法移到模块外或另一个文件，请用 `ctx.emit::<Request>(&name)?` 并在入口加上 `#[plugin(emits(Request))]`。只把函数名传给 `ctx.on` 不会给该函数额外的发布权限。

- 模块内的非泛型辅助函数和方法可以直接接收 `Ctx`、`&Ctx` 或 `&mut Ctx`。可使用预导入的 `Ctx` 或完整路径 `plugin_sdk::Ctx`。若业务代码也有 `Ctx`，在模块内写 `use plugin_sdk::prelude::Ctx as CallCtx`，让宏识别 `&CallCtx`。只写 `use super::Ctx` 时，宏看不到类型来源。
- 局部 `use`、类型别名和 `#[cfg]` 条件会保留。按条件切换上下文时，把声明和调用放在同一 `#[cfg(...)]` 块内，或使用不同的变量名。辅助函数中的公开服务、动态别名、`cfg_attr` 和其他宏生成的调用请显式声明。
- 闭包也可以直接返回 `async move { … }`。异步监听器、异步 Hook 续体、局部挂载和清理回调会自动装箱。已有的显式声明和 `Box::pin` 写法仍可使用。宿主在启动前检查产物中的声明。

### 读取配置

把 `#[config]` 标在配置结构体上，再将它作为 `apply` 的第二个参数。SDK 会用 `ctx.config_as::<T>()?` 读取配置。若希望拼错字段名时尽早报错，可以用 `#[config(deny_unknown_fields)]`。字段上的 `#[serde(default)]` 等选项照常生效。

```rust
use plugin_sdk::prelude::*;

#[config(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    enabled: bool,
}

#[plugin]
fn apply(ctx: _, config: Config) {
    if config.enabled {
        eprintln!("plugin enabled");
        ctx.defer(|| {
            eprintln!("plugin stopped");
            Ok(())
        });
    }
}
```

没有配置且没有旧版默认文本时，入口按 `{}` 反序列化。显式传入的 `null`、空字符串、`"123"` 和数字 `123` 各自保留原类型。配置与类型不匹配时，本次启动失败。结构体配置直接传 JSON 对象，不要再把对象编码成字符串。

`#[config]` 已使用 SDK 的 Serde 派生反序列化。已有的 `#[derive(plugin_sdk::serde::Deserialize)]` 和 `#[serde(crate = "plugin_sdk::serde")]` 组合仍可使用，两种写法选一种即可。已有文本插件可用 `ctx.config()` 或 `ctx.config_text()` 读取去掉引号的字符串。

### 直接绑定实现

`#[service("greeting")] impl Greeting` 生成 `GreetingService`、`GreetingClient` 和 `GreetingExt`。同一类型选择一个不带泛型的固有 `impl` 块。公开实例方法使用 `&self`，可在其后接收由宿主传入的 `&Ctx<'_, Call>`。方法可以同步或异步，可以返回 `Result<T>`、普通值 `T` 或省略返回值。后两种对应 `Result<T>` 和 `Result<()>`。方法名映射、版本、别名和调用方式沿用原有服务契约。

动态库的 `#[plugin]` 入口可直接写 `ctx.provide(Greeting { prefix: "你好" })?`。局部变量由结构体字面量初始化或有明确的类型标注时，也可写 `ctx.provide(value)?`。工厂函数返回值可先写 `let value: Greeting = make_greeting();`。若宏无法从当前作用域确定类型，使用 `ctx.provide(GreetingService, value)?`。仅传入契约路径 `ctx.provide(GreetingService)?` 仍表示预留服务。

使用 `plugin_sdk::prelude::*` 或显式导入 `plugin_sdk::Result`。动态库接口使用可编解码的数据。异步实现可以写 `&str` 或 `&[T]`，生成的契约和调用端分别使用 `String` 和 `Vec<T>`。异步参数和返回值由调用持有，可包含嵌套的元组、集合和可选值。内置插件的本地方法可以接收 `Arc<dyn Fn(u32) -> u32 + Send + Sync>` 或共享对象。跨动态库时不能通过 JSON 传递闭包或保留对象身份，需把可调用的能力定义为服务或事件。原有共享 `trait` 适用于多方共同维护的接口，装配时仍需保持服务键、版本、方法和签名一致。

### 常用写法

以下写法用于动态库 `#[plugin]` 标注的入口或内联模块。宏也能识别子插件的上下文和 `isolate`、`extend`、`filter`、`intercept` 返回的视图。`on`、`once`、`plugin`、`inject` 和 `defer` 都可以接收闭包或函数路径。已有的泛型调用和函数指针可以继续使用后文列出的完整接口。

首参可以是契约名、导入的别名或路径，例如 `Ping` 或 `events::Ping`。`inject` 用列表表示依赖，列表中的服务全部就绪后才挂载。事件的载荷由 SDK 借用，调用后仍能使用原值。`publish` 向历史写入一条消息时会取得载荷的所有权。

| 需要做的事 | 写法 |
|---|---|
| 忽略数据、接收数据、同时接收上下文 | `ctx.on(Ping, \|\| Ok(()))?`、`ctx.on(Ping, \|id\| …)?`、`ctx.on(Ping, \|ctx, id\| …)?` |
| 只监听一次并排到前面 | `ctx.once(Ping, handler, true)?`。也可传 `EventOptions`，其中 `once: false` 不会取消单次限制。 |
| 发送通知 | `ctx.emit(Ping, id)?`。载荷为 `()` 时可写 `ctx.emit(Ready)?`。 |
| 等待监听器，或取第一个有效结果 | `ctx.parallel(Refresh, data).await?`、`ctx.bail(Before, data)?`、`ctx.serial(Recall, query).await?` |
| 挂载带配置的子插件 | `ctx.plugin(start, value)?` 或 `ctx.plugin(\|child, cfg\| …, value)?` |
| 随依赖启停并传配置 | `ctx.inject([A, B], start, value)?` 或 `ctx.inject([A, B], \|mut child, cfg\| async move { … }, value)?` |
| 服务登记 | `ctx.provide(value)?` 可从标注的实现推导契约，`ctx.provide(S, value)?` 直接提供，`ctx.provide(S)?` 预留，`ctx.provide(S, value, check)?` 设置就绪检查。后两种返回 `Provision<S>`。 |
| 隔离或替换服务 | `ctx.isolate(S)` 创建独立范围，`ctx.isolate(S, label)` 复用标签，`ctx.set(S, value)?` 替换自己的实现。 |
| 注册异步资源与清理 | `ctx.effect(\|\| async { Ok(\|\| async { Ok(()) }) }).await?`，可在回调后传标签。仅登记退出动作可写 `ctx.defer(\|\| async { Ok(()) })`。 |
| 等待异步 Hook | `ctx.waterfall(Wrap, id, \|\| async { … }).await?`，契约仍需 `asynchronous = true`。 |

退出时用 `ctx.defer(stop)` 登记清理，`stop` 可以是 `fn stop() -> StartResult` 或 `async fn stop() -> StartResult`。需要上下文时，同步函数接收 `&Ctx<'_, Cleanup>`，异步函数接收 `Ctx<'_, Cleanup>`。也能直接写 `ctx.defer(|ctx| { ctx.logger("shutdown").info("done"); Ok(()) })`。

有初值时直接 `ctx.provide(S, value)?`，成功后由宿主管理撤销。若需要提前撤回，单实例的公开服务可用 `ctx.provide_with_handle::<S>(value)?`。预留时保存 `let slot = ctx.provide(S)?`，等挂载完成后再用 `slot.set(value).await?`。同一次 `apply` 中预留后立即 `set` 会失败。

入口宏看不到 `assert!`、`format!` 等其他宏的参数。使用简写时，先调用方法，再把结果传给其他宏。例如，测试同一作用域能否拒绝重复登记时，先写 `let duplicate = private.provide(S, another_value);`，再写 `assert!(duplicate.is_err());`。宏外可继续使用 `ctx.on::<Ping>(handler)`、`ctx.provide::<S>(value)` 等完整形式。

如果父模块恰好有一个也叫 `Ctx` 的业务类型，请在插件模块中显式写 `use super::Ctx;` 或给它起别名。仅写 `use super::*;` 时，入口宏可能把它当作 SDK 的上下文。

`ctx.get(S)?` 是 `Get` 的方法，在入口宏之外也能用。旧模块可导入 `use plugin_sdk::compat::Get;` 保留 `ctx.get::<S>()?`。同一模块需要两种写法时，保留 `prelude::*`，旧调用可写 `plugin_sdk::compat::Get::get::<S>(ctx)?`。

可重复触发的异步监听器需要为每次调用保留独立的捕获值。例如，把上面的 `Format` 监听器换成以下写法，每次进入异步块之前先复制一份日志标签。`Request` 使用同步的 `emit`，它的监听器直接返回 `Ok(())`。

```rust
let label = "greeter".to_owned();
ctx.on(Format, move |name| {
    let label = label.clone();
    async move {
        eprintln!("{label}: {name}");
        Ok(Some(name.trim().to_owned()))
    }
})?;
```

| `#[plugin(...)]` 参数 | 约束与作用 |
|---|---|
| `name = "id"` | 覆盖默认插件 ID，须与 profile 的 `id` 一致。 |
| `provide(S1, S2)` | 在入口直接调用 `ctx.provide` 时可省略。如果提供代码在其他文件或辅助函数中，显式列出导出的服务。 |
| `inject(S1, S2)` | 声明必需依赖。没有可用实现时插件等待，不调用入口；撤回依赖后重新装配受影响分支。 |
| `optional(S1, S2)` | 显式保留可选绑定。默认可发现的增量服务可省略。 |
| `provide_named(S, "a")`、`inject_named(S, "a")`、`optional_named(S, "a")` | 分别声明具名提供、必需依赖和可选依赖。`"a"` 是实现名，服务键仍由 `S` 定义。 |
| `uses_group(S, "steps")` | 声明有序服务组。宿主从 profile 读取成员及次序。对组的访问权限不自动授予各成员的独立调用权限。 |
| `emits(E1, E2)` | 声明允许发布、询问或触发的事件契约。 |
| `observes(E1, E2)` | 声明允许监听的事件契约。纯监听插件不需要导出服务。 |
| `hooks(E1, E2)`、`hook_phase(E, "before")` | 声明 Hook，后者额外约束阶段，可为不同 Hook 重复声明。物理触发位置由业务调用方负责。 |
| `scheduling = Scheduling { … }` | 可选。动态库服务和异步监听默认自适应。显式使用 `Scheduling::SINGLE` 可限制单实例一次处理一项。 |

### 服务什么时候需要声明

| 你希望插件怎么运行 | 在动态库里怎么写 |
|---|---|
| 有服务就调用，没有就走自己的逻辑 | `if let Some(memory) = ctx.get(MemoryService)? { … }` |
| 有服务时才启用某一项功能，服务撤下时清理它 | `ctx.inject([MemoryService], \|child\| { … })?` |
| 入口必须等服务可用后才能执行 | `#[plugin(inject(MemoryService))]` |

前两种写法适用于[当前作用域内允许发现的服务](handbook-runtime.md#按需查询服务)，无需再写 `optional(MemoryService)`。宿主在装配时检查契约和版本。第三种写法让整个插件等待。下面的插件要先读取项目信息才能提供 `SummaryService`，因此在入口声明 `inject`。`MemoryExt` 和 `MemoryService` 来自共享的记忆契约。

```rust
#[plugin(name = "summary", inject(MemoryService))]
async fn apply(ctx: _) {
    let project = ctx.memory().search("project".to_owned()).await?;
    ctx.provide(SummaryService, Cached(project))
}
```

依赖缺失时，宿主等待依赖就绪后再调用入口。初始化失败、超时或取消时，宿主放弃候选实例并清理已登记的资源。更新失败后，原有版本继续处理请求。异步入口应使用宿主支持的异步接口，避免在共享线程上阻塞。

## 2. 服务契约与调用

用 `#[service("catalog")]` 定义服务键为 `catalog`、版本为 `1.0` 的契约，等价于 `#[service(key = "catalog", version = "1.0")]`。下面的服务包含异步查询和同步读取两个方法，公开的方法名采用驼峰形式。

```rust
use plugin_sdk::prelude::*;

#[service("catalog", rename_all = "camelCase")]
pub trait Catalog {
    async fn get_label(&self, id: u64) -> Result<String>;
    fn revision(&self) -> Result<u64>;
}
```

- 服务宏生成标记类型 `CatalogService`、借用客户端 `CatalogClient` 和访问器 trait `CatalogExt`。调用方导入 `CatalogExt` 后可写 `ctx.catalog().get_label(id).await?`。
- 动态库构建自动生成编解码代码。若同一份契约还要用于内置模式下的跨边界通信，请保留 `wire` 标记。动态库代理统一异步调用。即使 `revision` 由提供方同步实现，调用方也写 `ctx.catalog().revision().await?`。参数和返回值须能由 Serde 编解码。方法声明可包含 `ctx: &Ctx<'_, Call>`，调用方无需传入该参数。
- 服务契约以键和版本标识。`accessor = "name"` 只改变 Rust 访问器；`rename_all = "camelCase"` 或方法上的 `#[method(name = "...")]` 改变公开方法名，不改变 Rust 方法名。同 ID 在线换版还须满足宿主对整份声明的兼容检查。

| 接口 | 阶段、返回与注意事项 |
|---|---|
| `ctx.config_text() -> String` | `Setup`。两种构建模式共用。动态库读取 profile 的文本配置，内置模式读取宿主提供的 `String`，未设置时返回空字符串。 |
| `ctx.config_as::<C>()?` | `Setup`。按指定类型读取 JSON 配置，保留字符串、数字和 `null` 的区别。内置 SDK 需启用 `wire`。 |
| `ctx.config_snapshot::<C>()` | `Setup`、`Call`、`Cleanup`。读取当前实例的配置快照。局部挂载使用 `PluginConfig<C>` 解析后的值。 |
| `ctx.config() -> &str` | 动态库的 `Setup` 提供原始文本。调用和清理阶段可用 `ctx.config::<C>()` 读取类型化配置。 |
| `ctx.provide::<S>(implementation) -> StartResult` | `Setup`。入口根上下文的直接提供可自动推导。私有实现在 `isolate` 返回的视图中登记。重复登记会返回错误。 |
| `ctx.<accessor>() -> S::Client<'_>` | `Setup`、`Call`、`Cleanup`。按声明生成借用客户端，如 `ctx.memory()`。不要把它缓存到下次调用中。 |
| `ctx.get(S) -> Result<Option<S::Client<'_>>>` | `Setup`、`Call`、`Cleanup`。`Ok(None)` 表示没有可用绑定。声明或上下文错误返回 `Err`。 |
| `ctx.provide_named::<S>("a", value)`、`ctx.get_named::<S>("a")`、`ctx.get_group::<S>("steps")` | 启动时注册具名服务。启动、调用和清理时均可查询已绑定的具名服务或有序服务组。 |
| `ctx.provide_factory::<S>(None, factory)` | 在 `Setup` 中登记服务工厂。底座将当前副本编号交给工厂，插件返回这一份服务对象。具名服务使用 `Some("a")`。 |
| `ctx.reserve_service::<S>()`、`ctx.provide_with_handle::<S>(value)`、`ctx.provide_checked::<S>(value, check)`、`ctx.provide_named_with_handle::<S>(name, value)` | 在 `Setup` 中取得 `Provision<S>`。可预留服务、立即提供、按条件提供或登记具名服务。 |
| `ctx.component() -> &'static str` | `Call`。当前实现或监听所属的插件 ID。 |
| `ctx.scope() -> Option<&str>` | `Call`。当前调用所属作用域。 |

完整示例见[服务提供方](../../sdk/interop/tutorial/directory.rs)、[调用方](../../sdk/interop/unit-a/src/lib.rs)和[共享契约](../../sdk/interop/contracts/src/lib.rs)。

### 跨实例调用与身份

标准宿主按 [Profile](distributed-routing.md#用标准宿主按-profile-启动) 装配具名服务池。以下接口仅在 `Call` 阶段可用。动态库通过 `Ctx` 直接调用，错误通过动态库的字符串结果返回。

| 接口 | 用途 |
|---|---|
| [`ctx.instances`](ctx.md#ctx.instances)、[`ctx.watch_instances`](ctx.md#ctx.watch_instances) | 异步读取可见实例快照或等待其变化。 |
| [`ctx.at`](ctx.md#ctx.at) | 为指定实例取得类型化客户端。 |
| [`ctx.with_principal(value)`](ctx.md#ctx.with_principal)、[`ctx.principal()`](ctx.md#ctx.principal) | 获授权的入口签发身份，业务方法读取有效身份。 |
| [`ctx.affinity`](ctx.md#ctx.affinity)、[`ctx.binding()`](ctx.md#ctx.binding) | 按隔离域与业务键续接、查证或分步交接归属。目标方法读取本跳已核对的绑定。 |

### 按名称查询服务

`ctx.get(key)` 接受契约中的服务键，如 `"catalog"`。启动时仅查询宿主已经装配的绑定。运行期间，动态库默认能发现当前作用域内后装入的可见增量服务。产品可以用 `discover` 限定范围。缺失的可选依赖不会改用其他实现。调用方无需预先枚举服务。

| 接口 | 返回与用途 |
|---|---|
| `ctx.get(key)?` | `Option<DynamicService<'_>>`。无可用绑定时返回 `None`，代理不能跨调用保存。 |
| `service.describe().await?` | 返回 `plugin_sdk::Value`，包含 `key`、`version`、`methods` 和 `signatures`。方法表记录参数个数，签名为类型文本，无法代替业务数据定义。 |
| `service.call(method, payload).await?` | 返回 `plugin_sdk::Value`。使用契约公开方法名。无参数传 `null`，一个参数直接传该值，多个参数按顺序传 JSON 数组。 |

导入 `plugin_sdk::prelude::*` 即可使用两种查询。若手动选择导入项，请加上 `use plugin_sdk::Get;`。查询与调用均保留调用插件的作用域。服务卸载后，新调用无法继续访问，已经受理的调用按原绑定完成。详见[在运行期间新增服务](handbook-runtime.md#已运行的插件如何调用新服务)。

### 卸载时访问原有服务

需要在退出时写回数据，可以在入口用 `ctx.defer` 登记异步清理。宿主按原版本的依赖关系执行清理。以下示例假设插件已经声明了 `StoreService`，该服务提供 `flush` 方法。

~~~rust
ctx.defer(|cleanup| async move {
    if let Some(store) = cleanup.get(StoreService)? {
        store.flush().await?;
    }
    Ok(())
});
~~~

清理阶段保留类型化客户端、具名绑定和已声明的服务组。此时不能按字符串查询新服务或登记新任务。若 `apply` 在移交登记前失败，回滚回调仍会运行，此时没有可借用的服务。清理代码需能独立释放本地资源。

### 独立子插件与服务副本

**独立子插件。** 在产品 profile 中给子插件设置 `"owner": "parent"`。父插件在 `apply` 中调用 `ctx.child("memory")` 并保存句柄，在服务方法中通过 `slot.mount(ctx).await?` 和 `slot.unmount(ctx).await?` 启停子插件。子插件仍需单独审批、装入和解析依赖。其他插件知道 ID 也无权代为启停。

动态库的 `ChildReport` 返回修订号 `revision`、父实例是否过期 `stale_parent` 以及是否等待容量 `waiting_for_capacity`。实际服务是否可用，仍以 `ctx.get` 的结果为准。父插件卸载时一并撤回子插件。完整示例见 [children.rs](../../sdk/interop/basic/children.rs)。

**服务副本。** 当插件声明支持复制，产品在 profile 中设置副本数和总并发上限。以下工厂每次只创建当前副本的服务对象。插件无需自行管理线程、分配副本编号或挑选空闲副本。

~~~rust
ctx.provide_factory::<WorkerService>(None, |index| Ok(Replica(index).into()))
~~~

完整示例见 [replicas.rs](../../sdk/interop/basic/replicas.rs)。多副本服务的监听按插件登记一次。建议工厂只构造本地对象，避免在扩容时请求其他服务。

### 局部挂载与清理

顶层 `inject(S)` 控制整个插件的启停。若只有一项功能依赖可发现的增量服务 `S`，直接用 `ctx.inject([S], apply_child)` 登记。`ctx.get`、`ctx.inject`、`ctx.isolate` 和私有 `provide`、`set` 复用宿主装配时批准的契约。提供方尚未上线时局部功能等待，未授权时挂载会被拒绝。参考[记忆召回示例](handbook-runtime.md#动态启停记忆召回)。

| 操作 | 在 `apply` 中使用 | 在异步服务或监听回调中使用 |
|---|---|---|
| 挂载本地子插件 | `ctx.plugin(apply_child)?` | `ctx.plugin(apply_child).await?` |
| 按依赖启停 | `ctx.inject([S], apply_child)?` | `ctx.inject([S], apply_child).await?` |
| 带配置的子插件 | `ctx.plugin(start, value)?` | `ctx.plugin(start, value).await?` |
| 带配置的依赖注入 | `ctx.inject([S], start, value)?` | `ctx.inject([S], start, value).await?` |
| 隔离一项服务 | `ctx.isolate(S, label)` | 用同一标签取得对应的调用视图 |
| 登记成对的申请和清理动作 | `ctx.effect(install)?` | `ctx.effect(install)?` |
| 更新已提供的单实例服务 | `ctx.set(S, value)?` | `ctx.set(S, value)?` |

`apply_child` 和 `start` 都可以是普通函数或 `async fn`。同步函数接收 `&mut Ctx<'_, Setup>`，异步函数接收 `Ctx<'_, Setup>`，两者都返回 `StartResult`。若还要读配置，同步函数的第二个参数是 `&C`，异步函数的是 `std::sync::Arc<C>`。可以省略末尾不用的参数，也可以直接写 `|mut child| async move { … }`。

是否要在挂载时写 `.await` 取决于父上下文。`Setup` 中的 `?` 登记挂载，由宿主继续驱动初始化。`Call` 中的 `.await?` 等待本次挂载操作。不要在父插件的 `apply` 中等待尚未提交的子插件。宏外的异步挂载仍用 `plugin_async`、`inject_async::<S>` 和返回 `ServiceFuture` 的回调。

**独立配置。** 普通配置值放在回调后面。已经构造好的 `PluginConfig` 放在内联闭包前面，写作 `ctx.plugin(config, |child, cfg| …)` 或 `ctx.inject([S], config, |child, cfg| …)`。若要给具名函数传入已构造好的 `PluginConfig`，仍用 `plugin_configured`、`inject_configured` 或对应的 `_async` 接口。配置可设置 `resolve`、`on_update` 和 `on_commit`。在 `Fiber` 上用 `raw_config`、`effective_config` 查询配置，用 `update` 或 `update_with` 提交变更。校验失败时原配置继续生效。

**挂载。** 回调须满足 `Send + Sync + 'static`，依赖恢复时可能再次执行。多项依赖可写成 `ctx.inject([A, B], apply_child)?`，全部就绪后才激活。宿主在装配时核对契约和授权。可发现的增量服务无需在清单里另写 `optional`。局部挂载沿用父插件的权限，可登记监听、清理动作和隔离服务。对外新增插件及服务需经宿主装配。

**挂载句柄。** `ctx.plugin` 和 `ctx.inject` 返回 `Fiber`。在 `apply` 返回前，挂载仍可能处于 `Pending`。调用阶段可用 `fiber.state()` 查看状态，用 `fiber.settled().await?` 等待本轮变更完成。缺少依赖时仍可返回 `Pending`。`fiber.last_error()` 可查询启动错误，`fiber.restart().await?` 重启该挂载，`fiber.dispose_async().await?` 永久撤销它。丢弃句柄不会撤销挂载。

**隔离与更新。** 用 `ScopeLabel::new()` 创建标签，在同一插件实例中复用标签即可访问同一份私有实现。省略标签时每次创建新范围，查不到服务时不会回退至公共实现。用 `let mut local = ctx.isolate(S)` 建立隔离，在该视图中调用 `local.provide(S, value)?`。只要宿主已批准该契约，就不必另写依赖声明。`set` 只能由原登记者更新，不能覆盖其他插件或其他挂载的服务。已开始的调用保留原值，后续调用使用新值。运行时 `set` 不支持多副本服务。

**清理。** `install` 成功时返回 `Ok(undo)`，其中 `undo` 满足 `FnOnce() -> StartResult + Send + 'static`。挂载撤销、依赖失效或插件退役时，底座执行相应的清理动作。需要提前释放时，在所属挂载的调用上下文中使用 `disposer.dispose(ctx)?`。首次成功返回 `true`，重复释放返回 `false`。

安装函数返回错误前应自行释放尚未移交的资源。若已登记的清理函数返回错误，即使是在初始化失败的回退过程中，宿主也会在退役时保留该库的映射并报告 `restart_required`。此时应排查清理失败的原因，按宿主恢复流程处理。

### 服务变更、属性和作用域

| 场景 | 接口与语义 |
|---|---|
| 暂停或恢复单项服务 | `provision.state()` 查询状态。`set(value).await` 发布或替换，`unset().await` 暂停，`notify().await` 重新判断条件，`dispose().await` 永久撤销本次登记。 |
| 多个实现 | `ctx.set_named::<S>("a", value)` 只更新本挂载的指定实现。profile 的 `groups` 可以包含 `{"service":"format","name":"steps","members":["b","a"]}`，按 b、a 的次序返回客户端。 |
| 计算属性 | 用 `#[accessor(key="counter", version="1.0", value=u32, writable)]` 声明可写属性。动态库入口直接调用 `ctx.accessor(Counter, …)` 或 `ctx.accessor_with_handle::<Counter>(…)` 会推导公开提供。调用方可用 `ctx.get(Counter)?` 或 `ctx.inject([Counter], …)`，发现范围和契约检查与普通服务一致。只读属性不提供写接口。动态库通过通用的 `provide`、`ctx.set` 或 `Provision::set` 注册和替换属性时，也会检查实现是否提供了声明所需的 setter。读写能力不匹配时返回错误，原有属性保持可用。 |
| 本地信息与服务策略 | 用 `ctx.extend(value)` 派生视图，`ctx.meta::<T>()` 读取本地信息。`ctx.intercept::<P>(value)` 指定服务策略，服务方通过 `ctx.resolve_intercept::<P>()` 获取合并值。跨库策略应使用明确的 `ServicePolicy::KEY` 和可序列化的值。 |
| 方法别名 | `#[method(mixin = "say")]` 生成快捷调用。`#[method(scoped_mixin = "short")]` 还须通过 `ctx.mixin` 启用。撤销别名不影响原有方法。 |
| 局部挂载及资源 | `ctx.fiber()` 查看当前挂载，`ctx.registry()` 查询局部登记。`ctx.effect_group`、`ctx.effect_async`、`ctx.get_effects` 管理成组清理。`ctx.defer` 和 `ctx.defer_async` 在启动阶段登记退出回调。 |

### 任务、计时和日志

服务调用自动经过宿主的调度和权限检查。插件要统一取消一组子任务时，再调用 `ctx.task_scope()?`。`Call` 中的作用域沿用本次调用的执行名额。多次创建作用域不会增加允许同时执行的请求数。

| 接口 | 用途 |
|---|---|
| `scope.child()`、`run`、`spawn_blocking` | 建立子作用域，运行异步任务，或向宿主配置的有界阻塞池提交作业。启动时保存的作用域在装配完成后才可执行任务。 |
| `scope.cancel()`、`join().await`、`cancel_and_wait().await` | 发出取消信号、等待任务完成。阻塞代码须主动检查取消信号。`status()` 查看本组状态，`load()` 查看共享通道负载。 |
| `ctx.with_timeout`、`with_payload_bytes`、`deadline`、`cancelled` | 为当前调用派生时间和负载约束，查询截止时间与取消状态。 |
| `ctx.timeout`、`interval`、`debounce`、`throttle` | 启动时登记随插件回收的定时器、防抖和节流回调。调用阶段通过 `sleep(delay).await` 或 `interval(delay)?.next().await` 等待。 |
| `ctx.instance_id()`、`plugin_instance()`、`caller()`、`request_id()`、`revision()`、`replica()` | 在调用时查询实例、调用方和请求信息。可选信息缺失时返回 `None`。 |
| `ctx.logger`、`ctx.log_exporter` | 按上下文写入日志或配置导出。插件自建线程和私有执行器不在宿主任务树的自动管理范围内。 |

周期定时器遇到通道繁忙时跳过当次触发，后续周期继续生效。一次性定时器、防抖和节流在回调开始前遇到临时拥塞时会退避重试。已经执行的回调不会因返回错误而自动重放。

## 3. 事件与 Hook

事件和 Hook 都用 `#[event]` 定义。下面的 `Ready` 是无数据通知，可用 `ctx.emit(Ready)?` 触发。`Deny` 是裁决型 Hook，接收编号并返回可选的拒绝原因。

```rust
#[event("flow/ready")]
pub struct Ready;

#[event("flow/deny", dispatch = "bail", payload = u64, result = String)]
pub struct Deny;
```

`#[event("flow/ready")]` 等价于 `#[event(topic = "flow/ready", version = "1.0", dispatch = "emit", payload = ())]`。用 `payload` 指定输入类型，裁决和包裹型 Hook 还需指定 `result`。异步包裹型 Hook 写成 `dispatch = "waterfall", asynchronous = true`。派发方式是契约的一部分，发布方不能自行切换。动态库中的事件数据必须支持编解码。

在 `#[plugin]` 内写 `ctx.on(E, listen)?` 或 `ctx.once(E, listen)?`。下表用 `Payload` 和 `Value` 代表契约的输入和结果类型。每个监听函数都可以省去参数，也可以在数据之前加上 `ctx: &Ctx<'_, Call>`。使用两个参数时，回调拿到的是监听方自己的上下文和权限。

| 模式 | 在 `Ctx<Call>` 中派发 | 具名监听函数的签名 |
|---|---|---|
| `emit` | `ctx.emit(E, data)?` | `fn listen(data: &Payload) -> StartResult` |
| `parallel` | `ctx.parallel(E, data).await?` | `async fn listen(data: &Payload) -> StartResult` |
| `bail` | `ctx.bail(E, data)?` | `fn listen(data: &Payload) -> Result<Option<Value>>` |
| `serial` | `ctx.serial(E, data).await?` | `async fn listen(data: &Payload) -> Result<Option<Value>>` |
| `waterfall` | `ctx.waterfall(E, data, \|\| …)?` | `fn listen(step: &Step<'_, E>) -> Result<Value>` |
| 异步 `waterfall` | `ctx.waterfall(E, data, \|\| async { … }).await?` | `async fn listen(step: &AsyncStep<'_, E>) -> Result<Value>` |

`Step` 和 `AsyncStep` 从 `plugin_sdk::events` 导入。异步监听也可以写成 `ctx.on(E, |input| async move { … })?`。宏外沿用完整泛型接口，例如 `ctx.serial::<E>(&data).await?` 和 `ctx.waterfall_async::<E>(&data, terminal).await?`。直接调用 `ctx.on::<E>(handler)` 时，异步回调需要返回 `ServiceFuture`，可以用 `Box::pin(async move { … })` 构造。

`bail` 和 `serial` 按顺序查找有效决定。调用方应分别处理无结果、明确决定和派发错误，不能把无结果视为同意。需要区分三种状态时，应在契约中定义明确的拒绝值。`Step` 和 `AsyncStep` 提供 `payload` 字段和 `next()`。每个处理器最多调用一次 `next()`。不调用时直接返回本层结果。默认操作由触发方传入，SDK 不会自动推断。

### 3.1 监听登记和撤销

在动态库入口中，优先用 `ctx.on(E, handler)` 和 `ctx.once(E, handler)`。需要把监听器排到前面时，在回调后加上 `true`，例如 `ctx.on(E, handler, true)`。下表列出宏外也能使用的完整接口。

| 接口 | 阶段与语义 |
|---|---|
| `on::<E>(handler)`、`once::<E>(handler)` | `Setup` 同步返回 `Result<ListenerDisposer>`；`Call` 使用 `.await` 返回 `Result<Fiber>`。`once` 在实际进入回调时消耗。 |
| `on_with_ctx::<E>(handler)`、`once_with_ctx::<E>(handler)` | 同上。回调接收监听方自己的 `Ctx<Call>`，使用监听方权限，不继承发布方授权。 |
| `on_with_options`、`on_with_ctx_options`、`on_global` | 前两种方法可用布尔值指定 `prepend`，也可用 `EventOptions` 设置 `prepend`、`once`、`global`。全局监听只放宽接收方筛选，不放宽契约准入。 |
| `ListenerDisposer::dispose(&self) -> bool` | 提前撤销启动登记，返回是否首次撤销。启动时 `ctx.get_effects()` 只列出仍有效的监听项。 |
| `Fiber::dispose()`、`dispose_async().await` | 撤销运行期间的监听或局部挂载，返回 `Result<bool>`。插件退役时相应登记随之回收。 |

### 3.2 筛选、回调快照和历史

- `with_receiver(value)` 派生携带接收对象的调用上下文，回调通过 `receiver::<T>() -> Option<&T>` 读取。`filter(|identity| …)` 按监听方身份筛选，可查 `component()`、`scope()` 和 `activation_revision()`。这些是事件派发视图，不改变服务访问授权。
- `ctx.events().dispatch(E)?` 向宿主请求当前回调快照，完整签名为 `ctx.events().dispatch::<E>() -> Result<Vec<Callback<'_, E>>>`。只读取快照的插件需要显式声明 `emits(E)`。宏不会从快照查询推导发布权限。`Callback::component()` 返回所属插件。宿主在枚举时过滤已撤销和已领取的 `once` 监听。旧快照保留原来的候选项，执行时仍由宿主检查登记是否有效。保存快照不能锁定回调的执行权。
- `publish::<E>(payload) -> Result<u64>` 与 `subscribe::<E>() -> Result<MessageSubscription<E>>` 只用于 `emit` 契约的有界消息历史。直接调用 `publish` 会推导发布声明，调用 `subscribe` 会推导监听声明，即使用 `is_ok()` 判断结果也一样。`emit` 自身不向历史写入。订阅者调用 `poll()`、`wait(duration)` 或 `wait_async().await` 得到 `MessageBatch`；处理 `lagged` 标记，不要假定消息历史无损。消息含 `sequence`、`revision`、`publisher`、`payload`。在异步服务或监听中优先使用 `wait_async`。

示例：[事件监听与 Hook 处理](../../sdk/interop/unit-guard/src/lib.rs)。

### 3.3 用 waterfall 控制后续调用

触发方和处理方共享事件契约。`#[plugin]` 内联模块从 `ctx.waterfall` 和 `ctx.on` 分别推导触发与处理声明。调用在宏的识别范围外时，用完整泛型写法，触发方显式声明 `emits(Label)`，处理方显式声明 `hooks(Label)`。

```rust
#[event("flow/label", dispatch = "waterfall", payload = u64, result = String)]
pub struct Label;
```

处理方在 `apply` 中登记回调。调用 `step.next()?` 会继续执行，返回后可以处理结果。提前返回会跳过后续处理器和默认操作。

```rust
ctx.on(Label, |step| {
    if *step.payload == 0 {
        return Ok("blocked".into());
    }
    Ok(format!("v1/{}", step.next()?))
})?;
```

触发方在服务方法中提供默认操作。

```rust
let label = ctx.waterfall(Label, id, || Ok("ready".into()))?;
```

没有处理器时返回 `ready`。装入上述处理器后，编号 42 返回 `v1/ready`，编号 0 返回 `blocked`。若默认操作需要等待其他服务，在契约中增加 `asynchronous = true`，两端同时使用异步形式。参见[异步 Hook 的调用与拦截](handbook-plugins.md#在调用方指定触发位置)。

### 3.4 在异步 Hook 中决定是否继续

下面两段代码分别放在处理方的 `apply` 和触发方的异步服务方法中。双方使用同一份 `Execute` 声明。触发方依赖报告服务。下面的简写要求服务方法与入口同在 `#[plugin]` 标注的内联模块中。

~~~rust
#[event("flow/execute", dispatch = "waterfall", asynchronous = true,
        payload = u64, result = String)]
pub struct Execute;
~~~

~~~rust
ctx.on(Execute, |step| async move {
    if *step.payload == 15 {
        return Ok("blocked".into());
    }
    let output = step.next().await?;
    Ok(format!("v1/{output}"))
})?;
~~~

~~~rust
let output = ctx.waterfall(Execute, id, || async {
    ctx.report().render(id).await
}).await?;
~~~

编号 15 直接返回 `blocked`，不会调用报告服务。其他编号继续执行，处理方在返回值前加上 `v1/`。同一处理器最多调用一次 `next`。如业务要求必须有审批方，先用 `serial` 明确检查批准结果。没有监听者时，`waterfall` 会执行默认操作。

## 4. 宿主装载与生命周期

宿主通过 `plugin-dylib-host` 装载动态库，使用 `plugin-sdk` 的宿主接口管理装配。以下接口供宿主集成方使用。

| 接口 | 责任 |
|---|---|
| `Contracts::new()`、`add::<S>()`、`add_event::<E>()`、`add_hook_phase::<E>(phase)` | 建立宿主支持的契约；阶段、参数形状和派发模式按声明核对。 |
| `with_incremental_services()`、`with_incremental_events()` | 分别允许新增服务契约和事件契约。默认关闭，示例宿主显式开启两项。 |
| `contracts.staged()` | 复制当前契约目录，用于候选版本的校验和装配。装配成功后再发布新目录。 |
| `plugin.allow_discovery(&grants)?` | 宿主为指定调用方授予按名发现权限，内置模式可对 `Manifest` 调用同名方法。 |
| `contracts.services(&kernel, scope)`、`contracts.call(&kernel, scope, key, method, payload).await` | 仅供受信宿主枚举及调用已装配的增量服务。插件自身应使用 `ctx`。 |
| `Contracts::resolve(id, description)`、`Plugin::register_async(registry, host)` | 解析批准的声明并登记工厂。使用 `set_target_async` 启动所选实例。`register` 的同步路径不提供启动阶段的依赖调用。 |
| `Registered::select(scope, artifact)`、`Deployment::selection()` | 生成某个作用域的版本选择。用一组选择构造 `Target`，提交给 `Kernel::set_target` 或异步对应入口。 |
| `Target::allow_child(owner, selection)` | 将非根插件授权给指定父实例。设置授权不会自动启动子插件。 |
| `Deployment::bind_group(service, name, members)` | 绑定服务组及成员顺序。组内成员的直接调用权限另行声明。 |
| `Deployment::replace_or_select(image).await` | 返回 `Replacement::Applied(changed)` 或 `Replacement::Target(next)`。后一种情况需将 `next.selection()` 纳入完整目标并提交。详见[宿主更新步骤](handbook-host.md#动态库加载器与契约登记)。 |
| `Deployment::replace(image).await -> Result<bool>` | 仅用于已知只替换单服务实现的部署。涉及局部挂载、监听或多副本时需要更新完整目标。 |
| `Registered::configuration(scope, artifact)` | 生成可用于宿主管理的装配配置。配置内容必须选择本地已批准的制品。 |
| `Kernel::target_report`、`Kernel::collect_retired_async`、`Host::report` | 分别检查装配目标、退役清理与动态库状态。回收失败或进入隔离时不得报告卸载成功。 |

宿主先查找已经登记的契约。若启用了新契约接纳，宿主会校验服务版本、方法和参数签名，或事件版本、派发方式和类型签名。新主题第一次通过校验的接收声明决定是否带阶段以及阶段名。签名、派发方式或阶段不同的契约应使用不同的服务键或主题名。

已接纳的契约在卸载后保留，服务实例随装配撤销。示例宿主通过候选目录隔离失败的装配。进程内可驻留的新服务键和新事件主题名分别限 1,024 个，校验候选时分配的名称也占用额度。示例控制台另有 256 个插件 ID 的进程级上限。

动态库插件与宿主运行在同一进程中，共享进程权限。加载前必须审核制品来源、ABI 和依赖。`--shared` 控制插件能否共用生命周期管理线程。异步服务和事件回调可能在调用方线程上执行。即使使用 `Scheduling::SINGLE`，也不能依赖固定线程或在宿主线程上保留插件私有的线程局部状态。请使用异步 I/O，避免阻塞宿主线程，后台任务应交由宿主管理。

动态库服务和异步监听省略 `scheduling` 即可启用自适应并发。若前后两次调用不得交错执行，请在 `#[plugin(...)]` 中指定 `scheduling = Scheduling::SINGLE`。同一实例的服务和监听器共享额度，单次 Hook 派发的顺序和短路规则保持不变。详见[插件并发控制](channels.md)。同一份动态库可用于不同资源条件的宿主。事件和 Hook 随插件装配登记一次，扩容时沿用现有监听器。取消采用协作方式，处理器应及时响应取消并释放资源。

## 5. 能力边界与完整签名

两种构建模式共享 `#[plugin]`、`#[service]`、`#[event]`、`#[accessor]` 和本页列出的插件操作。动态库具有以下约束。

- 动态库客户端统一异步调用服务，提供方可以同步或异步实现方法。参数与返回值必须支持编解码，借用返回值和 Rust 进程内类型不能直接跨库传递。
- 按名发现 `ctx.get("memory")` 仅在启动和调用阶段可用。`Cleanup` 允许查询原实例的类型化依赖，禁止发现新服务。顶层配置用 `config_as::<T>()?` 或 `config_text()` 读取，局部插件通过 `config_snapshot::<C>()` 读取配置。清理时按登记时的配置释放原资源。
- 插件可在自己的权限范围内挂载子插件。独立制品的准入、跨作用域授权、实例数与执行预算由宿主管理。依赖发生变化或需要更新监听、清理登记时，宿主提交完整装配目标。
- `plugin_sdk` 是稳定的源码导入名。宿主与插件仍需匹配 Rust 工具链、目标平台和 SDK 构建标识。更新底层 ABI 后需要重编动态库。仅新增业务契约且 ABI 未变时，仅构建引入该契约的新插件。

本地生成带完整类型、生命周期和宏说明的 rustdoc：

```sh
cargo +1.98.1 doc --locked --manifest-path sdk/Cargo.toml -p plugin-sdk --all-features --no-deps
```

在 Cargo 目标目录的 `doc/plugin_sdk/` 下查看内置构建的索引。动态库可用范围以本页为准。
