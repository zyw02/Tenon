# AIOS 原生插件开发手册（Rust dylib）

使用 `plugin-sdk` 编写插件，以 dylib 模式交付。插件通过 `apply` 注册服务和监听，运行时通过 `Ctx` 调用依赖。宿主负责装载、换版和卸载。编译时未知的服务可用[运行时发现](handbook-runtime.md#已运行的插件如何调用新服务)。强类型示例见[插件开发与 profile 装配](plugin-tutorial.md)和[动态库接口参考](dylib-api.md)。

<a id="sdk-13-layout"></a>

## 示例结构

| 模块 | 职责 |
|---|---|
| [共享契约](../../sdk/interop/contracts/src/lib.rs) | 定义服务 trait、事件、Hook 和数据类型 |
| [目录插件](../../sdk/interop/tutorial/directory.rs) | 实现 `catalog`，可选依赖 `report` |
| [报告插件](../../sdk/interop/unit-a/src/lib.rs) | 调用 `catalog`，提供 `report` |
| [产品 profile](../../sdk/interop/tutorial/profile.json) | 选择启动制品、参数和并发预算 |

<a id="sdk-13-contracts"></a>

## 1　共享契约

provider 和调用方共用一份契约定义，约定服务键、版本、公开方法、参数、返回值与错误语义。使用事件和 Hook 时，还需约定主题、载荷、派发方式、返回值及监听阶段。宿主从已批准的制品读取声明，解析依赖并核对监听权限。

在公共契约库的 `src/lib.rs` 中声明 `pub trait` 并添加 `#[service]`。契约库维护服务键、版本、方法签名及其数据类型。插件自身的启动依赖写在自己的 `#[plugin]` 中。以下两项服务来自[示例公共契约库](../../sdk/interop/contracts/src/lib.rs)。

~~~rust
use plugin_sdk::prelude::*;

#[service(key = "catalog", version = "1.0", wire, rename_all = "camelCase")]
pub trait Catalog {
    async fn get_label(&self, id: u64) -> Result<String>;
    async fn get_source(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}

#[service(key = "report", version = "1.0", wire)]
pub trait Report {
    async fn render(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String>;
    async fn title(&self) -> Result<String>;
}
~~~

- `#[service]` 生成类型化的服务标识与调用代理。通过 `CatalogService` 声明依赖，导入 `CatalogExt` 后可用 `ctx.catalog()` 调用。
- 动态库服务使用可序列化的异步接口，构建时自动生成编解码代码。此处显式标注 `wire`，同一份声明也可用于内置构建。需要调用其他服务时，可在方法签名中接收本次调用的 `&Ctx<'_, Call>`。自定义数据通过 `plugin_sdk::serde` 派生序列化接口，参照同文件的 `ReviewRequest`。
- 本例使用宿主预先登记的共享契约。要按需使用作用域内可发现的增量服务，直接写 `ctx.get(Service)?` 或 `ctx.inject([Service], …)`，无需额外声明 `optional`。参见[动态库常用写法](dylib-api.md#常用写法)。
- 动态库与宿主使用[兼容标识一致的 SDK](handbook-runtime.md#不同单位独立构建)，双方可以分别构建。已登记的服务键继续按精确契约匹配。若要并行试用不兼容的接口，为新接口分配新的服务键。仅替换同一契约的实现时，调用方可以沿用。

<a id="sdk-13-entry"></a>

## 2　插件入口与 ctx

新写的动态库可以从 `#[plugin] fn apply(ctx: _) { … }` 开始。`kernel build NAME` 和 `kernel dev NAME` 默认使用 `NAME` 作为插件 ID。启动要等待服务返回时，写 `async fn apply(ctx: _)`。在入口里直接写 `ctx.provide`、`ctx.on` 和 `ctx.once`，宏会生成相应声明。参见[动态库简写](dylib-api.md#动态库简写)。

下面的示例使用动态库入口的简写。如果同一份代码还要编译为内置插件，请参考 [unit-a](../../sdk/interop/unit-a/src/lib.rs) 和 [unit-b](../../sdk/interop/unit-b/src/lib.rs) 的完整入口，在属性中声明 `provide(Service)`，在 `apply` 里用 `ctx.provide::<Service>(实现)` 登记。

| 声明或阶段 | 接口与行为 |
|---|---|
| `provide(Service)` | 在 `apply` 中用 `ctx.provide(Service, 实现)` 登记。动态库在入口直接提供时可省略这项声明。 |
| `inject(Service)` | 声明必需依赖。服务就绪后宿主才激活插件。 |
| `optional(Service)` | 显式保留一个允许缺席的绑定。动态库按需使用作用域内可发现的服务时，直接写 `ctx.get(Service)?`。 |
| `emits(Event)` | 在服务方法或接收回调的 `Ctx<Call>` 中按契约触发事件。 |
| `observes(Event)`、`hooks(Event)`、`hook_phase(Event, "before")` | 声明监听权限。在 `apply` 中用 `ctx.on` 或 `ctx.once` 登记。带阶段的 Hook 需与预登记或首次获准监听声明的阶段一致。 |
| 启动 `Ctx<Setup>` | `ctx.config_text()` 读取产品配置。异步入口可等待声明依赖的调用结果。服务与监听登记完成后返回 `Ok(())`。返回错误时宿主放弃候选装配。 |
| 调用 `Ctx<Call>` | 异步服务方法可接收本次调用的 ctx，通过生成的访问器或者 `ctx.get` 调用服务。运行中可 `ctx.on(...).await?` 登记监听，以返回的 `Fiber` 撤销。 |

### 服务提供方

在插件自己的 `src/lib.rs` 实现公共 trait，再由 `apply` 调用 `ctx.provide`。下例用动态库简写实现[目录插件 unit-b](../../sdk/interop/unit-b/src/lib.rs)的功能。它提供 `CatalogService`，同时把报告服务声明为可选依赖，因此可以先启动。

~~~rust
use plugin_contracts::{Catalog, CatalogService, ReportService};
use plugin_sdk::prelude::*;

#[plugin(name = "directory", optional(ReportService))]
fn apply(ctx: _) {
    let config = ctx.config_text();
    let prefix = config.as_str();
    let prefix = if prefix.is_empty() { "item" } else { prefix };
    ctx.provide(CatalogService, Directory(prefix.to_owned()))
}

struct Directory(String);
impl Catalog for Directory {
    async fn get_label(&self, id: u64) -> Result<String> {
        Ok(format!("{}-{id}", self.0))
    }

    async fn get_source(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        match ctx.get(ReportService)? {
            Some(report) => report.title().await,
            None => Ok("standalone".into()),
        }
    }
}
~~~

### 服务调用方

下面用动态库简写实现 [unit-a 插件](../../sdk/interop/unit-a/src/lib.rs)。它依赖 `CatalogService`，发布 `ReportService`。

~~~rust
use plugin_contracts::{CatalogExt, CatalogService, Report, ReportService};
use plugin_sdk::prelude::*;

#[plugin(name = "reports", inject(CatalogService))]
fn apply(ctx: _) {
    ctx.provide(ReportService, Reports)
}

struct Reports;

impl Report for Reports {
    async fn render(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        let label = ctx.catalog().get_label(id).await?;
        Ok(format!("Report/{label}"))
    }

    async fn title(&self) -> Result<String> {
        Ok("AIOS".into())
    }
}
~~~

调用方只引入公共契约及生成的访问器。运行时由 ctx 根据作用域、依赖声明和可用服务绑定当前 provider。目录服务临时撤下时，报告插件等待依赖恢复。热换同一契约的实现时，后续调用按新的绑定执行。

插件停用时，内核撤销已登记的服务和监听，在途调用结束后回收相关实例。

<a id="sdk-13-hooks"></a>

## 3　编写一个 Hook 插件

审批插件可以只监听 Hook。公共契约库定义主题、载荷和返回类型，插件声明监听阶段。触发方通过 `emits` 声明主题，并在业务流程中显式派发。监听插件激活并通过 `ctx.on` 登记后才会收到回调。换版时，在途调用保留原绑定。

~~~rust
#[event(topic = "flow/deny", version = "1.0", dispatch = "bail",
        payload = u64, result = String, wire)]
pub struct Deny;
~~~

审批插件将监听挂到 `before` 阶段，拒绝编号为 13 的操作。

~~~rust
use plugin_contracts::Deny;
use plugin_sdk::prelude::*;

#[plugin(name = "demo-guard", hook_phase(Deny, "before"))]
fn apply(ctx: _) {
    ctx.on(Deny, |id| Ok((*id == 13).then(|| "denied/demo".into())))?;
}
~~~

发起方在 `#[plugin]` 内联模块中调用 `ctx.bail(Deny, id)?`，宏会推导触发声明。在模块外调用时用 `ctx.bail::<Deny>(&id)?`，显式声明 `emits(Deny)`。这里 `Some(reason)` 表示拒绝，`None` 表示没有监听器返回拒绝。业务是否还需显式批准，由发起方按契约判断。包内[流程插件](../../sdk/interop/unit-flow/src/lib.rs)同时执行拒绝检查和显式审批，[完整守卫示例](../../sdk/interop/unit-guard/src/rules.rs)实现两者。

将插件代码保存为 `demo-guard.rs`。在示例 `lab` profile 中加入 `{"id":"demo-guard","name":"demo-guard","disabled":true}`，按第 4 节编译并批准制品。启动 `kernel console --profile lab`，依次装入 `unit-a`、`unit-b`、`unit-flow`、`demo-guard`，执行 `action 13` 将返回 `denied/demo`。

<a id="sdk-13-delivery"></a>

## 4　构建、交付和装配

按[示例运行步骤](../../sdk/interop/README.md)准备示例契约并安装 `unit-a` 和 `unit-b`。运行第 3 节的 Hook 示例还需安装 `unit-flow`。然后运行 `kernel console --profile lab`。

在控制台执行下面四行。先装入报告插件时，它会等待目录依赖。装入目录插件后，再触发一次服务调用。

~~~text
load unit-a
load unit-b
render 42
stop
~~~

`render 42` 返回 `Report/item-42`。构建第 3 节的 Hook 插件时，使用该制品经独立审核的 SHA-256 作为 `APPROVED_SHA256`：

~~~sh
kernel build demo-guard --src demo-guard.rs
kernel install demo-guard --profile lab --sha256 "$APPROVED_SHA256"
~~~

`build` 在 `dist/demo-guard/` 生成 `demo-guard.so` 和 `plugin.json`。两端均可在本机从源码准备 SDK，执行 `kernel sdk-id` 比对兼容标识。`install` 校验摘要、兼容信息和插件声明，`load` 通过制品名选择版本，`remove` 通过插件 ID 撤回实例。

新增服务或监听插件时，在当前 profile 中登记插件条目，按[制品审批步骤](plugin-tutorial.md#4-profile-配置与制品审批)批准制品，再向运行中的宿主提交 `load 制品名`。兼容换版时沿用插件 ID，为不同版本指定独立的制品名，便于回退。完整示例见[运行时装配与换版](plugin-tutorial.md#5-运行时装配与换版)。

<a id="sdk-13-profile"></a>

## 用命名 profile 装配产品

示例宿主从运行目录的 `plugins/profiles/<名称>/profile.json` 读取配置。启动时，宿主将所有启用项作为一个目标提交，内核按依赖顺序装配。

`prepare` 会复制示例配置 [lab](../../sdk/interop/profiles/lab/profile.json)，默认运行配置 `default` 为空。要建立自动启动的 `demo` 配置，先在同一插件目录安装示例插件，再将以下内容保存为 `demo.json`。

~~~json
[
  { "id": "directory", "name": "unit-b", "config": "demo" },
  { "id": "reports", "name": "unit-a" },
  { "id": "guard", "name": "unit-guard", "disabled": true }
]
~~~

~~~sh
kernel profile demo --file demo.json
kernel console --profile demo
~~~

在控制台输入 `render 42`，预期得到 `Report/demo-42`。宿主启动时会装入目录与报告插件，审批插件可以在需要时手动启用。

| 条目字段 | 用途 |
|---|---|
| `id` | 插件 ID，与 Rust 插件的 `#[plugin(name = "...")]` 一致 |
| `name` | 宿主已批准的制品名，例如 `unit-b`。换版可选同一个 ID 下的其他制品 |
| `config` | 插件运行参数，由插件在 `apply` 中通过 `ctx.config_text()` 读取。字符串原样传入，对象转为 JSON 字符串 |
| `disabled` | 启动时是否禁用，缺省为 `false` |
| `scheduling` | 单个插件的宿主预算，见下一节 |

批准新制品时选用同一 profile，例如 `kernel install NAME --profile demo --sha256 HASH`。控制台的 `load` 和 `remove` 可在线启停或换版，修改 profile 的启动选项和并发预算后重启即可应用。

<a id="sdk-13-scheduling"></a>

## 5　配置并发与副本

动态库服务和异步监听默认启用自适应并发。未配置产品预算时，宿主按进程可用并行度起步，等待型负载可按需增加名额。需要串行时，在插件入口指定 `scheduling = Scheduling::SINGLE`。受管异步请求在满载时等待，详见[插件并发控制](channels.md)。调用方通过 `Ctx` 与类型化代理调用服务，由内核分配并发名额。

~~~rust
#[plugin(
    name = "reports",
    inject(CatalogService),
    scheduling = Scheduling {
        concurrency: Concurrency::Limited(std::num::NonZeroUsize::new(8).unwrap()),
        replication: Replication::Singleton,
        execution: Execution::Async,
    }
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReportService>(Reports)
}
~~~

清单沿用既有的 scheduling 对象。示例中的 8 是该服务的安全上限，产品预算可以进一步限制实际并发度。Async 服务的 Future 由接纳它的宿主执行器推进，每路调用仍由内核跟踪并持有库引用，直到返回或取消。宿主可以让审核通过的协作式实例共用装载线程。

在 `profile.json` 的插件条目中填写 `scheduling`，即可配置总并发、等待队列、超时和副本范围。示例宿主通过 `KernelBuilder::service_channel` 应用配置。以下配置适用于前面声明了 8 路并发的报告插件。

~~~json
[
  { "id": "directory", "name": "unit-b" },
  {
    "id": "reports",
    "name": "unit-a",
    "scheduling": {
      "maxInFlight": 8,
      "queueCapacity": 256,
      "queueBytes": 1048576,
      "timeoutMs": 3000,
      "replicas": { "min": 1, "max": 1 },
      "scaling": "fixed"
    }
  }
]
~~~

将复制方式声明为 Stateless 或 Keyed 后，可由宿主配置多个副本。每个副本单独执行 apply，同一副本的多项服务共享该实例。弹性范围由产品批准，由宿主管理端通过 `ServiceHandle::resize_replicas` 按需调整。Keyed 服务由宿主通过 `open_route` 取得路由授权。同一路由可用于同一插件的多个服务。副本扩缩只影响服务处理实例。apply 中登记的事件和 Hook 属于插件的装配生命周期，由第一个副本代表整个插件注册一次，避免随扩容重复监听。

副本组使用完整 Target 提交换版，旧请求完成后再回收旧映射。装载器目前按实例保留独立库映射，设置副本数或在线换版时，应为新旧同时存在预留宿主的映射预算。同一宿主可复用装载线程。

<a id="sdk-13-bridge"></a>

## 6　跨进程与跨设备部署

每个进程的宿主建立自己的内核实例。服务所在的进程加载对应的动态库并装配到本地 Target。由 `aios-bridge` 发布允许跨进程访问的 wire 服务。调用端把远端服务绑定到本地 ctx 依赖，只需持有相同的服务契约。动态库制品由运行该插件的一侧部署。

Rust 宿主用 `NodeBuilder::kernel()` 注册动态库插件，通过 `Peer::export::<S>()` 和 `Peer::import::<S>()` 为两端配置服务授权。同机通过 `listen_local/dial_local` 建立 Unix Socket 连接，跨设备通过 `listen_tls/dial_tls` 建立连接。使用 `Node::set_target` 在线切换本地部署。完整节点配置及复测命令见源码目录中的 `bridge/README.md`。

需要由对端启停插件时，服务端宿主通过 `allow_configured` 开放预先审核的插件别名，并在配置解码器中使用 `Registered::configuration(scope, approved_artifact)`。对端使用 `Node::deploy` 和 `Node::unmount`，配置只用于选择服务端宿主批准的制品和参数。

~~~rust
let mut edge = NodeBuilder::new("edge", "device");
let registered = contracts
    .resolve("reports", description)?
    .register(edge.kernel(), &dylib_host)?;
edge.peer("control")
    .expect_scope("control-app")?
    .export::<ReportService>()?
    .allow_configured("reports", "reports", move |request| {
        let version = request.as_str().ok_or("expected an approved version")?;
        let artifact = approved.get(version).cloned().ok_or("unknown version")?;
        Ok(registered.configuration("device", artifact))
    })?;
let edge = edge.start(Target::default()).await?;
~~~

示例中的 approved 是设备宿主维护的制品映射。连接建立后，控制端执行 `control.deploy("edge", "reports", json!("v1")).await?`，再从自己的内核获取已导入的 ReportService。撤下远端插件后，本地 ctx 按原有依赖规则撤回服务。
