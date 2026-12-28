# 使用 plugin-sdk 开发 Rust 插件

内置插件与独立交付的 Rust 动态库插件都从 **`plugin-sdk`** 开始。入口文件写 `use plugin_sdk::prelude::*;`，在 `apply` 中登记服务和监听器。插件代码无需导入装载器或手写 ABI 导出函数。

## 第一个动态库插件

将[准备好的 `kernel`](handbook-runtime.md#准备构建环境) 加入 `PATH`，在项目目录运行以下命令。

```sh
kernel new greeting
kernel dev greeting
```

等插件装入后，在同一目录另开终端执行 `kernel call greeting greet '"Ada"' --dev`，预期得到 `{"result":"Hello, Ada!"}`。打开 `plugins/greeting/src/lib.rs`，把默认问候语改成 `Hi`，保存后再次调用即可看到新结果。

```rust
#[plugin(name = "greeting")]
fn apply(ctx: _, config: Config) {
    let prefix = config.prefix.unwrap_or_else(|| "Hello".into());
    ctx.provide(GreetingService, English(prefix))?;
}
```

`#[config]` 把配置读成 Rust 结构体。`ctx.provide` 注册服务，宏据此生成导出声明。监听事件时也可以直接写 `ctx.on(Request, on_request)?`，回调可以定义在另一个文件。参见[完整入口与回调](dylib-api.md#动态库简写)和[同时调试多个插件](handbook-runtime.md#同时调试多个插件)。

## 与内置插件共用源码

Cargo 依赖名为 `plugin-sdk`，源码中导入 `plugin_sdk`。新建的动态库项目已配置好依赖。内置构建可以直接引用 `sdk/Cargo.toml` 定义的包。`plugin-abi` 只供底座与构建工具使用。示例中的 `plugin-contracts` 存放业务接口，实际项目可自行命名。下表列出两种模式共用的完整写法。

| 开发工作 | 两种模式共用的写法 |
|---|---|
| 插件入口 | `#[plugin(...)]` 标注 `pub fn apply` 或 `pub async fn apply`。两种入口都接收 `&mut Ctx<'_, Setup>` 并返回 `StartResult` |
| 服务 | `#[service(...)]` 定义接口，`ctx.provide` 注册实现。声明依赖后可用 `ctx.echo()` 调用。按名称查询用 `ctx.get("example.echo")`，按契约查询用 `ctx.get(EchoService)` |
| 局部功能 | `ctx.plugin` 挂载子插件，`ctx.inject` 让一项功能随依赖启停，`ctx.effect` 登记清理操作 |
| 服务隔离与更新 | `ctx.isolate` 仅隔离指定服务，`ctx.set` 更新本次挂载已提供的服务实现 |
| 事件 | `#[event(...)]` 定义主题和派发方式，`emits`、`observes` 声明方向，`ctx.emit` 发布，`ctx.on` 订阅 |
| Hook | 使用同一 `#[event(...)]` 声明裁决或包裹行为，`hooks` 或 `hook_phase` 声明参与的环节，通过 `ctx.on` 登记回调 |

**选择构建模式。** 独立交付时使用 `kernel build` 构建动态库。服务方法采用异步接口，跨库参数和返回值须支持序列化。内置构建通过 Cargo 引用 `sdk`。使用按名发现或跨进程契约时启用 `wire`。两种构建均支持异步初始化、局部挂载、服务更新、事件与 Hook。各阶段可用的方法见[动态库接口](dylib-api.md)。

**内置构建的导入路径。** 插件和契约只引用 `plugin_sdk`。使用 Cargo 工作区时，可在根目录统一指定 SDK 路径，各插件继承同一依赖。产品更名或目录调整时，只需由集成方修改路径。

```toml
# 工作区根目录的 Cargo.toml
[workspace.dependencies]
plugin-sdk = { path = "runtime/sdk", features = ["wire"] }
```

```toml
# 插件的 Cargo.toml
[dependencies]
plugin-sdk.workspace = true
```

插件何时装入不影响调用写法。已知接口的业务代码优先用强类型客户端，编译器可以检查参数和返回值。

## 运行随附示例

在 64 位 GNU/Linux 上安装 Rust 1.98.1 和系统链接器。在源码根目录运行 `cargo test --locked -p greeting-plugin`，验证[服务插件](../../examples/greeting-plugin/README.md)的注册、调用和撤回。插件入口为 `apply`。

[动态装配示例](../../examples/dynamic-assembly/README.md)用同一份源码构建动态库。按示例依次执行 `kernel profile`、`kernel build` 和 `kernel install`，随后在 `kernel console --profile demo` 中输入下列命令。先装入调用方 `welcome`，再加载 `greeting-v1`，调用返回 `Hello, Ada!`。换为 `greeting-v2` 后返回 `你好，Ada！`，调用方实例保持不变。

[commands.txt](../../examples/dynamic-assembly/commands.txt)

第 1 至第 7 节以 `sdk/interop/basic/` 中的插件为例，分别说明接口、实现、调用、事件与交付步骤。

## 1. 选择或定义服务接口

如果共享契约已经定义了所需的服务接口，新的 provider 直接引用该接口，实现其中的方法，并[注册服务实现](#2-实现并注册服务)。只要接口和行为符合原契约，调用方无需修改或重新构建。

新服务的契约可以直接随提供方源码交付。需要强类型调用时，由提供方和调用方共享该接口定义，其他插件无需引入。通用调用方可以在运行时读取服务键、版本、方法和签名，无需引用该服务的 Rust trait。

独立宿主和嵌入式 `Host` 均可在运行期间识别新接口，无需重新编译或重启宿主。自行集成底层加载器时需在初始化阶段启用 `with_incremental_services()`，详见[动态库加载器与契约登记](handbook-host.md#动态库加载器与契约登记)。

### 定义服务契约

在 Rust `trait` 上添加 `#[service("example.echo")]`，版本默认是 `1.0`。服务键、版本和方法签名共同构成服务契约。需要指定版本时可写 `#[service("example.echo", version = "1.1")]`。

下例定义了 `Echo` 接口。它包含一个异步方法 `send`，接收一个字符串，成功时返回一个字符串。示例将接口保存在 `api.rs` 中，供两个插件共同引用。SDK 不限定接口文件的名称。

[api.rs](../../sdk/interop/basic/api.rs)

| 参数 | 含义 |
|---|---|
| `key = "example.echo"` | 服务键。宿主用它查找 provider，并核对双方的接口声明。 |
| `version = "1.0"` | 服务契约版本，与插件的构建版本无关。 |
| `accessor = "echo"` | 可选。省略时把键中的 `.`、`/`、`-` 换成 `_`，例如 `ctx.example_echo()`。显式写 `"echo"` 后调用 `ctx.echo()`。两者对应的服务键均为 `example.echo`。 |
| `wire` | 显式生成参数和返回值的编解码函数。dylib 构建会自动生成所需代码，保留此标记便于同一契约在内置模式下使用。 |

同一服务可以同时定义同步方法 `fn` 和异步方法 `async fn`。动态库调用的参数和返回值必须支持序列化与反序列化。跨动态库时，调用方统一用 `.await?` 等待名额和结果。内置模式直接调用同步方法时用 `?`。

建议把短小、无需等待的计算写成同步方法。需要等待网络或存储的操作使用异步接口，避免阻塞宿主线程。

### 引用宏生成的类型

编译 `api.rs` 时，`#[service]` 宏会在 `Echo` 所在的模块中生成 `EchoService` 和 `EchoExt`。开发者只需导入它们，不必另行定义。

| 名称 | 来源 | 用途 |
|---|---|---|
| `Echo` | 开发者定义的 `trait` | 规定 provider 必须实现的方法。 |
| `EchoService` | 宏生成的服务标识类型 | provider 用它注册服务，调用方用它声明依赖。 |
| `EchoExt` | 宏生成的扩展 `trait` | 调用方导入后，可通过 `ctx.echo()` 获取客户端。 |

### 宿主如何加载新接口

构建工具将服务契约写入插件声明。首次加载 provider 或调用方时，宿主校验声明并登记契约。此后，使用同一服务键的插件必须声明相同的版本、方法和类型签名。

登记契约与注册服务实现是两个不同的步骤。前者用于检查接口是否一致，后者决定由哪个对象处理请求。若先加载声明了必需依赖的调用方，宿主会先登记该契约，等 provider 注册服务后再启动调用方。

### 从实现直接生成服务接口

在动态库中，如果接口和实现由同一方维护，可以把 `#[service]` 写在 `impl` 上。例如，下面的插件把 `greet` 提供给已依赖 `greeting` 的调用方。

```rust
use plugin_sdk::prelude::*;

struct Greeting {
    prefix: &'static str,
}

#[service("greeting")]
impl Greeting {
    pub async fn greet(&self, name: &str) -> String {
        format!("{}，{name}！", self.prefix)
    }
}

#[plugin(name = "greeting")]
fn apply(ctx: _) {
    ctx.provide(Greeting { prefix: "你好" })?;
}
```

宏只导出这个 `impl` 块里的 `pub` 实例方法。构造函数、私有方法和 `pub(crate)` 方法留在插件内。要让某个公开方法只供本地使用，给它加上 `#[method(skip)]`。服务键仍由作者指定，版本默认是 `1.0`。调用方沿用 `ctx.greeting().greet(name).await?`，也可以继续使用自己的共享 `trait`。宿主在装配时核对契约。

## 2. 实现并注册服务

在 `api.rs` 所在目录创建 `echo.rs`，通过 `mod api;` 引入接口定义。以下代码是 provider 的完整实现。

[echo.rs](../../sdk/interop/basic/echo.rs)

### 实现接口方法

`EchoImpl` 是示例中定义的结构体。`impl Echo for EchoImpl` 为这个结构体实现 `Echo` 接口，`send` 方法将收到的字符串原样返回。实际项目可以使用其他类型名，也可以为已有类型实现 `Echo`。

### 声明插件并注册服务

仅构建动态库时，入口可以简写如下。宏从根上下文的 `provide` 生成导出声明，显式 ID 让 `echo-v1`、`echo-v2` 共用 `echo` 这个插件槽位。

```rust
#[plugin(name = "echo")]
fn apply(ctx: _) {
    ctx.provide(EchoService, EchoImpl)?;
}
```

上面的 `echo.rs` 同时支持内置构建，因此保留完整声明。

- `#[plugin(name = "echo", provide(EchoService))]` 声明插件 `echo` 提供 `EchoService`。宿主在启动插件前读取这项声明，用于解析插件之间的依赖关系。
- `ctx.provide::<EchoService>(EchoImpl)` 在插件启动时注册 `EchoImpl` 实例。注册成功后，对该服务的 `send` 调用由 `EchoImpl::send` 处理。

**并发行为。** 服务中增加同步方法或注册事件、Hook 监听后，原有异步调用仍可并发执行。宿主在没有产品预算时按资源和负载自动调整并发数。若业务要求前一次操作结束后才能开始下一次，在插件声明中加上 `scheduling = Scheduling::SINGLE`。调用方代码保持不变。详见[插件并发控制](channels.md)。

宿主调用 `apply` 时传入初始化上下文 `&mut Ctx<'_, Setup>`。两种模式均可通过 `ctx.config_text()` 读取文本配置，校验后再创建服务实例。

`apply` 使用 SDK 导出的 `StartResult`。注册一项服务时可直接返回 `ctx.provide` 的结果。注册多项服务时，用 `?` 传递错误，全部成功后返回 `Ok(())`。若要拒绝无效配置，两种模式下都可写 `return Err("invalid config".into());`。每个声明的服务只注册一次，初始化失败时宿主不会启用该实例。

### 一份源码，两种构建方式

`echo.rs` 是上面示例的唯一插件入口。两种构建都使用同一份 `api.rs` 和 `apply`。只交付动态库时可直接跳到[构建插件](handbook-runtime.md#5-构建插件)。

**本地调试。** 在源码根目录执行以下命令，内置示例将调用 `send` 并输出 `hello`。

```sh
cargo +1.98.1 run --locked --manifest-path sdk/interop/basic/Cargo.toml --example builtin
```

示例的 Cargo 配置只为插件引入 `plugin-sdk`，`tokio` 供本地测试宿主使用。移到自己的工程时，调整 `plugin-sdk` 路径即可。

[Cargo.toml](../../sdk/interop/basic/Cargo.toml)

下面是本地测试宿主的完整代码。`register` 由 `#[plugin]` 生成，只在内置构建时由宿主调用。

[builtin.rs](../../sdk/interop/basic/builtin.rs)

**独立交付。** 在开发机上[准备配套 SDK](handbook-runtime.md#不同单位独立构建)，对同一个 `echo.rs` 执行 `kernel build`。编译器会一并编译它引用的 `api.rs`。将生成的动态库和 `plugin.json` 一起交付，按[在线装入步骤](handbook-runtime.md#已运行的插件如何调用新服务)操作可得到同样的 `hello`。

多个内置插件共用强类型接口时，应引用同一份已编译的契约类型。相同源码分别在两个 Rust 模块中定义的类型具有不同的类型标识。独立动态库通过契约描述和数据编解码完成调用，无须跨库共享 Rust 对象。

## 3. 从另一个插件调用服务

调用 `example.echo` 时，已知契约的插件可以直接写 `ctx.echo().send(text).await?`。如果只知道请求或配置里的服务名，在服务方法或监听回调中用 `ctx.get(name)?` 查找服务。两种写法都受当前插件的作用域和权限约束。

### 按契约查询服务

调用方引用与 provider 相同的 `api` 模块，导入服务标识 `EchoService` 和扩展 `EchoExt`。调用方不需要导入 `EchoImpl`，也不需要指定 provider 的动态库文件名。

```rust
mod api;
use plugin_sdk::prelude::*;
use api::{EchoExt, EchoService};
```

`prelude::*` 已包含 `ctx.get` 所需的 `Get`。如果逐项导入 SDK 类型，补上 `use plugin_sdk::Get;` 即可。两种构建方式使用同一个入口，插件无需实现这个 trait。

动态库查询[当前作用域内可见的增量服务](handbook-runtime.md#按需查询服务)时，直接写 `ctx.get(EchoService)?`。只有整个插件需要等待该服务时，才用 `inject` 声明启动依赖。

| 声明 | 服务不可用时的行为 | 获取客户端 |
|---|---|---|
| 无需额外声明 | 动态库查询的增量服务缺失或不可见时返回 `None`。 | `ctx.get(EchoService)?` |
| `inject(EchoService)` | 宿主等待服务就绪后再启动调用方。 | `ctx.echo()` |
| `optional(EchoService)` | 显式保留可选绑定，缺少服务时调用方仍可启动。 | `ctx.get(EchoService)?` |

### 在处理函数中发起调用

下例中的 `ctx` 由服务方法或监听回调传入。需要在 `async fn apply` 中调用服务时，先确认宿主已为调用方装配该契约。见下文的[按服务名调用](#按服务名调用)。

对于必需依赖，直接通过 `ctx.echo()` 获取客户端并调用 `send`：

```rust
async fn send_text(ctx: &Ctx<'_, Call>, text: String) -> Result<String> {
    ctx.echo().send(text).await
}
```

按需使用服务时，先检查服务是否可用。下例中的函数用 `Ok(None)` 表示没有可用的 provider，用 `Err` 表示查询或调用失败。

```rust
async fn try_send(ctx: &Ctx<'_, Call>, text: String) -> Result<Option<String>> {
    let Some(client) = ctx.get(EchoService)? else {
        return Ok(None);
    };
    Ok(Some(client.send(text).await?))
}
```

### 只让一项功能随依赖启停

假设 `reader` 在没有记忆服务时仍需工作。动态库中引入授权范围内的增量契约后，直接用 `ctx.inject` 把记忆召回 Hook 登记在局部上下文 `child` 上。

~~~rust
ctx.inject([MemoryService], |child| {
    child.on(Recall, |ctx, query| async move {
        Ok(Some(ctx.memory().search(query.clone()).await?))
    })?;
    Ok(())
})?;
~~~

在 `#[plugin]` 标注的动态库入口中，编译器会根据 `child.on` 补齐 Hook 声明。跨内置和动态库构建的示例仍用完整声明。首次装入 `memory` 时，宿主启用召回 Hook。撤下 `memory` 时，宿主仅撤销这项监听，`reader` 继续响应。重新装入后，宿主重新登记监听。若在顶层声明 `inject(MemoryService)`，整个 `reader` 都会随依赖启停。

`ctx.plugin` 与 `ctx.inject` 都返回 `Fiber`，便于主动重启或撤销这次挂载。两者都在当前插件内运行，不会再装载一个动态库。见[完整示例](handbook-runtime.md#动态启停记忆召回)和[局部挂载与清理](dylib-api.md#局部挂载与清理)。

### 按服务名调用

**只有服务名时，在 `apply` 中保存名称，在每次调用时获取客户端。** 同一句 `ctx.get("memory")?` 的查询范围取决于当前上下文。

| 调用位置 | 可以查到什么 |
|---|---|
| 插件启动时的 `apply`（`Setup`） | 本次装配已绑定且可用的服务，包括宿主批准并装配的强类型契约。若只有字符串且没有对应绑定，即使 `kernel services` 已列出该服务，也会得到 `None`。 |
| 服务方法或监听回调（`Call`） | 除原有绑定外，还能发现当前作用域内获准访问的增量服务。提供方上线、撤回或换版后，下次调用重新查询即可。 |

例如，给动态库插件 `relay` 配置 `"config": {"key": "memory"}`。下例在处理 `read` 时才查询服务。当前作用域内可发现[示例记忆服务](../../sdk/interop/basic/memory.rs)时，调用结果为 `"AIOS"`。撤回提供方后，下次调用返回 JSON `null`。

```rust
use plugin_sdk::{Value, prelude::*};

#[config]
struct Settings {
    key: String,
}

#[service("relay")]
pub trait Relay {
    async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<Value>;
}

impl Relay for Settings {
    async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<Value> {
        let Some(service) = ctx.get(&self.key)? else {
            return Ok(Value::Null);
        };
        service.call("search", "project".into()).await
    }
}

#[plugin]
fn apply(ctx: _, config: Settings) {
    ctx.provide(RelayService, config)?;
}
```

如果初始化时就要读取记忆服务，引入共享契约后在 `apply` 中用 `ctx.get(MemoryService)?`，并处理服务缺席时的 `None`。若整个插件必须等服务就绪，声明 `inject(MemoryService)`。单独调整 `discover` 无法为纯字符串查询建立启动绑定。

服务键与 Rust 访问器名可以不同，例如 `ctx.get("example.echo")` 和 `ctx.echo()`。显式声明的 `inject` 或 `optional` 仍沿用原绑定。详见[按需查询服务](handbook-runtime.md#按需查询服务)和[通用调用方源码](handbook-runtime.md#通用调用方源码)。

## 4. 发布事件与调用 Hook

如果其他插件只需获知某项操作已经发生，使用事件通知。如果其他插件还需要决定是否继续执行，或修改返回结果，使用 Hook。两种机制都要求调用方在代码中明确指定触发位置。

### 定义事件和 Hook

触发方与监听方共用 `#[event]` 声明。普通通知只需写 `#[event("ready")]`，带数据时可写 `#[event("message", payload = String)]`。版本默认是 `1.0`，派发方式默认是 `emit`。Hook 用 `dispatch` 指定处理方式，需要返回结果时还须声明 `result`。

[events.rs](../../sdk/interop/basic/events.rs)

`Ping` 事件将一个编号发送给监听器，不要求返回结果。`Wrap` 是异步 Hook，接收相同的编号，允许处理器跳过 `send` 调用或修改其返回的字符串。

### 在调用方指定触发位置

调用方通过 `emits(Ping, Wrap)` 声明允许触发的事件和 Hook。执行 `run` 时，插件先调用 `ctx.emit` 发送 `Ping`，再调用 `ctx.waterfall_async` 触发 `Wrap`。

动态库的 `#[plugin] mod` 里也可以写 `ctx.waterfall(Wrap, id, || async { … }).await?`。下方双模式示例中的 `waterfall_async` 的第二个参数是执行默认操作的闭包。示例将 `send` 调用放在闭包内，因此 Hook 处理器可以决定是否执行它。如果将 `send` 移到 `waterfall_async` 之前，处理器开始执行时，服务调用就已经完成。

以下是调用方的完整代码。示例宿主通过 `plugin_contracts` 包中的 `Flow` 接口处理控制台命令。`stats` 命令调用 `stats` 方法，`action 42` 命令调用 `run` 方法并传入 `42`。`Flow` 是示例控制台使用的业务契约，其他插件可以在自己的服务方法或监听回调中发起调用。

[caller.rs](../../sdk/interop/basic/caller.rs)

### 在监听方注册回调

监听插件在 `#[plugin]` 中用 `observes(Ping)` 声明接收通知，用 `hook_phase(Wrap, "around")` 声明处理 `Wrap` 并指定阶段名 `around`。随后在 `apply` 中分别调用 `ctx.on` 注册回调。只负责监听的插件无需提供服务。

[listener.rs](../../sdk/interop/basic/listener.rs)

`Wrap` 的处理器通过 `step.payload` 读取输入。调用 `step.next().await?` 时，如果还有其他处理器，宿主会调用下一个处理器；否则执行默认操作。每个处理器最多调用一次 `next()`，也可以直接返回，跳过后续处理。

| 控制台命令 | `Ping` 回调 | `Wrap` 处理过程 | 调用结果 |
|---|---|---|---|
| `action 42` | 输出 `ping: 42` | 调用 `next()`，取得 `send` 返回的字符串 `42`，再加上方括号。 | `[42]` |
| `action 0` | 输出 `ping: 0` | 直接返回，不执行 `send`。 | `skip` |

### 其他监听和派发方式

需要持续监听时使用 `ctx.on`，只监听一次时使用 `ctx.once`。动态库入口可用 `ctx.on(Ping, || Ok(()))` 忽略参数，用 `|id|` 接收数据，或用 `|ctx, id|` 获取监听插件自己的调用上下文。`once` 支持相同的写法。宿主在卸载插件时移除其回调。若要提前取消监听，可保存 `ctx.on` 返回的句柄并调用 `dispose()`。

| 处理要求 | 契约中的 `dispatch` | 触发方法 |
|---|---|---|
| 发送通知，不需要返回值 | `emit` | `ctx.emit` |
| 并发执行异步监听器，等待全部完成 | `parallel` | `ctx.parallel` |
| 依次调用同步处理器，取得首个有效结果后停止 | `bail` | `ctx.bail` |
| 依次等待异步处理器，取得首个有效结果后停止 | `serial` | `ctx.serial` |
| 由同步处理器决定是否继续执行或修改结果 | `waterfall` | `ctx.waterfall` |
| 由异步处理器决定是否继续执行或修改结果 | `waterfall`，且 `asynchronous = true` | `ctx.waterfall_async` |

使用 `bail` 或 `serial` 时，处理器返回 `None`、布尔值 `false` 或 JSON `null`，宿主会继续调用下一个处理器。零和空字符串是有效结果。如需区分“明确拒绝”和“未作决定”，应在接口中约定单独的拒绝值。
