# 插件 SDK 接口参考

Rust 插件统一从 `plugin_sdk::prelude::*` 导入接口。`#[plugin]` 声明入口，`#[service]` 定义服务，`#[event]` 定义事件和 Hook，`ctx` 用于注册及调用。本章列出内置模式的完整能力。JavaScript 和 TypeScript 接口由 `@plugin-sdk/cordis` 导出。

独立交付 `.so` 时使用[动态库构建模式](developer.html#dylib-api)。两种模式的服务查询入口都是 [ctx.get](ctx.md#ctx.get)，可传入服务名或契约标记。构建工具负责 ABI 对接。

<a id="sdk-01"></a>

## 01　接口索引

| 接口组 | 组成与职责 |
|---|---|
| [基础类型与返回值](#sdk-02) | 启动结果、返回值、错误和异步结果 |
| [服务与事件契约](#sdk-03) | 服务方法、事件主题和计算属性 |
| [插件入口与声明](#sdk-04) | 插件入口、配置、依赖与事件权限 |
| [宿主装配](#sdk-05) | 注册插件、选择组合、激活实例 |
| [ctx 方法总表](developer.html#ctx--ctx-methods) | 按方法名、用途、分类和可用阶段查阅 Rust 接口 |
| [实例生命周期与资源](#sdk-06) | 挂载变更、服务撤回、任务退出与资源释放 |
| [并发与资源](#sdk-07) | 并发额度、排队上限和资源统计 |
| [服务调用与通信](#sdk-08) | 服务路由、远端代理和消息信封 |
| [错误处理](#sdk-09) | 区分失败阶段和请求执行状态 |
| [JS / TS 接口](#sdk-10) | Cordis 绑定、宿主和通道类型 |
| [节点连接与远程装配](#sdk-11) | 节点连接、授权和远端插件选配（可选） |
| [节点间事件与 Hook](#sdk-12) | 配置事件转发和 Hook 调用 |

### 接口与类型索引

| 接口组 | 功能与模块 | 公开接口与类型 | 用途 |
|---|---|---|---|
| [基础类型与返回值](#sdk-02) | 启动结果 · plugin_sdk | `StartResult` | 启动成功时返回 Ok(())，失败时返回错误 |
| [基础类型与返回值](#sdk-02) | 业务结果 · plugin_sdk | `Result<T>` | 成功时返回类型为 T 的数据，失败时返回错误 |
| [基础类型与返回值](#sdk-02) | 错误类型 · plugin_sdk | `ComponentError` | 保存启动或调用失败时的错误对象 |
| [基础类型与返回值](#sdk-02) | 异步结果 · plugin_sdk | `ServiceFuture` | 在异步操作完成后取得返回值 |
| [基础类型与返回值](#sdk-02) | 契约信息 · plugin_sdk | `Contract` | 提供服务次版本和公开方法列表 |
| [服务与事件契约](#sdk-03) | 服务 | `#[service]` | 定义方法、入参和返回值，如按关键词检索记忆 |
| [服务查询](ctx.md#ctx.get) | 服务名或契约标记 | `Get`（已由 `prelude` 导入） | 在本次调用的作用域内查找服务 |
| [服务与事件契约](#sdk-03) | 事件 | `#[event]` | 定义主题、数据和派发方式，如发送索引完成通知 |
| [服务与事件契约](#sdk-03) | 属性 | `#[accessor]` | 定义值类型和读写权限，如读取当前问候语 |
| [服务与事件契约](#sdk-03) | 服务类型 · host | `Service`、`ServiceHandle` | 标识服务接口，取得已绑定服务 |
| [服务与事件契约](#sdk-03) | 计算属性 · plugin_sdk | `Accessor`、`AccessorClient`、`Property`、`Writable` | 登记读写函数，区分只读和可写属性 |
| [服务与事件契约](#sdk-03) | 事件声明 · plugin_sdk | `Topic`、`Event`、`EventOptions`、`ListenerOptions` | 声明事件主题、派发方式及监听条件 |
| [服务与事件契约](#sdk-03) | 派发方式 · events | `Emit`、`Parallel`、`Serial`、`Bail`、`Waterfall`、`AsyncWaterfall` | 同步通知、并发等待、顺序决策和调用链 |
| [服务与事件契约](#sdk-03) | 事件处理 · events | `Events`、`Callback`、`Input`、`Output`、`Step`、`AsyncStep` | 查询监听器，表示输入输出和下一步操作 |
| [插件入口与声明](#sdk-04) | 入口与清单 · plugin_sdk | `Plugin`、`Manifest`、`export_plugin!` | 校验配置、启动插件并导出注册入口 |
| [插件入口与声明](#sdk-04) | 依赖与策略 · plugin_sdk | `Dependencies`、`Setting`、`ServicePolicy` | 声明依赖组合及服务策略的合并方式 |
| [插件入口与声明](#sdk-04) | 清单扩展 · plugin_sdk · wire | `ManifestExt`、`Scope`、`HookMode`、`plugin_json` | 声明作用域、Hook 并导出插件清单 |
| [宿主装配](#sdk-05) | 开发入口 · plugin_sdk | `prelude`、`host`、`events` | 插件常用导入、宿主接口和事件模块 |
| [宿主装配](#sdk-05) | 宿主构建 · host | `builder`、`KernelBuilder`、`Kernel` | 创建构建器、注册插件并构建内核 |
| [宿主装配](#sdk-05) | 同步注册 · host | `register`、`register_with` | 分别注册无配置入口和按目标取配置的入口 |
| [宿主装配](#sdk-05) | 异步注册 · host | `register_plugin`、`register_configured` | 注册插件工厂，使用固定配置或装配目标配置 |
| [宿主装配](#sdk-05) | 装配目标 · host | `Target`、`ComponentSelection`、`TargetReport` | 选择组件并检查装配结果 |
| [宿主装配](#sdk-05) | 调用选项 · host | `CallOptions`、`RouteGrant` | 指定调用条件和路由授权 |
| [宿主装配](#sdk-05) | JS 宿主 · JS / TS | `createHost`、`HostOptions`、`PluginHost` | 创建宿主、激活插件并等待关闭 |
| [运行时上下文](ctx.md#ctx-01) | 阶段标记 · plugin_sdk | `Ctx`、`Setup`、`Call`、`Cleanup` | 区分启动、调用和清理阶段 |
| [运行时上下文](ctx.md#ctx-01) | 上下文管理 · plugin_sdk | `ScopeLabel`、`ChildSlot`、`Registry` | 隔离指定服务，管理子项和局部挂载 |
| [运行时上下文](ctx.md#ctx-01) | JS 上下文 · Cordis | `Context` | 通过 Cordis 上下文访问运行时能力 |
| [生命周期](#sdk-06) | 挂载与配置 · plugin_sdk | `Fiber`、`FiberState`、`PluginConfig`、`Update` | 查询状态，接受配置变更或重启 |
| [生命周期](#sdk-06) | 服务登记 · plugin_sdk | `Provision`、`ProvisionState` | 更新、暂停或撤回单项服务登记 |
| [生命周期](#sdk-06) | 监听与订阅 · plugin_sdk | `ListenerDisposer`、`MessageSubscription` | 撤销监听，查询通知历史 |
| [生命周期](#sdk-06) | 任务与定时 · plugin_sdk | `TaskScope`、`TaskSignal`、`Timer`、`Scheduled`、`Ticks` | 管理取消、定时回调和周期触发 |
| [生命周期](#sdk-06) | 资源归属 · plugin_sdk | `EffectDisposer`、`EffectGroup`、`EffectInfo` | 查询或撤销清理动作，按组释放资源 |
| [生命周期](#sdk-06) | 日志 · plugin_sdk | `Logger`、`Logging`、`LogLevel`、`LogRecord` | 设置日志级别与输出方式，记录运行信息 |
| [并发与资源](#sdk-07) | 调度能力 · plugin_sdk | `Scheduling`、`Concurrency`、`Replication`、`Execution` | 声明并发度、复制策略和执行方式 |
| [并发与资源](#sdk-07) | 运行限额 · host | `ChannelLimits`、`QueueLimits`、`BlockingLimits`、`ServiceSchedule` | 限制并发、队列和任务池容量 |
| [并发与资源](#sdk-07) | 资源统计 · host | `Load`、`ExecutionLoad`、`ExecutionResources` | 查询执行负载和资源分布 |
| [并发与资源](#sdk-07) | 策略解析 · policy · wire | `plugin`、`product` | 解析插件能力与宿主允许的额度 |
| [服务调用与通信](#sdk-08) | 通信模块 · plugin_sdk · wire | `channel`、`envelope`、`policy` | 服务通道、消息格式和调度策略解析 |
| [服务调用与通信](#sdk-08) | 调用双方 · channel · wire | `Endpoint`、`Remote`、`Exchange`、`Parent`、`Identity` | 校验调用身份，发送请求并处理回调 |
| [服务调用与通信](#sdk-08) | 服务适配 · channel · wire | `WireService`、`ServiceCodec`、`Inbound`、`ProxyBinding` | 描述方法、分发请求、建立代理绑定 |
| [服务调用与通信](#sdk-08) | 本地调用授权 · channel · wire | `LocalGrant`、`Admission`、`AdmissionService`、`AdmissionClient`、`AdmissionHandle`、`AdmissionExt` | 在宿主授权下控制同环境方法调用 |
| [服务调用与通信](#sdk-08) | 消息信封 · envelope · wire | `Envelope`、`ReceivedEnvelope`、`Body`、`Value`、`PROTOCOL_VERSION` | 表示消息内容和协议标识，校验收到的消息 |
| [服务调用与通信](#sdk-08) | 执行结果 · envelope · wire | `Outcome`、`Stage`、`Failure` | 记录请求处理结果、失败阶段和执行状态 |
| [错误处理](#sdk-09) | 调用错误 · plugin_sdk | `CallError`、`ScheduleError`、`MessageError`、`EmitError` | 区分服务、调度、消息和事件错误 |
| [错误处理](#sdk-09) | 装配错误 · host | `AssemblyError`、`ReconcileError` | 识别注册、装配或变更失败 |
| [错误处理](#sdk-09) | 远端错误 · channel · wire | `RemoteError` | 保留远端失败信息 |
| [JS / TS 接口](#sdk-10) | 消息类型 · JS / TS | `Json`、`Identity`、`protocolVersion`、`Failure`、`Request`、`Response`、`Cancel`、`Envelope` | 描述请求、应答、取消和失败信息 |
| [JS / TS 接口](#sdk-10) | 事件消息 · JS / TS | `EventFrame`、`HookFrame`、`Lifecycle` | 表示事件、Hook 和生命周期变化 |
| [JS / TS 接口](#sdk-10) | 编解码 · JS / TS | `validateEnvelope`、`encodeEnvelope`、`decodeEnvelope` | 检查、编码和解析信封 |
| [JS / TS 接口](#sdk-10) | 服务通道 · JS / TS | `MethodGrant`、`ChannelOptions`、`ServiceChannel`、`ChannelError`、`bindChannel` | 限定服务方法并建立通道 |
| [JS / TS 接口](#sdk-10) | 服务路由 · JS / TS | `ServiceRoute`、`routeServices`、`currentCall` | 建立远端服务路由，查询当前调用 |
| [JS / TS 接口](#sdk-10) | 同宿主调用 · JS / TS | `LocalRouteOptions`、`LocalGrant`、`LocalLoad`、`LocalReceipt`、`routeLocalServices` | 配置本地路由并读取调用负载 |
| [JS / TS 接口](#sdk-10) | 委托路由 · JS / TS | `DelegatedRouteOptions`、`DelegatedRoute` | 授权另一端使用本地执行额度 |
| [JS / TS 接口](#sdk-10) | 服务与注入 · Cordis | `Service`、`Inject`、`InjectKey`、`Plugin`、`RegistryService` | 声明插件、服务和注入条件 |
| [JS / TS 接口](#sdk-10) | 配置与挂载 · Cordis | `Fiber`、`FiberState`、`resolveConfig`、`ValidationError`、`CordisError`、`Volatile`、`VolatileSnapshot` | 管理挂载、配置及校验错误 |
| [JS / TS 接口](#sdk-10) | 清理 · Cordis | `Disposable`、`DisposableList`、`Effect`、`EffectMeta` | 表示释放函数和资源记录 |
| [JS / TS 接口](#sdk-10) | 事件 · Cordis | `DispatchMode`、`EventOptions`、`Hook`、`EventsService`、`Events`、`isBailed` | 定义派发方式和监听行为 |
| [JS / TS 接口](#sdk-10) | 类型工具 · Cordis | `Parameters`、`ReturnType`、`ThisType` | 描述回调参数、结果及接收者 |
| [JS / TS 接口](#sdk-10) | 日志 · Cordis | `Logger`、`LoggerService`、`LoggerType`、`LoggerMethod`、`LoggerLevel`、`LoggerOptions`、`Message`、`Exporter` | 记录日志并配置输出 |
| [JS / TS 接口](#sdk-10) | 日志格式 · Cordis | `Formatter`、`defaultFormatters`、`c16`、`c256` | 格式化日志消息及颜色 |
| [JS / TS 接口](#sdk-10) | 上下文工具 · Cordis | `Tracker`、`symbols`、`isConstructor`、`isObject`、`joinPrototype`、`getPropertyDescriptor`、`getTraceable`、`withProps`、`createCallable` | 处理上下文代理、属性和对象类型 |
| [JS / TS 接口](#sdk-10) | 错误工具 · Cordis | `composeError`、`buildOuterStack` | 组合错误信息与调用栈 |
| [跨节点装配](#sdk-11) | 节点配置 · aios_bridge | `NodeConfig`、`ProductBuilder`、`Product`、`Rollout`、`Row` | 加载节点配置、更新选配项并获取结果 |
| [跨节点装配](#sdk-11) | 节点授权 · aios_bridge | `NodeBuilder`、`Peer`、`Limits`、`Node` | 设置对端、授权边界和资源限制 |
| [跨节点装配](#sdk-11) | 连接状态 · aios_bridge | `Connection`、`Supervisor`、`Status`、`LinkLoad`、`OutcomeUnknown` | 观察连接、负载和未确认的结果 |
| [跨节点装配](#sdk-11) | 远端目录 · aios_bridge | `RemoteService`、`RemoteListener` | 查询可用服务与监听路径 |
| [跨节点装配](#sdk-11) | 运行支持 · aios_bridge | `drive_sync`、`Result`、`sdk` | 驱动同步调用，复用 SDK 接口与结果类型 |
| [跨节点装配](#sdk-11) | 可选传输 · aios_bridge | `Tls`、`Worker` | TLS 传输依赖 tls，子进程还需 process |
| [跨节点装配](#sdk-11) | 帧编解码 · aios_bridge | `protocol` | 启用 frame-codec 时公开协议模块 |
| [跨节点装配](#sdk-11) | 帧与握手 · bridge · protocol | `Frame`、`Tag`、`Hello`、`Ack`、`VERSION`、`MAX_HOPS`、`HEADER`、`MAX_REVISION` | 描述帧、握手、确认和协议限制 |
| [跨节点装配](#sdk-11) | 目录项 · bridge · protocol | `Key`、`Offer`、`Topic`、`Catalog`、`ListenerRoute` | 描述公开服务、主题和监听路径 |
| [跨节点装配](#sdk-11) | JS 节点 · JS / TS 节点 | `CordisComponent`、`CordisPeerOptions`、`serveCordisPeer` | 配置本地工厂，建立节点通信 |
| [跨节点事件](#sdk-12) | 事件模块 · channel · wire | `events` | 提供跨节点事件适配接口 |
| [跨节点事件](#sdk-12) | 事件转发 · channel::events · wire | `EventCodec`、`EventPort`、`Reply` | 适配数据并传递通知或决定 |
| [跨节点事件](#sdk-12) | 后续调用 · channel::events · wire | `Next`、`AsyncNext`、`Resume` | 恢复同步或异步执行链 |
| [跨节点事件](#sdk-12) | JS 事件授权 · JS / TS 节点 | `EventGrant` | 约定主题、版本和派发模式 |


<a id="sdk-02"></a>

## 02　基础类型与返回值

SDK 根据插件所处的生命周期阶段决定 `Ctx` 可用的方法。返回类型表示启动是否成功，或调用成功时返回的数据及失败时的错误。

### plugin_sdk

~~~rust
use plugin_sdk::prelude::*;
~~~

`prelude` 导出插件开发常用的上下文、阶段标记、服务契约宏、事件选项与生命周期类型。宿主接口位于 `plugin_sdk::host`。`wire` 特性启用清单导出、策略解析、信封编解码与跨运行环境的服务通道。

| 类型 | 定义或含义 |
|---|---|
| `ComponentError` | `Box<dyn std::error::Error + Send + Sync>` |
| `Result<T>` | `std::result::Result<T, ComponentError>` |
| `StartResult` | `Result<()>` |
| `ServiceFuture<'a, T>` | 输出为 `T`、满足 `Send` 且受 `'a` 约束的装箱 Future |
| `Ctx<'a, P>` | 生命周期为 `'a`、阶段为 `P` 的插件上下文，详见 [Ctx](ctx.md) |

`StartResult` 表示启动成功或失败。`Result<String>` 表示成功返回字符串，失败返回错误。

签名中的单参数 `Result<T>` 表示 SDK 结果类型，双参数 `Result<T, E>` 表示标准库结果类型。方法签名省略实现体和部分模块前缀。

### plugin_sdk::Contract

~~~rust
pub trait Contract: ClientService {
    const MINOR: u16;
    const METHODS: &'static [&'static str];
}
~~~

| 关联常量 | 含义 |
|---|---|
| `MINOR` | 契约次版本，用于依赖声明和兼容性检查 |
| `METHODS` | 服务对外公开的方法名列表 |

### @plugin-sdk/cordis

~~~ts
import { createHost, bindChannel, routeServices, routeLocalServices } from '@plugin-sdk/cordis'
~~~

导出 [Cordis Context](ctx.md#ctx-09)、宿主、[通道类型](#sdk-10)和信封编解码接口。

<a id="sdk-03"></a>

## 03　服务与事件契约

服务契约和事件契约规定插件对外提供哪些能力，以及其他插件如何使用这些能力。

| 宏 | 声明对象 | 生成结果 |
|---|---|---|
| `#[service]` | 服务方法及其参数、返回值 | 服务标记、客户端、上下文扩展 trait |
| `#[event]` | 事件主题、数据与派发方式 | 事件契约、载荷与派发模式 |
| `#[accessor]` | 属性值类型与读写权限 | 类型化属性及客户端访问方法 |

### #[service]

~~~text
#[service(key = …, version = …, accessor = …, wire)]
~~~

为服务 trait 生成类型化客户端与分发逻辑。

**参数**

| 参数 | 类型 | 说明 |
|---|---|---|
| `key` | 字符串字面量 | 对外服务键 |
| `version` | 字符串字面量 | 契约版本，格式为 `major.minor`。主版本须一致，provider 次版本须满足依赖下限 |
| `accessor` | 字符串字面量，可选 | Rust 访问器名。默认将键中的 `.`、`/`、`-` 替换为 `_`。名称冲突或遇到 Rust 关键字时可显式指定 |
| `wire` | 可选标志 | 生成服务编解码、分发入口和远端代理。支持同步方法、异步方法或两者混合。需启用 SDK 的 `wire` 特性 |

**方法属性**　`#[method(name = …)]` 指定对外方法名。`#[method(mixin = …)]` 生成上下文快捷方法。

**生成项**　名称为 `Memory` 的服务生成 `MemoryService`、`MemoryClient` 和 `MemoryExt`。调用访问器时须导入扩展 trait。

**约束**　服务方法的首个参数为 `&self`。可选的第二个参数 `ctx: &Ctx<'_, Call>` 由 SDK 注入，调用方仅传业务参数。同步方法允许借用数据。异步方法使用自有业务参数并返回满足 `Send` 的 Future。方法结果为 `Result<T>`。

**跨节点约束**　使用 `wire` 时，业务参数和返回值须能完成 JSON 编解码。每个方法最多接收 255 个业务参数，`self` 和注入的 `ctx` 不计入。同步方法可接收借用参数，接收端先解码为自有值，再在本次调用内借用。上下文本身不随请求传输。

| 方法 | 远端代理的执行条件 |
|---|---|
| 异步 | 由 `Exchange::exchange` 驱动，业务参数使用自有值 |
| 同步 | 宿主还需实现 `Exchange::drive`。默认实现直接报错，不发出请求。节点模块的同步驱动要求 Tokio 多线程运行时 |

`WireService::ARITIES` 给出方法的业务参数个数，`SYNC_METHODS` 列出需要同步代理的对外方法名。只在进程内使用的契约可以省略 `wire`。

**示例**

~~~rust
let value = ctx.memory().search(query)?;
~~~

### #[event]

~~~text
#[event(topic = …, version = …, dispatch = …, payload = …, wire)]
~~~

定义类型化事件及其派发方式。

| 参数 | 类型 | 说明 |
|---|---|---|
| `topic` | 字符串字面量 | 事件主题 |
| `version` | 字符串字面量 | 事件契约版本 |
| `dispatch` | 字符串字面量 | `emit`、`parallel`、`bail`、`serial` 或 `waterfall` |
| `payload` | Rust 类型 | 事件输入类型 |
| `result` | Rust 类型 | `bail`、`serial` 和 `waterfall` 的结果类型 |
| `asynchronous` | 布尔值，可选 | 设为 `true` 时使用异步 `waterfall` |
| `wire` | 可选标志 | 生成 `EventCodec`，供宿主发现并适配事件契约。需启用同名特性，载荷和适用的结果类型须支持编解码 |

**授权**　`wire` 提供编解码信息。插件仍须通过 `emits` 或 `observes` 声明发布和监听权限，跨节点转发还需双方授权。详见[跨节点事件与 Hook](#sdk-12)。

~~~rust
#[event(topic = "text/indexed", version = "1.0", dispatch = "emit", payload = String, wire)]
struct TextIndexed;
~~~

**相关接口**　[ctx.on](ctx.md#ctx.on)、[ctx.emit](ctx.md#ctx.emit)、[ctx.waterfall](ctx.md#ctx.waterfall)。

### #[accessor]

~~~text
#[accessor(key = …, version = …, value = …, writable)]
~~~

定义计算属性。`key` 和 `version` 分别指定属性键和契约版本。`value` 为属性值类型。省略 `writable` 时属性只读。

**约束**　可写属性必须提供 `Accessor::with_set`。属性声明和 setter 不一致时登记失败。

**示例**

~~~rust
ctx.accessor::<Greeting>(Accessor::new(|_| Ok("hello".to_owned())))?;
~~~

<a id="sdk-04"></a>

## 04　插件入口与声明

| 接口 | 功能 |
|---|---|
| `Plugin` | 定义异步启动入口和配置校验 |
| `export_plugin!` | 导出插件清单与注册函数 |
| `Manifest` | 声明服务、依赖、事件与装配条件 |

### Plugin　异步入口

~~~rust
pub trait Plugin: Send + Sync + 'static {
    type Config: Send + Sync + 'static;

    fn validate(_config: &Self::Config) -> StartResult {
        Ok(())
    }
    fn apply(
        &self,
        ctx: &mut Ctx<'_, Setup>,
        config: &Self::Config,
    ) -> impl Future<Output = StartResult> + Send;
}
~~~

`Config` 是本次激活使用的配置类型。`validate` 默认为成功，失败会拒绝候选配置。注册工厂为每次激活创建实例。`apply` 在启动上下文登记服务与清理动作。发生错误时向上传递，内核回收已登记的资源，插件自行处理尚未交给内核的副作用。

### export_plugin!

~~~rust
export_plugin!(manifest, factory);
export_plugin!(manifest, factory, config = T);
~~~

生成进程内 Rust 插件的公开入口。

**参数**

- `manifest` — 返回 `Manifest` 的函数路径。
- `factory` — 每次激活时创建插件实例的工厂。
- `T` — 显式配置类型。省略时使用插件配置的默认值。

**生成项**　`plugin_manifest()` 和 `register(&mut builder)`。指定 `T` 后，注册函数增加配置参数。导出范围仅限进程内 Rust 模块。

### Manifest　声明服务与依赖

~~~rust
pub fn new(id: &'static str) -> Self
pub fn provide<S: Service>(mut self, minor: u16) -> Self
pub fn mounts(mut self, child: &'static str) -> Self
pub fn provide_named<S: Service>(self, name: &'static str, minor: u16) -> Self
pub fn inject<S: Service>(mut self, minimum_minor: u16) -> Self
pub fn inject_named<S: Service>(self, name: &'static str, minimum_minor: u16) -> Self
pub fn uses_optional<S: Service>(mut self, minimum_minor: u16) -> Self
pub fn uses_optional_named<S: Service>(
    mut self,
    name: &'static str,
    minimum_minor: u16,
) -> Self
pub fn uses_group<S: Service>(mut self, name: &'static str, minimum_minor: u16) -> Self
pub fn emits<T: Topic>(mut self) -> Self
pub fn observes<T: Topic>(mut self) -> Self
~~~

~~~rust
pub fn inject_policy<P: ServicePolicy>(mut self, minor: u16, value: P::Value) -> Self
where
    P::Value: Eq,
~~~

~~~rust
pub fn scheduling(mut self, capabilities: Scheduling) -> Self
~~~

| 声明或入口 | 约定 |
|---|---|
| `Manifest::new(id)` | 插件逻辑标识，和每次挂载产生的运行实例分开管理 |
| `provide::<S>(minor)、provide_named::<S>(name, minor)` | 声明提供的服务。实际实现由同一次 apply 中的 ctx.provide 或 ctx.provide_named 登记 |
| `inject::<S>(minor)、inject_named::<S>(name, minor)` | 必需依赖。主版本一致且实现次版本不低于要求时才可绑定 |
| `uses_optional::<S>(minor)、uses_optional_named::<S>(name, minor)` | 允许查询可选依赖。SDK 注册的插件不会因该服务单独变化而重启整个实例 |
| `inject_policy::<P>(minor, value)` | 将类型化策略 P 的值作为调用方的依赖配置。P::Service 指向服务，P::merge 定义合并行为 |
| `inject_with::<P>(minor, value)` | 启用 wire 后可用。运行时使用依赖策略，同时将元数据写入对象式 inject。false、0、空字符串保留原值，null 仍要求服务就绪，合并时跳过 |
| `name(text)、entry(id)、scope(scope)` | wire 清单的显示名、入口和作用域提示。可见性以宿主授权为准 |
| `intercept::<S>(enabled)` | wire 清单中导出的拦截配置声明。每次调用的实际配置由 ctx.intercept::<P> 传入 |
| `hooks::<E>()、hook_phase::<E>(phase)` | wire 清单的 Hook 声明，包含监听资格。仅允许裁决和包裹型契约 |
| `uses_group::<S>(name, minor)` | 将一组服务实现声明为有序依赖，由宿主选择成员 |
| `emits::<E>()、observes::<E>()` | 分别声明事件的发布与监听权限 |
| `scheduling(policy)` | 可选。声明同一处理对象支持的并发度、复制方式以及执行方式 |
| `mounts(child)` | 请求随父插件启用独立子插件，宿主还需通过 Target::allow_child 指定其配置及归属 |

`Manifest::inject` 声明插件的必需依赖。若只有一部分功能需要某项服务，可在清单中使用 `uses_optional`，再以 `ctx.inject` 管理该部分的生命周期。可选查询还可由集成方在注册后通过 `builder.allow_lookup::<S>("consumer")` 授权。`ctx.get` 与宏生成的访问器都遵守授权。详细规则见 [服务查询、提供与替换](ctx.md#ctx-03)。

<a id="sdk-05"></a>

## 05　宿主装配

### plugin_sdk::host

~~~rust
pub fn builder() -> KernelBuilder
pub fn register_with<C: Send + Sync + 'static>(
    builder: &mut KernelBuilder,
    manifest: Manifest,
    apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
) -> Result<(), AssemblyError>
pub fn register_plugin<P: Plugin>(
    builder: &mut KernelBuilder,
    manifest: Manifest,
    factory: impl Fn() -> P + Send + Sync + 'static,
    config: P::Config,
) -> Result<(), AssemblyError>
pub fn register_configured<P: Plugin>(
    builder: &mut KernelBuilder,
    manifest: Manifest,
    factory: impl Fn() -> P + Send + Sync + 'static,
) -> Result<(), AssemblyError>
pub fn register(
    builder: &mut KernelBuilder,
    manifest: Manifest,
    apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
) -> Result<(), AssemblyError>
~~~

| 入口 | 适用情形 | 结果与调用约束 |
|---|---|---|
| `host::builder` | 创建启用服务通道的构建器 | 返回 `KernelBuilder` |
| `host::register` | 同步启动闭包 | 传入清单和启动函数，登记失败返回 `AssemblyError` |
| `host::register_with` | 同步启动，配置由宿主选配 | 回调接收启动上下文和 `&C`。通过装配目标提供同类型配置 |
| `host::register_plugin` | `Plugin` 工厂和固定配置 | 每轮激活创建实例，先校验再执行异步 apply |
| `host::register_configured` | 由装配目标提供配置 | `configured_value` 可保留等值配置实例，`configured` 创建新的配置身份 |

**参数**

- `builder` — 注册目标。四种注册入口均启用服务通道。
- `manifest` — 插件声明。声明的服务应与启动期间登记的实现匹配。
- `apply` — 同步启动函数，接收可变的 `Ctx<Setup>`。
- `factory` — 新激活实例的构造函数。
- `config` — `register_plugin` 的固定配置。`register_with` 和 `register_configured` 从装配目标取得配置。前者用于同步启动函数，后者用于实现 `Plugin` 的工厂。

**错误**　注册失败返回 `AssemblyError`。配置校验和插件启动错误在装配时报告。

### Kernel 与 Target

| 操作 | 功能 |
|---|---|
| `builder.manifests()` | 启用 `wire` 时，读取已注册的清单，无需先激活插件 |
| `builder.build()` | 构建宿主内核 |
| `target.with_components(&components)` | 增补根组件，保留路由、子项授权、隔离和策略。重复项在目标校验时拒绝 |
| `target.contains_component(name)` | 查询是否已选入组件，包含获准但尚未激活的子项 |
| `target.isolate_key(key)`、`target.is_service_isolated(key)` | 按服务键隔离或检查隔离状态。隔离地址不引入远端代理 |
| `Target::from_ids(ids)` | 按插件标识集合构造装配目标 |
| `kernel.set_target(scope, target)` | 同步提交装配目标 |
| `kernel.set_target_async(scope, target).await` | 异步提交装配目标，支持异步插件入口 |
| `kernel.service::<S>(scope)` | 获取可选服务句柄。服务换绑后需重新获取 |
| `kernel.listener_components_at(&snapshot, topic)` | 查询指定快照中有效的监听组件标识。快照过期时返回 `StaleRegistry` |
| `kernel.watch_listener_components_at(&snapshot, topic, withdrawn)` | 读取监听组件并可登记撤回唤醒器。组件名称不授予回调执行权 |
| `kernel.revoke_components_at(&snapshot, ids)` | 撤销当前受管作用域中指定组件及其必需依赖方。再授权前须先发布不含被撤销项的目标 |

跨进程和跨设备产品可将现有构建器交给 [ProductBuilder 或 NodeBuilder](#sdk-11)。本地插件仍使用原有清单和启动入口。

**特性**　`manifests`、`isolate_key` 和监听组件快照查询依赖内核的契约元数据支持。SDK 启用 `wire` 时同时开启此能力。

**相关接口**　[ctx.provide](ctx.md#ctx.provide)、[ctx.get](ctx.md#ctx.get)。

### Cordis 宿主　createHost 与 PluginHost

| 操作 | 返回值 | 适用场景 |
|---|---|---|
| `createHost(options?)` | `PluginHost` | 建立根上下文 |
| `host.plugin(plugin, config?)` | 可等待的 `Fiber` | 允许等待尚未就绪的依赖 |
| `host.activate(plugin, …args)` | `Promise<Fiber>` | 需要在本次挂载时就绪，失败则撤销 |
| `host.close()` | `Promise<void>` | 等待根挂载完成清理，可重复调用 |

`host.ctx` 提供根上下文。使用作用域事件索引时，宿主需提供与上下文兼容的作用域对象、稳定的监听标签和无副作用的过滤器。

~~~ts
import type { Context, Fiber, Plugin } from '@deepseek-ai/cordis'

type ConfigOf<P> =
  P extends Plugin.Transform<infer Raw, any>
    ? Raw
    : P extends (ctx: Context, ...args: infer A) => any
      ? A[0]
      : P extends new (ctx: Context, ...args: infer A) => any
        ? A[0]
        : P extends { apply(ctx: Context, ...args: infer A): any }
          ? A[0]
          : never
type Activation<P> =
  undefined extends ConfigOf<P> ? [config?: ConfigOf<P>, name?: string] : [config: ConfigOf<P>, name?: string]
export interface PluginHost extends AsyncDisposable {
  readonly ctx: Context
  readonly plugin: Context['plugin']

  activate<P extends Plugin>(plugin: P, ...args: Activation<P>): Promise<Fiber>
  close(): Promise<void>
}
export interface HostOptions {
  Context?: typeof Context

  scopedEvents?: {
    topics: readonly string[]
    scope: {
      scopeOf(ctx: Context): object | undefined
      isScopeCarrier(value: unknown): boolean
      carrierKeyOf(receiver: unknown): object | undefined
      scopeChainOf(key: object | undefined): readonly object[]
    }
  }
}
export function createHost(options?: HostOptions): PluginHost
~~~

<a id="sdk-06"></a>

## 06　实例生命周期与资源

| 管理对象 | 使用的句柄 | 常用动作 |
|---|---|---|
| 局部插件与配置 | `Fiber`、`PluginConfig` | 等待、更新、重启、撤销 |
| 子登记与单项服务 | `Registry`、`Provision` | 查询子项、设置服务值、撤回服务 |
| 通知与后台任务 | `MessageSubscription`、`TaskScope` | 读取消息、取消任务、等待退出 |
| 资源与回调 | `EffectGroup`、`Timer` | 按组清理、停止回调 |

### Fiber 与 PluginConfig

`Fiber` 表示一次局部登记。`Pending` 表示依赖尚未就绪，`Loading` 和 `Unloading` 表示变更尚在进行，`Active` 可用，`Failed` 需读最近错误，`Disposed` 已永久撤销。等待一次变更完成后仍可能处于 Pending。

~~~rust
pub fn uid(&self) -> Option<u64>
pub fn state(&self) -> FiberState
pub fn last_error(&self) -> Option<String>
pub fn get_effects(&self) -> Vec<EffectInfo>
pub fn raw_config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>>
pub fn config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>>
pub fn effective_config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>>
pub fn resolve_config<C: Send + Sync + 'static>(
    &self,
    raw: C,
) -> Result<Arc<C>, ComponentError>
pub async fn settled(&self) -> Result<FiberState, ComponentError>
pub async fn restart(&self) -> StartResult
pub async fn update<C: Send + Sync + 'static>(&self, config: C) -> StartResult
pub async fn update_with<C: Send + Sync + 'static>(
    &self,
    config: C,
    no_save: bool,
) -> StartResult
pub fn dispose(&self) -> Result<bool, ComponentError>
pub async fn dispose_async(&self) -> Result<bool, ComponentError>
~~~

| 方法 | 行为 |
|---|---|
| `uid`、`state`、`settled`、`last_error` | 读取可选标识、当前状态、等待本轮变更、取得最近失败原因 |
| `config`、`raw_config`、`effective_config` | 前两项读取原始配置，后一项读取解析后的生效配置 |
| `resolve_config` | 调用配置解析器，不发布变更 |
| `update`、`update_with` | 传入新配置，`no_save = true` 跳过保存通知 |
| `restart` | 按当前配置重新启动 |
| `dispose`、`dispose_async` | 撤销本项与子登记。带异步清理时使用异步入口，重复撤回可返回 false |

`PluginConfig::new(raw)` 建立配置。`resolve` 用于解析，`on_update` 选择 `Update::Accept` 或 `Update::Restart`，`on_commit` 在成功提交后通知。`ctx.config::<C>()` 读取生效配置。

### Registry 与 Provision

~~~rust
pub fn size(&self) -> usize
pub fn keys(&self) -> impl Iterator<Item = u64> + '_
pub fn entries(&self) -> impl Iterator<Item = (u64, &Fiber)>
pub fn values(&self) -> impl Iterator<Item = &Fiber>
pub fn get(&self, uid: u64) -> Option<&Fiber>
pub fn has(&self, uid: u64) -> bool
pub async fn delete(&self, uid: u64) -> Result<bool>
~~~

~~~rust
pub fn state(&self) -> ProvisionState
pub async fn set(&self, value: impl Into<Box<S::Api>>) -> StartResult
pub async fn notify(&self) -> Result<bool, ComponentError>
pub async fn unset(&self) -> Result<bool, ComponentError>
pub async fn dispose(&self) -> Result<bool, ComponentError>
~~~

`Registry` 只包含当前登记的直接子项。`keys`、`entries` 只返回有 UID 的项。`delete` 只处理该快照内的目标，返回是否撤销。`Provision<S>` 管理单个服务，`unset` 清空值并保留登记，`dispose` 永久撤回。`notify` 通知重新检查就绪条件。

| ProvisionState | 可观察含义 |
|---|---|
| `Reserved` | 已占位，未发布值 |
| `Registered` | 已登记值，尚未通过就绪检查 |
| `Ready` | 对依赖方已就绪 |
| `Disposed` | 登记已撤回 |

### MessageSubscription　读取通知历史

`poll` 立即读取，`wait` 最多等待指定时长，`wait_async` 由宿主执行器驱动。检查返回批次的 `lagged` 字段，历史被覆盖时即使仍有可读消息也可能存在缺口。若同步等待返回的消息为空且未落后，则本次等待超时。

~~~rust
pub fn poll(&mut self) -> Result<MessageBatch<T>, MessageError>
pub fn wait(&mut self, budget: Duration) -> Result<MessageBatch<T>, MessageError>
pub async fn wait_async(&mut self) -> Result<MessageBatch<T>, MessageError>
~~~

### TaskScope　管理任务

`child` 创建子作用域。`run` 在获准后构造 Future，`spawn_blocking` 使用已有的受限阻塞池。任务通过 `TaskSignal::is_cancelled` 和 `deadline` 检查取消与截止时间。`wait_until(None)` 等到取消。`load` 是 provider 共享计数，`status` 用于读取任务组状态。

~~~rust
pub fn child(&self) -> Result<Self, CallError>
pub fn status(&self) -> TaskScopeStatus
pub fn load(&self) -> Load
pub fn cancel(&self)
pub async fn join(&self)
pub async fn cancel_and_wait(&self)
pub async fn run<F, R>(&self, task: impl FnOnce(TaskSignal) -> F) -> Result<R, CallError>
where
    F: Future<Output = R>,
pub fn spawn_blocking(
    &self,
    name: &str,
    bytes: usize,
    task: impl for<'job> FnOnce(TaskContext<'job>) -> StartResult + Send + 'static,
) -> Result<(), CallError>
pub async fn wait_until(&self, due: Option<Instant>) -> Result<(), CallError>
~~~

`cancel` 停止子树继续接受任务，阻塞代码需协作退出。`join` 封闭子树并等待实际退出。需要先取消再等待时调用 `cancel_and_wait`。

### 清理与任务归属

~~~rust
pub fn defer(
    &self,
    label: impl Into<String>,
    undo: impl FnOnce() -> StartResult + Send + 'static,
) -> StartResult
pub fn defer_async<F>(
    &self,
    label: impl Into<String>,
    undo: impl FnOnce() -> F + Send + 'static,
) -> StartResult
where
    F: Future<Output = StartResult> + Send + 'static,
pub async fn dispose(&self) -> Result<bool, ComponentError>
pub fn info(&self) -> Option<EffectInfo>
~~~

| 对象 | 创建入口 | 提前回收 |
|---|---|---|
| `ListenerDisposer` | Setup 阶段的 `on` 系列 | `dispose()` |
| `EffectDisposer` | `effect`、`log_exporter` | 由所属实例在有效调用中执行 `dispose(ctx)` |
| `EffectGroup` | `effect_group`、`effect_async` | `dispose().await`，组内按逆序清理 |
| `Timer`、`Scheduled<T>` | 启动时的定时器和防抖、节流 | `dispose()`，用 `is_disposed()` 查询 |
| `ChildSlot` | `ctx.child(id)` | `unmount(ctx).await` 变更宿主目标 |

清理动作应登记在实际持有资源的局部插件上。异步安装函数在返回清理函数之前，应保证中间步骤能够响应取消。日志输出可用 `ctx.extend(Logging::new(level, sink))` 设置，避免不同实例共享不必要的全局状态。

<a id="sdk-07"></a>

## 07　并发与资源

### Scheduling

`Scheduling` 声明并发度、复制策略和执行方式。同一实例的服务方法、具名服务和事件回调共享额度。

**省略 `scheduling` 时**，SDK 插件只要包含异步服务方法或异步监听器，即可自适应调节并发度。同步方法、事件和 Hook 共享同一实例的名额。只有同步入口或接收契约不完整时，默认只分配一个名额。需要实例互斥时显式使用 `Scheduling::SINGLE`。详见[插件并发控制](channels.md)。

| 字段 | 显式使用 `Scheduling::default()` 时 | 约定 |
|---|---|---|
| concurrency | single | single 每对象 1 次，limited 指定正整数，unlimited 仍受产品上限约束。该数值与线程数无关 |
| replication | singleton | singleton 仅一个对象。stateless 允许独立对象分担请求。keyed 由宿主签发路由凭据，同一键串行并保持绑定 |
| execution | local | local 仅允许 single。async 使用宿主已有的异步执行器。当前通用服务入口对 cpu 和 blocking 明确返回 unsupported，不会自动创建线程池 |

### ChannelLimits 与 QueueLimits

`ChannelLimits` 限定 provider 的并发调用总数和等待时间。`QueueLimits` 约束排队请求数及载荷字节数。两个队列上限均为零时，受管异步调用在发送端等待。启用接收端缓冲时，两者须同时为正。

产品预算和插件上限同时存在时取较小值。产品设置上限后，宿主不会自动扩大该预算。

**示例**

~~~rust
let queue = QueueLimits::new(queue_capacity, queue_bytes)?;
let limits = ChannelLimits::new(max_in_flight, queue);
builder.service_channel("worker", limits);
~~~

### 宿主任务池与资源快照

~~~rust
// BlockingLimits
pub fn new(workers: NonZeroUsize, queue: QueueLimits) -> Self
pub fn with_async_concurrency(self, limit: NonZeroUsize) -> Self
pub fn with_timeout(self, timeout: Duration) -> Self

// Kernel
pub fn execution_load(&self) -> Option<ExecutionLoad>
pub fn execution_resources(&self) -> Option<ExecutionResources>
~~~

`plugin_sdk::host` 导出 `BlockingLimits`、`ExecutionLoad` 和 `ExecutionResources`。通过 `builder.blocking_pool(limits)` 配置任务池。启用受限异步任务时，还需通过 `builder.async_task_executor(...)` 提供执行器。`with_async_concurrency` 限制活跃异步任务数，不增加线程。两类任务分别限制执行数，共享排队条数、字节和等待预算。

| 查询 | 返回范围 |
|---|---|
| `handle.load()` | provider 的执行与排队统计 |
| `kernel.execution_load()` | 宿主管理的任务负载。含 `total`、`active_async`、`active_blocking`、`queued_async`、`queued_blocking`、`peak_async`、`peak_blocking`、`blocking_threads` |
| `kernel.execution_resources()` | 同一次采样取得的 `load`、执行上限 `async_limit`、`blocking_limit`、共享队列容量 `queue_capacity`、`queue_bytes` 和两类等待字节数 |

**返回值**　未配置有限任务池时，两项内核查询均返回 `None`。`async_limit` 为零表示未启用受限异步任务。同一份快照中，`queued_async_bytes + queued_blocking_bytes` 等于 `load.total.queued_bytes`。统计不含独立执行器和插件自行创建的线程。

**请求计量**　复用同一个异步服务代理时，各次调用按各自参数计量。可通过 [ctx.with_payload_bytes](ctx.md#ctx.with_payload_bytes) 补充本跳下界。外部适配器按实际编码长度计量。

### wire 策略解析

`policy::plugin` 解析插件并发能力，`policy::product` 解析宿主授权，非法配置返回 `ScheduleError`。

~~~rust
pub fn plugin(value: Option<&Value>) -> Result<Scheduling, ScheduleError>
pub fn product(v: &Value) -> Result<ChannelLimits, ScheduleError>
~~~

### 排队、取消与循环等待

同步调用没有名额时不阻塞等待。异步调用在队列条数和字节预算内等待，截止时间包括排队时间。排队时取消会撤回等待项。已经执行的外部调用要等到确认结束才能释放名额。

`String` 按 UTF-8 字节计量，`Vec` 按元素存储大小计量，其他本地类型按内联大小计量。嵌套分配可用 `with_payload_bytes` 补充下界。队列字节预算不能作为进程内存上限。

同一内核内，嵌套调用必须等待自身归还名额或将造成通道间循环等待时，内核可返回 `WouldDeadlock`。当服务仍有可独立完成的名额时，允许满足条件的回调继续执行。跨进程等待和业务内部互斥锁仍需单独设置超时。

<a id="sdk-08"></a>

## 08　服务调用与通信

| 入口 | 数据和执行位置 | 宿主责任 |
|---|---|---|
| `bindChannel` | 在当前作用域绑定已批准的服务 | 避免与既有同名实现冲突，分发入站请求和取消 |
| `routeServices` | 跨语言的异步 JSON 请求与应答 | 先建子作用域，再在 `route.ctx` 下挂载调用方 |
| `routeLocalServices` 逐次准入 | 同一 JS 环境，保留对象、异常、可选参数 | 通过 Rust 的 `AdmissionService` 交互，每次只传一次性标识 |
| `routeLocalServices` 专用委托 | 可信 JS 宿主独占一条通道 | 持有授权、响应撤回与断线、提交最终回执 |

### routeServices

~~~ts
routeServices(ctx: Context, options: ChannelOptions & {
  inject: readonly MethodGrant[]
}): Promise<ServiceRoute>
~~~

在派生作用域中为指定的异步 JSON 服务建立代理。

**参数**

- `ctx` — 父级 Cordis 上下文。
- `options.local`、`options.peer` — 经宿主确认的本端和对端身份。
- `options.inject` — 可调用服务及方法集合。`arity` 指定各方法的位置参数个数，默认值为 1。
- `options.provide` — 可选的入站服务授权。
- `options.send` — 出站消息交换函数。

**返回值**　`Promise<ServiceRoute>`。挂载到 `route.ctx` 的调用方使用新代理。父级、兄弟作用域和既有对象引用保持原绑定。

**限制**　通用 JSON 代理要求异步调用和可序列化的参数与结果。同步返回、对象身份、生成器和中间件 continuation 需要专用适配。

### routeLocalServices

~~~ts
routeLocalServices(ctx: Context, options: LocalRouteOptions): Promise<ServiceRoute>
routeLocalServices(ctx: Context, options: DelegatedRouteOptions): Promise<DelegatedRoute>
~~~

为同一 JavaScript 运行环境内的异步服务创建受管路由，保留原始对象和异常。

**参数**　`LocalRouteOptions` 指定逐次准入所需的身份、方法授权和消息交换函数。`DelegatedRouteOptions` 指定专用通道授权、撤回信号与回执函数。

**返回值**　逐次准入路由提供 `receive`。委托路由提供 `load`。两者均提供 `ctx` 和 `close`。

**相关接口**　[通道类型](#sdk-10)、[上下文隔离](ctx.md#ctx.isolate)。

### 清单导出　plugin_json 与 ManifestExt

~~~rust
pub fn plugin_json(manifest: &Manifest, package: &str, version: &str) -> Result<Value>
~~~

~~~rust
pub trait ManifestExt: Sized {
    fn name(self, name: &'static str) -> Self;
    fn entry(self, entry: &'static str) -> Self;
    fn scope(self, scope: Scope) -> Self;

    fn inject_with<P: ServicePolicy>(self, minor: u16, value: P::Value) -> Self
    where
        P::Service: Contract,
        P::Value: Eq + serde::Serialize;
    fn intercept<S: Contract>(self, enabled: bool) -> Self;
    fn hooks<E: Event>(self) -> Self
    where
        E::Mode: HookMode;
    fn hook_phase<E: Event>(self, phase: &'static str) -> Self
    where
        E::Mode: HookMode;
}
~~~

`plugin_json` 在不启动插件的情况下导出清单。包版本用三段数字，契约版本用两段。导出会检查重复绑定、方法列表与版本是否一致、同一键是否混用必需与可选依赖。`Scope::Local` 为默认值，`Scope::Inheritable` 提供继承提示，实际授权由宿主决定。

### Envelope　信封读写与校验

~~~rust
pub fn decode(bytes: &[u8]) -> Result<Self>
pub fn encode(&self) -> Result<Vec<u8>>
pub fn validate(&self) -> Result<()>
pub fn contract_version(&self) -> Result<(u16, u16)>
pub fn check_service<S: Contract>(&self) -> Result<()>
pub fn check_event<E: Event>(&self) -> Result<()>
pub fn check_hook<E: Event>(&self, expected_phase: &str) -> Result<()>
pub fn check_cancel(&self, cancel: &Self) -> Result<()>
pub fn check_response(&self, reply: &Self) -> Result<()>
~~~

`decode` 和 `encode` 校验信封结构。`contract_version()` 将契约的 `version` 解析为主、次版本二元组，格式无效时返回错误。`check_service` 核对请求种类、键、方法与版本。`check_event` 核对通知契约，`check_hook` 另查阶段。`check_cancel` 校验原身份、作用域、修订、请求号和版本。`check_response` 核对应答种类、请求号和版本。连接认证、对端身份绑定和重复应答处理由宿主负责。

### 消息信封字段

信封描述内核需要保留的通信信息。Rust 本地调用可直接使用类型化参数，无需序列化。跨进程适配器按协商的格式编码信封，接收方将远端身份映射为本地授权。

| 适用范围 | 字段 | 规则 |
|---|---|---|
| 所有消息 | kind、protocolVersion、version | 消息类型、信封格式版本、目标服务或事件契约版本。各字段按对应契约填写 |
| 所有消息 | source、scopeId、revision | 发送方实例、作用域、装配修订。由宿主确认。远端修订仅用于关联，不能覆盖接收方的本地装配视图 |
| 服务请求 | requestId、key、method，可选 name | 宿主为每次请求分配标识。key、name 和主版本定位服务，method 指定操作 |
| 下游请求 | parentRequestId | 关联直接上游请求。不能据此取得权限、跳过准入或增加额度 |
| 应答 | requestId、status | 沿用原请求标识。成功返回 ok 和结果，失败返回 error 和结构化错误 |
| 超时与取消 | deadline、requestId | 截止时间不得晚于上游。取消消息引用待取消的请求，接收方按原调用身份校验 |
| 事件 | topic、sequence | emit、parallel、serial、bail、waterfall 保留各自的分发与返回语义。只有 publish 写入主题历史并在作用域和主题内编号 |
| 生命周期 | change、revision | 仅通知已经生效的变更。遗漏变更时重新读取注册表快照与游标 |
| Hook | requestId、hook、phase | 关联本次调用、扩展点和阶段。契约确定 serial、bail 或 waterfall 模式及处理器权限 |
| 消息体 | payload | 按对应服务、事件或 Hook 的契约解释。用户、会话、工具等应用字段由使用该契约的插件定义 |

`version` 的格式为主版本.次版本，每段为 0 至 65535 的十进制整数，除 0 外不允许前导零。`revision`、`sequence` 和 `deadline` 为 0 至 9007199254740991 的整数，`deadline` 使用 UTC Unix 毫秒。可选标识符和数字缺省时不写入 JSON，不能用 `null` 代替。错误对象中的 `started` 必须出现，无法确认时写为 `null`。`payload` 的结构由具体契约规定。

跨宿主传递时，适配器按剩余时间换算本地截止时间，并扣除已消耗时间。信封不接受额外顶层字段。调度分组与保序标识由宿主从受信连接取得并重新核定。不得传输本地对象地址、线程句柄、配额凭据或函数指针。

通道内的排队位置、分配的副本序号和执行名额属于宿主内部状态。跨边界载荷按编码后的实际字节计量。本地类型化调用由 SDK 或适配器提供计量信息。不能确认载荷大小时，仍须限制请求条数。要求严格控制字节总量的产品应提供可验证的计量方式，否则拒绝该类请求排队。

跨进程仍通过 requestId、parentRequestId 和 deadline 关联请求与取消。组内任务的归属、取消信号和本次调用已取得的名额只保存在本地。接收方依据本地服务绑定重新检查额度，不接受调用方声明的执行许可。

### 并发请求与回调

同一连接可以同时传输多个请求。应答根据请求编号匹配调用方，允许后发请求先结束。需要独立应答的回调使用新的 requestId，并以 parentRequestId 关联上游请求。嵌套调用关联正在等待回调的上游请求，禁止借用其他请求的权限。

取消只能作用于匹配的请求或回调。在等待队列中取消时立即撤回。已经开始执行时，保留名额直到收到结束应答或确认执行环境已停止。失去连接后，宿主结束该连接上的等待，禁止把旧回复交给新连接上的请求。

### 参数与调用授权

使用 Endpoint::bind 将实际服务、已认证的双方身份和允许的方法绑定。grant() 返回 key、version、methods、arity 及可选的 name，供宿主建立对端代理。该描述属于装配数据，不在信封顶层传输。服务无参数时 payload 为 null，单个参数按原类型传递，多个参数以有序数组传递。单参数自身为数组时不拆分。

接收回调必须同时核验连接和当前有效的父请求。原请求设置过截止时间时，回调省略时限或指定更晚时间，仍受原截止时间约束。接收方可以进一步缩短。取消后必须继续驱动已开始的调用，直至取得结束应答或确认运行环境终止。直接丢弃接收 Future 会结束本地等待，不能据此判定外部任务已经停止。

### Endpoint、Remote 与 Exchange

**Identity 与 Endpoint**

~~~rust
pub fn new(source: impl Into<String>, scope: impl Into<String>, revision: u64) -> Result<Self>
~~~

~~~rust
pub fn bind(
    handle: ServiceHandle<S>,
    local: Identity,
    peer: Identity,
    methods: &[&str],
) -> Result<Self>
pub fn load(&self) -> Result<Option<Load>>
pub fn wire_name(self, name: impl Into<String>) -> Result<Self>
pub fn grant(&self) -> Value
pub fn shutdown(&self) -> bool
pub async fn close(&self)
pub fn cancel(&self, frame: &[u8]) -> Result<bool>
pub async fn receive(&self, frame: &[u8]) -> Result<Envelope>
pub async fn receive_with(&self, frame: &[u8], options: CallOptions) -> Result<Envelope>
pub fn cancel_decoded(&self, frame: ReceivedEnvelope) -> Result<bool>
pub async fn receive_decoded(
    &self, frame: ReceivedEnvelope, options: CallOptions,
) -> Result<Envelope>
pub async fn receive_callback_decoded(
    &self, frame: ReceivedEnvelope, options: CallOptions, parent: &Parent<'_>,
) -> Result<Envelope>
pub async fn receive_callback(
    &self,
    frame: &[u8],
    options: CallOptions,
    parent: &Parent<'_>,
) -> Result<Envelope>
~~~

**Remote 与 Exchange**

~~~rust
pub fn new(local: Identity, peer: Identity, transport: impl Exchange) -> Self
pub fn named(mut self, name: impl Into<String>) -> Self
~~~

~~~rust
pub trait Exchange: Send + Sync + 'static {
    fn exchange<'a>(
        &'a self,
        request: Envelope,
        parent: Parent<'a>,
    ) -> ServiceFuture<'a, Result<Envelope>>;

    fn cancel(&self, _frame: Envelope) {}
    fn drive(&self, _work: ServiceFuture<'_, Result<Value>>) -> Result<Value> {
        Err("transport has no synchronous driver".into())
    }
}
~~~

1. 宿主使用 `Identity::new` 构造已核验的双方身份，用 `Endpoint::bind` 绑定服务句柄和非空方法名单。未知或重复的方法会被拒绝。
2. `grant()` 导出键、版本、方法、参数个数与可选名称。接收端由 `Remote::<S>::new` 构造代理，按需通过 `named` 指定具名实现。
3. `receive` 处理入站请求，`receive_with` 接收宿主选项。`receive_callback` 需要仍有效的父请求证明。业务失败可编码为错误应答，调用方还要处理外层 `Result`。
4. `Exchange::exchange` 负责收发及关联应答。`cancel` 是非阻塞取消通知。`shutdown` 发起关闭，`close().await` 等待在途处理结束。应在处理器外等待关闭。

5. `wire_name(name)` 为本端点指定线上的服务实例名，替换原名，不产生第二个访问地址。名称不得为空白或含控制字符。代理侧通过 `named` 选择相同的名称。
6. 宿主已使用 `ReceivedEnvelope::decode` 读取消息时，可直接调用带 `_decoded` 后缀的入口。校验和计量规则与字节入口一致。传输层需在解码前限制帧大小。
7. 同步远端方法需要 `Exchange::drive` 推进传输与嵌套回调。仅实现异步 `exchange` 的适配器仍可使用异步方法。

### 服务契约发现

| 类型或方法 | 语义 |
|---|---|
| `ServiceCodec::of::<S>()` | 构建已编译服务的描述，包括服务标识、次版本、方法、参数个数、同步方法和类型标记 |
| `ServiceCodec::collect(&builder)` | 从已注册的提供项和非组依赖收集编解码器，返回按服务键索引的映射。同键对应不同类型时拒绝装配 |
| `ProxyBinding` | 保存 `local`、`peer`、`remote_name`、`transport`。代理须在本地身份指定的作用域中登记 |
| `Inbound` | 管理已绑定端点的请求执行、取消、关闭与有效性检查，入口为 `run`、`cancel`、`shutdown`、`current` |

远端目录只能匹配本地已有的类型和授权。编解码器不能替代 provider 的可用性检查。

### 专用通道授权与交还

~~~rust
pub fn delegate_local(
    &mut self,
    key: &str,
    version: &str,
    methods: &[&str],
) -> Result<LocalGrant<'_>>
pub fn grant(&self) -> &Value
pub async fn revoked(&mut self) -> CallError
pub fn check_receipt(&self, bytes: &[u8]) -> Result<Load>
pub fn drained(self, bytes: &[u8]) -> Result<Load>
pub fn worker_exited(self)
~~~

仅当一个可信 JS 宿主独占指定服务时，Rust 的 `Endpoint<AdmissionService>` 可用 `delegate_local` 签发授权。授权与回执通过原认证连接传递。`revoked` 或断线均要触发 JS 的 `signal`。`route.load()` 读取计数，`close()` 停止新准入并等候执行结束，`release` 提交一次回执。

`check_receipt` 只校验，`drained` 消费授权并核对最终计数。错误回执保持隔离。只有监督端确认工作进程退出后才能调用 `worker_exited`。连接断开本身不足以证明执行已终止。

<a id="sdk-09"></a>

## 09　错误处理

本地 Rust 调用保留具体错误类型，见 [ctx 错误处理](ctx.md#ctx-08)。跨运行环境调用时，先查看 `stage` 确定失败发生在哪个阶段，再根据 `started` 判断操作是否已经执行。

| started | 含义 | 建议处理 |
|---|---|---|
| `false` | 已确认尚未开始 | 检查权限、容量和剩余时间，再决定是否重新提交 |
| `true` | 已进入处理器 | 查询业务结果，核对已产生的副作用 |
| `null` | 无法确认 | 先核实执行结果，避免重复提交非幂等操作 |

### 取消与超时

- 请求仍在排队时收到取消信号，宿主将其移出队列，归还等待额度并确认未执行。
- 请求已开始时，宿主向执行方传递取消信号。执行方通过原有 signal 或 SDK 的停止通知结束可中断的工作。
- 调用方到期可先收到 deadline_exceeded。只有执行方确认工作已经停止，宿主才能报告 cancelled。未停止的工作继续计入资源占用。
- 同一请求只能交付一次最终结果。调用方已收到超时结果后，迟到的停止确认用于回收资源，不再产生第二份业务应答。

### 错误码

请求失败时，错误对象至少提供 code、message、stage 和 started。stage 指明失败发生在准入、等待、执行或清理阶段。started 取 true、false 或 null，分别表示已开始、确认未开始和无法确认。跨边界通信中断时不得把未知结果标为未执行。

| code | 触发条件 | 调用方处理 |
|---|---|---|
| invalid_configuration | 配置字段、版本或组合不合法 | 根据字段路径修正配置 |
| unsupported | 宿主无法满足声明的必需能力 | 选择兼容实现或构建包，禁止静默忽略 |
| permission_denied | 未声明、未获授权或授权已撤回 | 停止调用。核对声明和授权 |
| dependency_unavailable | 依赖暂未就绪或已失效 | 等待可用通知或使用契约允许的替代实现 |
| binding_retired | 绑定已失效，不能再通过原句柄调用 | 重新获取获授权的客户端 |
| busy | 目标暂无执行额度且不允许等待 | 由调用方按策略退避、降级或拒绝 |
| queue_full | 选择立即返回的通道或独立执行环境耗尽等待预算 | 降低提交速率，禁止无间隔重试 |
| replica_factory_failed | 新增处理副本失败 | 保留原绑定，核对工厂和执行环境 |
| executor_unavailable | 所需执行器或计时服务不可用 | 按产品策略恢复执行资源或拒绝调用 |
| would_deadlock | 调用等待自身持有的资源，或嵌套调用将造成服务通道之间的循环等待 | 调整调用关系或释放资源后再提交 |
| deadline_exceeded | 已到截止时间 | 根据 started 与操作幂等性判断，不推断外部操作已撤销 |
| cancelled | 已确认请求未执行或执行已停止 | 结束等待，独立核对已发生的外部操作 |
| listener_failed | 同步监听失败或并行分支存在失败 | 查看失败的监听登记与错误原因。已完成的分支不会自动回滚 |
| hook_protocol_error | 处理器重复调用 next、跳过必需的 next 或返回无效决定 | 终止本次调用，按扩展点的失败规则处理 |
| restart_required | 无法确认原生代码可安全回收 | 停止继续加载相关版本，由宿主执行恢复流程 |

SDK 不得对存在外部影响且执行结果未知的操作自动重试。重试必须满足原契约，使用新的请求标识，并受原有时限和资源预算约束。

**节点调用错误**　应答过大时可返回 `result_too_large`，应答队列预算不足时可返回 `response_queue_full`。两者均不能证明业务未执行。已发出的请求丢失应答时，节点宿主还可能返回 `OutcomeUnknown`。先确认业务结果，再决定是否重试。详见[断链与恢复](#sdk-11)。

### 排查顺序

| 现象 | 首先核对 |
|---|---|
| Rust 找不到 `ctx.memory()` | 契约模块是否导入 `MemoryExt`，宏的访问器名是否匹配 |
| `get` 返回空值 | 是否为可选依赖，具名绑定、隔离标签及 provider 是否匹配 |
| 局部挂载长时间 Pending | 所有依赖是否就绪，`provide_checked` 的回调是否已满足并通知 |
| JS 调用方未进入通道 | 是否在建立路由后挂载到 `route.ctx`，是否缓存了原对象 |
| 请求超时后额度仍被占用 | 区分排队取消与已开始执行，检查外部处理器是否真正退出 |

<a id="sdk-10"></a>

## 10　JS / TS 接口

信封的 `protocolVersion` 引用 SDK 导出的同名常量。`ServiceRoute` 有 `receive`，`DelegatedRoute` 使用 `load` 和回执。

### 消息与错误类型

~~~ts
import type { Context, protocolVersion } from '@plugin-sdk/cordis'
export type Json = null | string | number | boolean | Json[] | { [key: string]: Json }
export interface Identity {
  readonly source: string
  readonly scopeId: string
  readonly revision: number
}
interface Header extends Identity {
  protocolVersion: typeof protocolVersion
  version: string
}
export interface Failure {
  code: string
  message: string
  stage: 'admission' | 'queue' | 'execution' | 'cleanup'
  started: boolean | null
}
export type Request = Header & {
  kind: 'request'
  requestId: string
  parentRequestId?: string
  key: string
  method: string
  name?: string
  deadline?: number
  payload: Json
}
export type Response = Header & { kind: 'response'; requestId: string } & (
    | { status: 'ok'; payload: Json }
    | { status: 'error'; error: Failure }
  )
export type Cancel = Header & { kind: 'cancel'; requestId: string }
export type EventFrame = Header & { kind: 'event'; topic: string; sequence?: number; payload: Json }
export type HookFrame = Header & {
  kind: 'hook'
  requestId: string
  hook: string
  phase: string
  payload: Json
}
export type Lifecycle = Header & { kind: 'lifecycle'; change: string; payload?: Json }
export type Envelope = Request | Response | Cancel | EventFrame | HookFrame | Lifecycle
export function validateEnvelope(input: unknown): Envelope
export function encodeEnvelope(input: Envelope): string
export function decodeEnvelope(text: string | Uint8Array): Envelope
~~~

### 服务授权与路由

~~~ts
export type MethodGrant = {
  key: string
  name?: string
  local?: string
  methods: readonly string[]
  
  arity?: Readonly<Record<string, number>>
} & ({ version: string } | { minVersion: string })
export interface ChannelOptions {
  local: Identity
  peer: Identity
  provide?: readonly MethodGrant[]
  inject?: readonly MethodGrant[]
  send?: (message: Request | Cancel) => Promise<Response | boolean | void>
}
export interface ServiceChannel {
  receive(frame: Request): Promise<Response>
  receive(frame: Cancel): Promise<boolean>
  receive(frame: Request | Cancel): Promise<Response | boolean>
  close(): Promise<void>
}
export class ChannelError extends Error {
  readonly failure: Readonly<Failure>
  constructor(failure: Failure)
}
export function bindChannel(ctx: Context, options: ChannelOptions): ServiceChannel
export interface ServiceRoute extends ServiceChannel, AsyncDisposable {
  readonly ctx: Context
}

export function routeServices(
  ctx: Context,
  options: ChannelOptions & {
    inject: readonly MethodGrant[]
  }
): Promise<ServiceRoute>
export function currentCall():
  | Readonly<{ requestId: string; signal: AbortSignal; deadline?: number }>
  | undefined

~~~

### 同宿主准入与委托

专用委托由宿主设置 `backpressure`。值为 `true` 时，JS 运行环境在原调用上等待名额，`backpressured` 和 `peakBackpressured` 分别记录当前等待发送数和历史峰值。发送等待和缓冲区内的请求按同一顺序交接。回执必须确认运行、排队和等待发送的请求都已结束。未启用该选项的委托按分配的缓冲上限立即返回过载错误。委托期间并发上限固定为授权值。

~~~ts
export interface LocalRouteOptions {
  local: Identity
  peer: Identity
  inject: readonly {
    key: string
    methods: readonly string[]
    version: string
  }[]
  send: NonNullable<ChannelOptions['send']>
}
export function routeLocalServices(ctx: Context, options: LocalRouteOptions): Promise<ServiceRoute>

export interface LocalGrant {
  readonly kind: 'local-grant'
  readonly leaseId: string
  readonly issuer: Identity
  readonly holder: Identity
  readonly component: string
  readonly scopeId: string
  readonly revision: number
  readonly service: LocalRouteOptions['inject'][number]
  readonly maxInFlight: number
  readonly queueCapacity: number
  readonly queueBytes: number
  readonly backpressure?: boolean
  readonly entryBytes: number
  readonly timeoutMs: number | null
}
export interface LocalLoad {
  readonly running: number
  readonly queued: number
  readonly queuedBytes: number
  readonly peakRunning: number
  readonly peakQueued: number
  readonly peakQueuedBytes: number
  readonly backpressured?: number
  readonly peakBackpressured?: number
  readonly admitted: number
  readonly settled: number
  readonly rejected: number
  readonly cancelled: number
  readonly expired: number
}
export interface LocalReceipt {
  readonly kind: 'local-drained'
  readonly leaseId: string
  readonly holder: Identity
  readonly revision: number
  readonly load: LocalLoad
}
export interface DelegatedRouteOptions {
  local: Identity
  peer: Identity
  grant: LocalGrant
  
  signal: AbortSignal
  
  release(receipt: LocalReceipt): Promise<void> | void
}
export interface DelegatedRoute extends AsyncDisposable {
  readonly ctx: Context
  load(): LocalLoad
  close(): Promise<void>
}
export function routeLocalServices(ctx: Context, options: DelegatedRouteOptions): Promise<DelegatedRoute>
~~~

<a id="sdk-11"></a>

## 11　节点连接与远程装配

`aios-bridge` 是可选的宿主模块。宿主将授权的远端服务绑定到本地作用域，插件通过 [ctx 服务接口](ctx.md#ctx-03) 调用。

远端仅能提交已授权的插件别名与 JSON 配置。提供端管理插件工厂、配置校验、方法权限和资源上限。连接代次、序号与授权号由节点协议在信封外传递。

| 使用场景 | 宿主入口 | 职责 |
|---|---|---|
| 配置驱动的产品集成 | `NodeConfig`、`ProductBuilder`、`Product` | 读取产品配置，启动本地组件和连接，重新加载选配项 |
| 编程式节点管理 | `NodeBuilder`、`Peer`、`Node` | 定义对端策略、装配目标和服务授权 |
| 连接与状态管理 | `Connection`、`Supervisor`、`Status`、`LinkLoad` | 管理单条连接、持续监听或拨号，观察同步状态和在途调用 |

### NodeConfig 与 ProductBuilder

~~~rust
// NodeConfig
pub fn parse(text: &str) -> Result<Self>
pub fn read(file: impl AsRef<Path>) -> Result<Self>
pub fn scope(&self) -> &str

// ProductBuilder
pub fn new() -> Self
pub fn from_kernel(kernel: KernelBuilder) -> Self
pub fn kernel(&mut self) -> &mut KernelBuilder
pub fn configured<C: Send + Sync + 'static>(
    &mut self, id: &'static str,
    decode: impl Fn(&Value) -> Result<C> + Send + Sync + 'static,
) -> Result<&mut Self>
pub async fn start(self, config: NodeConfig) -> Result<Product>
~~~

**配置字段**　`id` 为节点标识，`scope` 缺省时采用节点标识。`isolate` 指定隔离项。`rows` 中每项采用独立的 `id` 和 `name`，可选 `config` 和 `disabled`。配置上限 1 MiB，最多 4096 个配置项，拒绝未知字段或重复行标识。

| 行类型 | `name` | 行为 |
|---|---|---|
| 本地插件 | 已注册的工厂名称 | 根据配置激活本地实例 |
| 连接 | 宿主支持的连接驱动名称 | 建立受管连接，由本地配置指定传输和授权 |
| 远端插件 | `连接行标识:插件别名` | 向对端申请已获授权的插件。别名由提供端定义 |

**配置片段**　以下为一个远端插件行，要求已有名为 `edge` 的连接行，对端已授权 `format` 并接受字符串配置。

~~~json
{"id":"formatter","name":"edge:format","config":"blue"}
~~~

**启动**　通过 `builder.kernel()` 注册本地组件。同步启动且由装配目标提供配置时，使用 [host::register_with](#sdk-05)。`builder.configured` 提供从 JSON 到配置类型的校验和转换。调用 `start` 后需保留返回的 `Product` 以持续管理连接。

### Product　运行时配置

| 接口 | 返回值 | 行为 |
|---|---|---|
| `product.node()` | `&Node` | 取得正在运行的节点 |
| `product.listeners()` | 本地套接字地址迭代器 | 启用 TLS 特性后可用，含实际分配的端口 |
| `product.reload(path).await` | `Result<Rollout>` | 读取配置文件并应用 |
| `product.apply(config).await` | `Result<Rollout>` | 应用 `NodeConfig`，不可更改节点标识和作用域 |
| `product.close().await` | `Result<()>` | 关闭产品及其管理的连接 |

`Rollout.local` 为本地装配报告。核对 `ready`、`deferred`、`suspended` 和 `errors` 判断各对端进度。各节点独立提交，返回报告不保证所有节点已同时生效。

**重载限制**　可以更新插件选择和配置，或通过连接行的 `disabled` 暂停、恢复指定对端。更换配置所在目录、连接身份或凭据，须重新创建产品。断开连接后禁止复用原服务句柄。

### NodeBuilder 与 Peer　声明对端权限

`NodeBuilder::new(id, scope)` 创建节点构建器。`NodeBuilder::from_builder(id, scope, kernel)` 复用已有构建器。通过 `builder.peer(id)` 设置该对端的策略，通过 `builder.start(base).await` 提交本地 `Target` 并创建节点。

| Peer 接口 | 授权范围 |
|---|---|
| `expect_scope`、`private` | 限定对端作用域，排除私有契约 |
| `export`、`export_methods` | 向指定对端公开服务或方法子集 |
| `import`、`import_methods`、`import_as` | 导入兼容服务，限定方法或指定本地映射 |
| `allow_plugin(alias, component)` | 将无配置的本地工厂开放为指定别名，远端配置须为 JSON null |
| `allow_configured(alias, component, decode)` | 为有配置的工厂设置别名与解码函数 |
| `request(alias, config)` | 指定初始远端选配项，拒绝重复别名 |
| `discover()` | 发现本地已编译的公开 wire 契约，显式方法授权优先 |
| `relay`、`transit()` | 允许指定服务中继或开放中继发现。转发需两侧均授权，路径最多包含 8 个节点 |
| `takeover()` | 允许经认证的新连接在旧授权撤回后接管 |

**默认值**　直接使用 `NodeBuilder` 时，自动发现和中继均关闭。产品配置的连接行默认开启发现、关闭中继。服务键、主版本、实例名和各方法参数个数须匹配。provider 次版本不得低于依赖下限。已选本地 provider 优先，即使暂不可用也不会自动切换为远端实现。隔离地址不导入代理。

### 连接与传输

| 传输 | 接口 | 前置条件 |
|---|---|---|
| 同机子进程 | `aios-bridge/spawn` | 启用 `process` 特性，启动程序及参数由本地配置确定，标准输入输出专用于协议帧 |
| Unix 域套接字 | `attach_local`、`listen_local`、`dial_local` | 核对对端 UID，限制套接字目录访问权限 |
| 跨设备 TCP | `accept_tls`、`connect_tls`、`listen_tls`、`dial_tls` | 启用 `tls` 特性。双向证书认证，绑定节点身份和叶证书，拨号端校验服务名 |
| 已认证字节流 | `attach_authenticated`、`serveCordisPeer` | 调用方保障对端身份、通信完整性及机密性 |

`Connection` 表示单条连接。使用 `ready().await` 等待初次同步，`close().await` 主动关闭并等待本端清理。`Supervisor` 负责持续监听或拨号。`Limits` 限制帧大小、在途调用、缓冲字节和超时。`node.link_load(id)` 查询连接负载，与服务及任务池的[资源统计](#sdk-07)分开计量。

### Node　远端选配与撤回

~~~rust
pub async fn deploy(&self, id: &str, alias: &str, config: Value) -> Result<Status>
pub async fn unmount(&self, id: &str, alias: &str) -> Result<Status>
pub async fn set_remote_target(
    &self, id: &str, rows: BTreeMap<String, Value>,
) -> Result<Status>
pub fn remote_target(&self, id: &str) -> Result<BTreeMap<String, Value>>
pub async fn set_peer_enabled(&self, id: &str, enabled: bool) -> Result<()>
pub fn status(&self, id: &str) -> Result<Status>
pub fn watch(&self, id: &str) -> Result<watch::Receiver<Status>>
pub async fn wait_ready(&self, id: &str) -> Result<Status>
~~~

**参数**　`id` 是对端标识，`alias` 是对端已授权的插件别名。`deploy` 添加或更新单项，`unmount` 删除单项。`set_remote_target` 替换整个选择集合，空映射撤下该对端的全部选配项。`remote_target` 返回本进程保留的目标，不代表远端已经运行。

**示例**　在 `edge` 节点启用 `format`

~~~rust
let status = node.deploy("edge", "format", serde_json::json!("blue")).await?;
let pending = status.waiting.iter().any(|alias| alias == "format");
if status.rejected || pending {
    println!("rejected={}, waiting={pending}", status.rejected);
}
~~~

**状态读取**　`status` 读取当前快照，`watch` 订阅最新状态。调用 `wait_ready` 后仍需检查下表中的装配结果。

| Status 字段 | 含义 |
|---|---|
| `connected`、`epoch`、`scope` | 已完成握手，给出本代连接和对端作用域。此时可能尚未收到目录 |
| `ready`、`revision` | 已收到目录和初始装配回执。修订号对应最近确认的目标 |
| `plugins`、`services`、`listeners` | 可申请的插件别名、公开服务和可用监听路径 |
| `rejected`、`unavailable`、`declined` | 最近目标被拒绝、对端未开放的别名、未能装配的本地代理 |
| `waiting` | 目标已接受，所列插件仍在等待依赖或资源。待其移出列表后，还应确认本地已取得目标服务句柄 |
| `suspended`、`activation`、`error` | 本端暂停状态、启停修订号和最近错误 |

**断链与恢复**　`set_peer_enabled(id, false)` 暂停该对端并撤回相应授权。断链后，依赖被撤回服务的分支等待重新装配。重新连接后须获取新服务句柄。重连会重新协商目录和选配目标，业务调用不自动重放。已发出但结果未知的请求见[错误处理](#sdk-09)。

<a id="sdk-12"></a>

## 12　节点间事件与 Hook

### 事件契约与转发

插件通过[事件宏](#sdk-03)和清单声明发布、监听范围。使用自动发现时，在事件契约中指定 `wire`。显式配置时，宿主可按下表选择对端及方向。主题、契约版本和派发模式须兼容。接收端沿用本地作用域与监听顺序。

| 派发模式 | Peer 接口 | 返回语义 |
|---|---|---|
| `emit` | `send_event`、`receive_event` | 依连接顺序入队。返回仅表示本地发送环节完成，不承诺远端持久化或离线补投 |
| `parallel` | `send_parallel`、`receive_parallel` | 等待参与方完成并汇总失败 |
| `serial` | `send_serial`、`receive_serial` | 依次等待异步决定，遇到首个明确决定时结束 |
| `bail` | `send_bail`、`receive_bail` | 同步取得首个明确决定 |
| 异步 `waterfall` | `send_waterfall`、`receive_waterfall` | 异步等待下一层，允许直接返回 |
| 同步 `waterfall` | `send_sync_waterfall`、`receive_sync_waterfall` | 在当前调用中同步推进下一层 |

**执行条件**　Rust 节点发起同步服务、同步 `bail` 或同步 `waterfall` 时，需要 Tokio 多线程运行时。包裹型调用的 `next` 仅在原调用中有效，最多执行一次。缺少接收方时，`serial` 可以返回无决定，异步 `waterfall` 可以继续原链。必须取得确认的操作应声明为必需服务依赖。

### EventCodec 与 EventPort

`plugin_sdk::channel::events` 提供宿主侧事件适配接口。插件继续使用 [ctx 事件与 Hook](ctx.md#ctx-05)。

| 类型 | 说明 |
|---|---|
| `EventCodec::of::<E>()` | 生成类型标记、主题、主次版本、派发模式以及声明、挂载和调用入口 |
| `EventPort` | 绑定事件契约及连接作用域。`notify` 发送通知，`call`、`call_sync` 处理需要返回值的异步和同步调用 |
| `Resume` | 通过 `resume` 或 `resume_sync` 执行当前调用获准的后续步骤 |
| `Reply` | `Result<Option<Value>>`。无决定与显式返回空值在编码层分开表示 |

**转发范围**　默认直连。经显式授权的中继只选择兼容且可用的路径，同一事件来源每次选择一条路径。路径切换只影响后续事件，不提供跨节点严格一次投递保证。

### JavaScript 与 TypeScript 节点接入

~~~ts
serveCordisPeer(socket: Duplex, options: CordisPeerOptions): Promise<void>
~~~

在已认证的双工流上管理对端选配、双向服务和事件。正常关闭并清理后完成，异常断连或清理失败时拒绝。

| 参数 | 说明 |
|---|---|
| `id`、`scope`、`peer`、`peerScope?` | 本端身份、产品作用域、对端身份和可选的对端作用域要求 |
| `plugins` | 别名到本地工厂的映射。`configure` 校验输入，`activate` 接收宿主、配置和取消信号 |
| `inject`、`provide` | 各工厂可选的服务授权列表 |
| `sendEvents`、`receiveEvents` | 各工厂的发送与接收授权。每项包含 `name`、`version` 和 `mode` |
| `limit`、`maxFrame`、`bufferedBytes`、`timeout` | 可选的连接限制。超时单位为毫秒 |

每个主题使用一个 JSON 载荷。`emit`、`parallel`、`serial` 和异步 `waterfall` 可双向使用。`bail` 只允许接收。跨端 `waterfall` 监听器须等待 `next()` 返回后再继续处理。禁止转发 `internal/` 主题。
